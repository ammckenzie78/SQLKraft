//! PostgreSQL support against a live server: sessions, scripting, Object Explorer, properties,
//! completion and the MCP tools.
//!
//! - `SQLKRAFT_TEST_PG_SERVER`: e.g. `localhost:5432`. When unset these tests print a note and
//!   pass; with `SQLKRAFT_TEST_PG_REQUIRED=1` they fail instead.
//! - `SQLKRAFT_TEST_PG_USER` / `SQLKRAFT_TEST_PG_PASSWORD`: a role with `CREATEDB`. Every test
//!   creates its own database and drops it afterwards.

mod common;

use std::time::Duration;

use common::{collect, finished};
use serde_json::{Value, json};
use sqlkraft::completion::{Catalog, Metadata, ObjKind, context_for, suggest};
use sqlkraft::db::{Cell, ConnectionInfo, Encrypt, Event, Session};
use sqlkraft::engine::Engine;
use sqlkraft::explorer::{Children, Node, NodeKind};
use sqlkraft::mcp::{self, headless::Connection, headless::Headless};
use sqlkraft::pg;
use sqlkraft::properties;
use sqlkraft::scripting::ScriptMode;

fn config() -> Option<ConnectionInfo> {
    let info = common::pg_config();
    if info.is_none() {
        eprintln!("skipped: set SQLKRAFT_TEST_PG_SERVER to run PostgreSQL live tests");
    }
    info
}

const SEED: &str = r#"
CREATE SCHEMA sales;
CREATE TYPE sales.mood AS ENUM ('ok', 'bad');
CREATE TABLE customers (
    id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name varchar(100) NOT NULL,
    email text UNIQUE,
    balance numeric(18,2) NOT NULL DEFAULT 0 CHECK (balance >= 0),
    created_at timestamptz NOT NULL DEFAULT now(),
    shout text GENERATED ALWAYS AS (upper(name)) STORED
);
COMMENT ON TABLE customers IS 'People who buy';
CREATE INDEX ix_customers_name ON customers (lower(name)) WHERE balance > 0;
CREATE TABLE sales."Order Lines" (
    order_id uuid NOT NULL,
    "Line No" serial,
    customer_id integer REFERENCES customers (id) ON DELETE CASCADE,
    feeling sales.mood DEFAULT 'ok',
    tags text[],
    sort_key text COLLATE "C",
    PRIMARY KEY (order_id, "Line No")
);
CREATE TABLE log (at date NOT NULL, what text) PARTITION BY RANGE (at);
CREATE INDEX ix_log_at ON log (at);
CREATE TABLE log_2026 PARTITION OF log FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
INSERT INTO customers (name, email, balance) VALUES ('Ada', 'ada@example.com', 10.50), ('Brian', NULL, 0);
CREATE VIEW active_customers AS SELECT id, name FROM customers WHERE balance > 0;
CREATE MATERIALIZED VIEW sales.totals AS SELECT count(*) AS n, sum(balance) AS total FROM customers;
CREATE UNIQUE INDEX ux_totals ON sales.totals (n);
CREATE FUNCTION twice(x integer) RETURNS integer LANGUAGE sql IMMUTABLE AS $$ SELECT x * 2 $$;
CREATE FUNCTION twice(x text) RETURNS text LANGUAGE plpgsql AS $body$
BEGIN
    RETURN x || x; -- twice; really
END;
$body$;
CREATE FUNCTION sales.lines_for(o uuid) RETURNS SETOF sales."Order Lines" LANGUAGE sql STABLE
BEGIN ATOMIC
    SELECT * FROM sales."Order Lines" WHERE order_id = o;
END;
CREATE PROCEDURE add_customer(new_name text, INOUT new_id integer DEFAULT NULL) LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO customers (name) VALUES (new_name) RETURNING id INTO new_id;
END $$;
"#;

struct Pg {
    rt: tokio::runtime::Runtime,
    session: Session,
    info: ConnectionInfo,
    db: String,
    other: Option<String>,
}

impl Pg {
    /// A session on the default database, and a seeded one of its own.
    fn new(info: ConnectionInfo) -> Self {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let session = connect(&rt, &info);
        let db = format!("SqlKraft_test_{}", uuid::Uuid::new_v4().simple());
        let f = Self { rt, session, info, db, other: None };
        f.fetch(None, &format!("CREATE DATABASE {}", pg::quote_ident(&f.db)));
        f.seed(&f.db, SEED);
        f
    }

    fn seed(&self, db: &str, script: &str) {
        let mut s = connect(&self.rt, &self.info.with_database(db));
        let version: u32 = one(&run(&mut s, "SHOW server_version_num")).parse().unwrap();
        // SQL-standard function bodies came with PostgreSQL 14.
        let script = if version < 140_000 {
            script.replace("BEGIN ATOMIC\n", "AS $$\n").replace("order_id = o;\nEND;", "order_id = o;\n$$;")
        } else {
            script.to_string()
        };
        ok(&run(&mut s, &script));
    }

    fn fetch(&self, db: Option<&str>, sql: &str) -> Vec<Vec<Cell>> {
        self.try_fetch(db, sql).unwrap_or_else(|e| panic!("query failed: {e:#}\n{sql}"))
    }

    fn try_fetch(&self, db: Option<&str>, sql: &str) -> anyhow::Result<Vec<Vec<Cell>>> {
        let rx = self.session.fetch_in(db, sql);
        Ok(self.rt.block_on(async { tokio::time::timeout(Duration::from_secs(30), rx).await })???.1)
    }

    fn expand<'a>(&self, node: &'a mut Node) -> &'a mut Vec<Node> {
        node.ensure_loading(&self.session);
        while matches!(node.children, Children::Loading(_)) {
            std::thread::sleep(Duration::from_millis(5));
            node.poll();
        }
        match &mut node.children {
            Children::Loaded(c) => c,
            Children::Failed(e) => panic!("expanding {} failed: {e}", node.label),
            _ => unreachable!(),
        }
    }

    fn browse(&self, path: &[&str]) -> Vec<(String, NodeKind)> {
        let mut root = Node::new("server", NodeKind::Server);
        let mut node = &mut root;
        for step in path {
            let children = self.expand(node);
            let labels: Vec<_> = children.iter().map(|c| c.label.clone()).collect();
            node = children.iter_mut().find(|c| c.label == *step).unwrap_or_else(|| panic!("no '{step}' in {labels:?}"));
        }
        self.expand(node).iter().map(|c| (c.label.clone(), c.kind.clone())).collect()
    }

    fn labels(&self, path: &[&str]) -> Vec<String> {
        self.browse(path).into_iter().map(|(l, _)| l).collect()
    }

    /// The CREATE script of every table, view and routine, in creation order.
    fn script_all(&self, db: &str) -> Vec<(NodeKind, String)> {
        let mut out = Vec::new();
        for folder in ["Tables", "Views", "Materialized Views", "Functions", "Procedures"] {
            for (label, kind) in self.browse(&["Databases", db, folder]) {
                let rows = self.fetch(Some(db), &pg::explorer::script_query(&kind).unwrap());
                let def = rows.first().and_then(|r| r[0].clone()).unwrap_or_else(|| panic!("no script for {label}"));
                out.push((kind.clone(), pg::explorer::script(&kind, &def, ScriptMode::Create)));
            }
        }
        out
    }
}

impl Drop for Pg {
    fn drop(&mut self) {
        for db in self.other.iter().chain([&self.db]) {
            // DROP DATABASE ... WITH (FORCE) needs PostgreSQL 13.
            let _ = self.try_fetch(
                None,
                &format!("SELECT pg_terminate_backend(pid, 5000) FROM pg_stat_activity WHERE datname = {}", pg::quote_literal(db)),
            )
            .or_else(|_| {
                let sql = format!("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = {}", pg::quote_literal(db));
                self.try_fetch(None, &sql)
            });
            if let Err(e) = self.try_fetch(None, &format!("DROP DATABASE IF EXISTS {}", pg::quote_ident(db))) {
                eprintln!("warning: could not drop test database {db}: {e:#}");
            }
        }
    }
}

fn connect(rt: &tokio::runtime::Runtime, info: &ConnectionInfo) -> Session {
    let s = Session::spawn(rt.handle(), info.clone(), std::sync::Arc::new(|| {}));
    let ev = collect(&s, |e| matches!(e, Event::Connected(_) | Event::ConnectFailed(_)), Duration::from_secs(20));
    assert!(matches!(ev.last(), Some(Event::Connected(_))), "{ev:?}");
    s
}

fn run(s: &mut Session, script: &str) -> Vec<Event> {
    s.execute(Engine::Postgres.split_batches(script, 0));
    collect(s, finished, Duration::from_secs(30))
}

fn ok(ev: &[Event]) {
    assert!(matches!(ev.last(), Some(Event::ExecFinished { had_errors: false, cancelled: false, .. })), "{ev:?}");
}

fn rows(ev: &[Event]) -> Vec<Vec<Cell>> {
    ev.iter().filter_map(|e| if let Event::Rows(r) = e { Some(r.clone()) } else { None }).flatten().collect()
}

fn one(ev: &[Event]) -> String {
    rows(ev).first().and_then(|r| r[0].clone()).unwrap_or_else(|| panic!("no value in {ev:?}"))
}

fn messages(ev: &[Event]) -> String {
    ev.iter().filter_map(|e| if let Event::Message(m) = e { Some(m.text.as_str()) } else { None }).collect::<Vec<_>>().join("\n")
}

#[test]
fn scripts_run_like_a_query_window() {
    let Some(info) = config() else { return };
    let f = Pg::new(info);
    let mut s = connect(&f.rt, &f.info.with_database(&f.db));

    let ev = run(&mut s, "SELECT 1 AS n, 'x' AS t, NULL AS z;\nSELECT count(*) FROM customers; UPDATE customers SET email = email");
    ok(&ev);
    let sets: Vec<_> = ev.iter().filter_map(|e| if let Event::ResultSet(c) = e { Some(c) } else { None }).collect();
    assert_eq!(sets.len(), 2);
    assert_eq!(sets[0].iter().map(|c| (c.name.as_str(), c.numeric)).collect::<Vec<_>>(), [("n", true), ("t", false), ("z", false)]);
    assert_eq!(rows(&ev), [vec![Some("1".into()), Some("x".into()), None], vec![Some("2".into())]]);
    assert!(messages(&ev).contains("(2 rows affected)"), "{}", messages(&ev));

    // An empty result still shows its columns.
    let ev = run(&mut s, "SELECT id, name FROM customers WHERE false");
    assert!(ev.iter().any(|e| matches!(e, Event::ResultSet(c) if c.len() == 2)), "{ev:?}");

    // Notices, and an error that says which editor line and stops the script.
    let ev = run(&mut s, "DO $$ BEGIN RAISE NOTICE 'hello; there'; END $$;\n\nSELECT 1,\n  nope;\nDELETE FROM customers;");
    assert!(matches!(ev.last(), Some(Event::ExecFinished { had_errors: true, .. })), "{ev:?}");
    let m = messages(&ev);
    assert!(m.contains("hello; there"), "{m}");
    assert!(m.contains("ERROR 42703, Line 4: column \"nope\" does not exist"), "{m}");
    assert!(m.contains("1 later statement not run"), "{m}");
    assert_eq!(one(&run(&mut s, "SELECT count(*) FROM customers")), "2");

    let ev = run(&mut s, "COPY customers TO STDOUT");
    assert!(messages(&ev).contains("doesn't support"), "{ev:?}");
    ok(&run(&mut s, "SELECT 1"));
}

#[test]
fn a_transaction_survives_catalog_reads_and_cancel() {
    let Some(info) = config() else { return };
    let f = Pg::new(info);
    let mut s = connect(&f.rt, &f.info.with_database(&f.db));
    let pid = one(&run(&mut s, "SELECT pg_backend_pid()"));
    ok(&run(&mut s, "BEGIN; CREATE TEMP TABLE keep AS SELECT 7 AS v; INSERT INTO customers (name) VALUES ('tx')"));

    // A failing catalog read (IntelliSense, say) must not abort it.
    let r = f.rt.block_on(s.fetch("SELECT nope")).unwrap();
    assert!(r.is_err());
    let r = f.rt.block_on(s.fetch("SELECT current_database()")).unwrap().unwrap();
    assert_eq!(r.1[0][0].as_deref(), Some(f.db.as_str()));
    assert_eq!(one(&run(&mut s, "SELECT count(*) FROM customers")), "3");
    ok(&run(&mut s, "COMMIT"));

    for q in ["SELECT pg_sleep(30)", "SELECT a, b FROM generate_series(1, 100000) a, generate_series(1, 10000) b"] {
        s.execute(Engine::Postgres.split_batches(&format!("{q}; SELECT 'not reached'"), 0));
        std::thread::sleep(Duration::from_millis(300));
        s.cancel();
        let ev = collect(&s, finished, Duration::from_secs(15));
        assert!(matches!(ev.last(), Some(Event::ExecFinished { cancelled: true, .. })), "{q}: {:?}", ev.last());
        assert!(!rows(&ev).iter().any(|r| r[0].as_deref() == Some("not reached")));
        assert_eq!(one(&run(&mut s, "SELECT pg_backend_pid()")), pid, "same connection");
        assert_eq!(one(&run(&mut s, "SELECT v FROM keep")), "7");
    }
}

#[test]
fn switching_database_and_reconnecting() {
    let Some(info) = config() else { return };
    let f = Pg::new(info);
    let mut s = connect(&f.rt, &f.info);
    s.use_database(&f.db);
    let ev = collect(&s, |e| matches!(e, Event::Connected(_)), Duration::from_secs(10));
    assert!(matches!(ev.last(), Some(Event::Connected(c)) if c.database == f.db), "{ev:?}");
    assert_eq!(one(&run(&mut s, "SELECT count(*) FROM customers")), "2");

    // A database that isn't there: say so and stay.
    s.use_database("no such db");
    let ev = collect(&s, |e| matches!(e, Event::Message(_)), Duration::from_secs(10));
    assert!(messages(&ev).contains("does not exist"), "{ev:?}");
    assert_eq!(one(&run(&mut s, "SELECT current_database()")), f.db);

    // The server drops the connection: reported, then reopened in the same database.
    let pid = one(&run(&mut s, "SELECT pg_backend_pid()"));
    f.fetch(None, &format!("SELECT pg_terminate_backend({pid})"));
    std::thread::sleep(Duration::from_millis(200));
    let ev = run(&mut s, "SELECT current_database()");
    assert_eq!(one(&ev), f.db);
    assert!(ev.iter().any(|e| matches!(e, Event::Connected(_))), "{ev:?}");
}

#[test]
fn login_and_tls_failures_are_explained() {
    let Some(info) = config() else { return };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let fail = |info: ConnectionInfo| {
        let s = Session::spawn(rt.handle(), info, std::sync::Arc::new(|| {}));
        match collect(&s, |e| matches!(e, Event::Connected(_) | Event::ConnectFailed(_)), Duration::from_secs(20)).pop() {
            Some(Event::ConnectFailed(e)) => e,
            other => panic!("{other:?}"),
        }
    };
    let e = fail(ConnectionInfo { password: "wrong".into(), ..info.clone() });
    assert!(e.contains("password authentication failed"), "{e}");
    let e = fail(info.with_database("no such db"));
    assert!(e.contains("does not exist"), "{e}");
    if info.encrypt == Encrypt::Mandatory && info.trust_server_certificate {
        // The test server's certificate is self-signed.
        let e = fail(ConnectionInfo { trust_server_certificate: false, ..info.clone() });
        assert!(e.to_lowercase().contains("certificate"), "{e}");
    }
}

#[test]
fn explorer_lists_objects() {
    let Some(info) = config() else { return };
    let f = Pg::new(info);
    let db = f.db.as_str();
    assert_eq!(f.labels(&[]), ["Databases", "Login/Group Roles"]);
    assert!(f.labels(&["Databases"]).iter().any(|l| l == db));
    assert!(f.labels(&["Databases", "System Databases"]).contains(&"template1".to_string()));
    assert!(f.labels(&["Login/Group Roles"]).iter().any(|l| l.starts_with(&f.info.user)));
    assert_eq!(f.labels(&["Databases", db, "Tables"]), ["public.customers", "public.log", "public.log_2026", "sales.Order Lines"]);
    assert_eq!(
        f.labels(&["Databases", db, "Tables", "public.customers", "Columns"]),
        [
            "id (PK, identity, integer, not null)",
            "name (character varying(100), not null)",
            "email (text, null)",
            "balance (numeric(18,2), not null)",
            "created_at (timestamp with time zone, not null)",
            "shout (computed, text, null)",
        ]
    );
    assert_eq!(
        f.labels(&["Databases", db, "Tables", "public.customers", "Indexes"]),
        ["customers_email_key (unique, btree)", "customers_pkey (primary key, btree)", "ix_customers_name (btree)"]
    );
    assert_eq!(f.labels(&["Databases", db, "Views"]), ["public.active_customers"]);
    assert_eq!(f.labels(&["Databases", db, "Materialized Views", "sales.totals"]), ["Columns", "Indexes"]);
    assert_eq!(
        f.labels(&["Databases", db, "Functions"]),
        ["public.twice(x integer)", "public.twice(x text)", "sales.lines_for(o uuid)"]
    );
    assert_eq!(f.labels(&["Databases", db, "Procedures"]).len(), 1);
}

/// Scripting everything, running the scripts in an empty database and scripting that again must
/// give the same scripts.
#[test]
fn scripts_recreate_the_database() {
    let Some(info) = config() else { return };
    let mut f = Pg::new(info);
    let copy = format!("{}_copy", f.db);
    f.fetch(None, &format!("CREATE DATABASE {}", pg::quote_ident(&copy)));
    f.other = Some(copy.clone());
    let scripts = f.script_all(&f.db);
    let all: Vec<&str> = scripts.iter().map(|(_, s)| s.as_str()).collect();
    assert!(all[0].contains("GENERATED ALWAYS AS IDENTITY") && all[0].contains("CREATE INDEX ix_customers_name"), "{}", all[0]);
    assert!(all[1].contains("PARTITION BY RANGE (at)"), "{}", all[1]);
    assert!(all[2].contains("PARTITION OF public.log FOR VALUES FROM"), "{}", all[2]);
    assert!(all[3].contains("\"Line No\" serial NOT NULL") && all[3].contains("COLLATE pg_catalog.\"C\""), "{}", all[3]);

    f.seed(&copy, "CREATE SCHEMA sales; CREATE TYPE sales.mood AS ENUM ('ok', 'bad');");
    f.seed(&copy, &all.join("\n"));
    let again = f.script_all(&copy);
    for ((_, a), (_, b)) in scripts.iter().zip(&again) {
        assert_eq!(a, b);
    }
    assert_eq!(scripts.len(), again.len());

    // Drop scripts, dependents first; and DROP and CREATE.
    let drops: String = scripts.iter().rev().map(|(k, _)| pg::explorer::drop_script(k).unwrap()).collect();
    f.seed(&copy, &drops);
    assert!(f.script_all(&copy).is_empty());
    let (kind, create) = scripts.iter().find(|(k, _)| matches!(k, NodeKind::PgRoutine { .. })).unwrap();
    f.seed(&f.db, &pg::explorer::script(kind, create, ScriptMode::DropAndCreate));
}

#[test]
fn select_top_and_execute_scripts_run() {
    let Some(info) = config() else { return };
    let f = Pg::new(info);
    let db = f.db.as_str();
    let mut s = connect(&f.rt, &f.info.with_database(db));
    for (_, kind) in f.browse(&["Databases", db, "Tables"]).iter().chain(&f.browse(&["Databases", db, "Materialized Views"])) {
        let cols: Vec<String> = f
            .fetch(Some(db), &pg::explorer::column_names_query(kind).unwrap())
            .into_iter()
            .filter_map(|r| r[0].clone())
            .collect();
        ok(&run(&mut s, &pg::explorer::select_top_script(kind, &cols).unwrap()));
    }
    let ev = run(&mut s, "CALL public.add_customer('Cy')");
    ok(&ev);
    assert_eq!(rows(&ev).len(), 1, "INOUT parameters come back as a row");
}

#[test]
fn properties_load_for_every_kind() {
    let Some(info) = config() else { return };
    let f = Pg::new(info);
    let db = f.db.as_str();
    let mut kinds = vec![NodeKind::Server, NodeKind::Database { db: db.into() }, NodeKind::Login { name: f.info.user.clone() }];
    for folder in ["Tables", "Views", "Materialized Views", "Functions", "Procedures"] {
        kinds.push(f.browse(&["Databases", db, folder]).remove(0).1);
    }
    for sub in ["Columns", "Indexes"] {
        kinds.push(f.browse(&["Databases", db, "Tables", "public.customers", sub]).remove(0).1);
    }
    for kind in kinds {
        let q = properties::query_for(Engine::Postgres, &kind).unwrap_or_else(|| panic!("no properties for {kind:?}"));
        let props = q.parse(&f.fetch(kind.database(), &q.sql)).unwrap_or_else(|e| panic!("{kind:?}: {e}"));
        let get = |l: &str| props.iter().find(|p| p.label == l).map(|p| p.value.as_str()).unwrap_or_default();
        match &kind {
            NodeKind::Server => assert!(!get("Version").is_empty()),
            NodeKind::Table { .. } => {
                assert_eq!((get("Description"), get("Kind")), ("People who buy", "table"));
            }
            NodeKind::Column { .. } => assert_eq!((get("Nullable"), get("Identity")), ("False", "always")),
            NodeKind::Login { .. } => assert_eq!(get("Can log in"), "True"),
            _ => assert!(!get("Name").is_empty(), "{kind:?}: {props:?}"),
        }
    }
}

#[test]
fn completion_knows_the_catalog() {
    let Some(info) = config() else { return };
    let f = Pg::new(info);
    let [a, b, c, d] = Catalog::queries_for(Engine::Postgres, &f.db).map(|q| f.fetch(Some(&f.db), &q));
    let cat = Catalog::from_rows(a, b, c, d).for_engine(Engine::Postgres);
    assert_eq!(cat.schemas, ["public", "sales"]);
    assert_eq!(cat.find(None, "customers").unwrap().schema, "public");
    assert_eq!(cat.find(Some("sales"), "totals").unwrap().kind, ObjKind::View);
    assert_eq!(cat.find(None, "add_customer").unwrap().kind, ObjKind::Procedure);
    let items = |sql: &str| -> Vec<String> {
        let at = sql.find('|').unwrap();
        let text = sql.replace('|', "");
        let dbs = vec![f.db.clone(), "postgres".to_string()];
        let lookup = |_: &str| Some(&cat);
        let meta = Metadata { current_db: &f.db, databases: &dbs, catalog: &lookup };
        let cx = context_for(Engine::Postgres, &text, at).expect("a context");
        suggest(&cx, &meta).items.into_iter().map(|i| i.insert).collect()
    };
    assert_eq!(items("SELECT c.| FROM customers c")[..2], ["balance", "created_at"]);
    assert_eq!(items("SELECT l.li| FROM sales.\"Order Lines\" AS l")[0], "\"Line No\"");
    let from = items("SELECT * FROM |");
    assert!(from.contains(&"customers".into()) && from.contains(&"sales.\"Order Lines\"".into()), "{from:?}");
    assert!(!from.contains(&"postgres".into()), "other databases can't be queried");
    assert_eq!(items("CALL add|")[0], "add_customer");
    assert!(items("SELECT * FROM customers l|").contains(&"limit".into()));
}

fn tool(b: &mut Headless, name: &str, args: Value) -> Result<String, String> {
    let r = mcp::handle(b, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": name, "arguments": args } }))
        .expect("a reply");
    let text = r["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{r}")).to_string();
    if r["result"]["isError"] == false { Ok(text) } else { Err(text) }
}

fn parsed(r: Result<String, String>) -> Value {
    serde_json::from_str(&r.unwrap()).unwrap()
}

#[test]
fn mcp_tools() {
    let Some(info) = config() else { return };
    let f = Pg::new(info);
    let db = f.db.clone();
    let mut b = Headless::new(vec![Connection { name: "pg".into(), info: f.info.clone(), writes_allowed: false }]);
    let args = |object: &str| json!({ "connection": "pg", "database": db, "object": object });

    assert_eq!(parsed(tool(&mut b, "list_connections", json!({})))[0]["engine"], "PostgreSQL");
    let dbs = parsed(tool(&mut b, "list_databases", json!({ "connection": "pg" })));
    assert!(dbs.as_array().unwrap().iter().any(|d| d["name"] == db.as_str()), "{dbs}");
    let objs = parsed(tool(&mut b, "list_objects", json!({ "connection": "pg", "database": db, "name_like": "%ORDER%" })));
    assert_eq!(objs, json!([{ "schema": "sales", "name": "Order Lines", "type": "table", "arguments": null }]));

    let t = parsed(tool(&mut b, "describe_object", args("Customers")));
    assert_eq!((&t["name"], &t["columns"][0]["identity"]), (&json!("customers"), &json!(true)));
    assert_eq!(t["columns"][5]["computed"], "upper((name)::text)");
    assert_eq!(t["constraints"].as_array().unwrap().len(), 3, "{t}");
    let t = parsed(tool(&mut b, "describe_object", args("twice")));
    assert_eq!(t["overloads"].as_array().unwrap().len(), 2, "{t}");
    let def = tool(&mut b, "get_definition", args("sales.\"Order Lines\"")).unwrap();
    assert!(def.starts_with("CREATE TABLE sales.\"Order Lines\" ("), "{def}");
    assert_eq!(tool(&mut b, "get_definition", args("twice")).unwrap().matches("CREATE OR REPLACE").count(), 2);
    assert!(tool(&mut b, "describe_object", args("nope")).unwrap_err().contains("No object"));

    let run = |b: &mut Headless, sql: &str| {
        tool(b, "run_query", json!({ "connection": "pg", "database": db, "sql": sql, "max_rows": 5 }))
    };
    let r = parsed(run(&mut b, "SELECT name FROM customers ORDER BY id; SELECT 2"));
    assert_eq!(r["result_sets"][0]["rows"], json!([["Ada"], ["Brian"]]));
    assert_eq!(r["had_errors"], false);
    assert_eq!(r["messages"], json!(["(2 rows affected)", "(1 row affected)"]));

    // Refused before running, or by the read-only transaction; nothing changes either way.
    assert!(run(&mut b, "DELETE FROM customers").unwrap_err().contains("read-only"));
    for sql in [
        "WITH d AS (DELETE FROM customers RETURNING 1) SELECT * FROM d",
        "SELECT * INTO copied FROM customers",
        "EXPLAIN ANALYZE DELETE FROM customers",
        "SELECT nextval('sales.\"Order Lines_Line No_seq\"')",
    ] {
        let r = parsed(run(&mut b, sql));
        assert!(r["messages"].to_string().contains("read-only transaction"), "{sql}: {r}");
    }
    // Stopping at max_rows, or an error, must not leave the transaction open.
    let r = parsed(run(&mut b, "SELECT * FROM generate_series(1, 3000000)"));
    assert_eq!((&r["result_sets"][0]["truncated"], r["result_sets"][0]["rows"].as_array().unwrap().len()), (&json!(true), 5));
    let r = parsed(run(&mut b, "SELECT now() = statement_timestamp(), current_setting('transaction_read_only')"));
    assert_eq!(r["had_errors"], false, "{r}");
    assert_eq!(f.fetch(Some(&db), "SELECT count(*) FROM pg_stat_activity WHERE state LIKE 'idle in transaction%' AND datname = current_database()")[0][0].as_deref(), Some("0"));

    // Without `database` it is the connection's own, whatever ran before.
    let r = parsed(tool(&mut b, "run_query", json!({ "connection": "pg", "sql": "SELECT current_database()" })));
    assert_eq!(r["result_sets"][0]["rows"][0][0], "postgres");

    let mut w = Headless::new(vec![Connection { name: "pg".into(), info: f.info.clone(), writes_allowed: true }]);
    assert!(run(&mut w, "DELETE FROM customers").unwrap_err().contains("has no WHERE clause"));
    run(&mut w, "DELETE FROM customers WHERE name = 'Brian'").unwrap();
    assert_eq!(f.fetch(Some(&db), "SELECT count(*) FROM customers")[0][0].as_deref(), Some("1"));
}
