//! The MCP tools on PostgreSQL connections, and the guard for read-only ones.
//!
//! A read-only query passes three checks: every statement starts with a word that only reads
//! ([`READS`]); it doesn't call a function with effects a transaction can't undo; and it runs
//! in a `READ ONLY` transaction that is rolled back, so the server refuses the rest.

use anyhow::{anyhow, bail};
use serde_json::{Value, json};

use super::explorer::{USER_SCHEMAS, script};
use super::{lex, quote_literal};
use crate::explorer::NodeKind;
use crate::mcp::tools::{arg, objects, opt, s, to_json};
use crate::mcp::{Backend, ExecOutput};
use crate::scripting::ScriptMode;
use crate::sql::{Batch, Tok};

// ---------------------------------------------------------------------------------------------
// Guard
// ---------------------------------------------------------------------------------------------

const READS: &[&str] = &["SELECT", "WITH", "VALUES", "TABLE", "SHOW", "EXPLAIN"];

/// Functions that act outside the transaction (other sessions, the server's files and
/// settings, other servers, session locks), or run SQL given as text, which this can't check.
/// Matched as prefixes.
const DENIED_FUNCTIONS: &[&str] = &[
    "dblink", "lo_export", "lo_import", "pg_advisory", "pg_backup", "pg_cancel_backend", "pg_copy", "pg_create_",
    "pg_drop_", "pg_file_", "pg_log_backend", "pg_logical", "pg_ls_", "pg_promote", "pg_read_", "pg_reload_conf",
    "pg_replication", "pg_rotate", "pg_start_backup", "pg_stat_file", "pg_stat_reset", "pg_stat_statements_reset",
    "pg_stop_backup", "pg_switch_", "pg_terminate_backend", "pg_try_advisory", "pg_wal_replay", "query_to_xml",
    "set_config", "ts_rewrite", "ts_stat",
];

/// Why a query was refused, or `None` when it looks read-only.
pub fn check_read_only(sql: &str) -> Option<String> {
    const INSTEAD: &str =
        "this connection is read-only for Claude. Allow writes for it in SQLKraft, or ask the user to run the statement.";
    for statement in lex::split_statements(sql, 0) {
        let text = statement.text.as_str();
        let toks: Vec<(Tok, &str)> = lex::tokenize(text)
            .into_iter()
            .filter(|(t, _)| !matches!(t, Tok::Whitespace | Tok::Comment))
            .map(|(t, r)| (t, &text[r]))
            .collect();
        // `(SELECT ...) UNION ...`
        let first = toks.iter().find(|(_, s)| *s != "(").map(|(_, s)| s.to_ascii_uppercase()).unwrap_or_default();
        if !READS.contains(&first.as_str()) {
            return Some(format!("`{first}` is not allowed: {INSTEAD}"));
        }
        if let Some(i) = toks.iter().position(|(_, s)| *s == ";")
            && i + 1 < toks.len()
        {
            return Some("A `;` inside parentheses is not allowed.".into());
        }
        for (i, (t, s)) in toks.iter().enumerate() {
            if !matches!(t, Tok::Identifier | Tok::Keyword | Tok::Function) {
                continue;
            }
            if s.starts_with(['u', 'U']) && s.contains("&\"") {
                return Some("Unicode-escaped names (U&\"...\") are not allowed.".into());
            }
            let name = s.trim_matches('"').to_ascii_lowercase();
            // Only a call: columns may have such names.
            let called = toks.get(i + 1).is_some_and(|(_, s)| *s == "(");
            if called && DENIED_FUNCTIONS.iter().any(|f| name.starts_with(f)) {
                return Some(format!("`{name}` is not allowed: {INSTEAD}"));
            }
        }
    }
    None
}

/// The statements inside a read-only transaction. The caller rolls it back, also after an
/// error or a cancel, which stop the script before anything put at its end.
fn read_only_batches(sql: &str) -> Vec<Batch> {
    let own = |text: &str| Batch { text: text.into(), start_line: 0, repeat: 1 };
    let mut v = vec![own("SET standard_conforming_strings = on"), own("BEGIN TRANSACTION READ ONLY")];
    v.extend(lex::split_statements(sql, 0));
    v
}

pub fn run_query(b: &mut dyn Backend, conn: &str, db: Option<&str>, sql: &str, max_rows: usize) -> anyhow::Result<ExecOutput> {
    if b.writes_allowed(conn) {
        if let Some(why) = crate::mcp::guard::check_unfiltered_writes(crate::engine::Engine::Postgres, sql) {
            bail!(why);
        }
        return b.execute(conn, db, lex::split_statements(sql, 0), max_rows);
    }
    if let Some(why) = check_read_only(sql) {
        bail!(why);
    }
    let result = b.execute(conn, db, read_only_batches(sql), max_rows);
    let end = Batch { text: "ROLLBACK".into(), start_line: 0, repeat: 1 };
    b.execute(conn, db, vec![end], 1)?;
    let mut out = result?;
    // Our own two statements; the script can't contain either.
    out.messages.retain(|m| m != "SET completed." && m != "BEGIN completed.");
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Catalog tools
// ---------------------------------------------------------------------------------------------

pub fn list_databases(b: &mut dyn Backend, conn: &str) -> anyhow::Result<String> {
    let rows = b.fetch(
        conn,
        "SELECT d.datname, pg_catalog.pg_get_userbyid(d.datdba), pg_catalog.pg_encoding_to_char(d.encoding), \
                CASE WHEN d.datistemplate THEN 'yes' ELSE 'no' END, \
                CASE WHEN pg_catalog.has_database_privilege(d.oid, 'CONNECT') \
                     THEN round(pg_catalog.pg_database_size(d.oid) / 1048576.0, 1) END \
         FROM pg_catalog.pg_database d WHERE d.datallowconn ORDER BY d.datname",
    )?;
    Ok(to_json(&objects(&["name", "owner", "encoding", "template", "size_mb"], &rows)))
}

/// Every user relation and routine: schema, name, type, oid, routine arguments.
fn all_objects() -> String {
    format!(
        "SELECT n.nspname AS schema, c.relname AS name, \
                CASE c.relkind WHEN 'v' THEN 'view' WHEN 'm' THEN 'materialized view' ELSE 'table' END AS type, \
                c.oid AS oid, NULL::text AS args \
         FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relkind IN ('r','p','f','v','m') AND {USER_SCHEMAS} \
         UNION ALL \
         SELECT n.nspname, p.proname, CASE p.prokind WHEN 'p' THEN 'procedure' ELSE 'function' END, p.oid, \
                pg_catalog.pg_get_function_identity_arguments(p.oid) \
         FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE {USER_SCHEMAS}"
    )
}

pub fn list_objects(b: &mut dyn Backend, args: &Value) -> anyhow::Result<String> {
    let (conn, db) = (arg(args, "connection")?, arg(args, "database")?);
    let mut filter = String::from("true");
    match opt(args, "type") {
        None => {}
        Some("view") => filter.push_str(" AND o.type IN ('view', 'materialized view')"),
        Some(t @ ("table" | "procedure" | "function")) => filter.push_str(&format!(" AND o.type = '{t}'")),
        Some(t) => bail!("Unknown type `{t}`"),
    }
    if let Some(schema) = opt(args, "schema") {
        filter.push_str(&format!(" AND o.schema = {}", quote_literal(schema)));
    }
    if let Some(like) = opt(args, "name_like") {
        // Case-insensitive, as LIKE usually is on SQL Server.
        filter.push_str(&format!(" AND o.name ILIKE {}", quote_literal(like)));
    }
    let sql = format!(
        "SELECT o.schema, o.name, o.type, o.args FROM ({}) o WHERE {filter} ORDER BY 1, 2, 4 LIMIT 2000",
        all_objects()
    );
    let rows = b.fetch_in(conn, Some(db), &sql)?;
    Ok(to_json(&objects(&["schema", "name", "type", "arguments"], &rows)))
}

struct Found {
    schema: String,
    name: String,
    ty: String,
    oid: String,
    args: String,
}

/// `name`, `schema.name` or `"Schema"."Name"`, unquoted. A routine's `(arguments)` are ignored.
fn name_parts(object: &str) -> anyhow::Result<(Option<String>, String)> {
    let mut parts = vec![String::new()];
    for (_, r) in lex::tokenize(object.trim()) {
        match &object.trim()[r] {
            "." => parts.push(String::new()),
            "(" => break,
            t => {
                let part = parts.last_mut().expect("a part");
                match t.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
                    Some(q) => part.push_str(&q.replace("\"\"", "\"")),
                    None => part.push_str(t),
                }
            }
        }
    }
    match parts.as_slice() {
        [name] if !name.is_empty() => Ok((None, name.clone())),
        [schema, name] if !name.is_empty() => Ok((Some(schema.clone()), name.clone())),
        _ => bail!("`{object}` should be `schema.name` or `name`"),
    }
}

/// The object `object` names: exact case first, then any case. Several for an overloaded
/// function, never of different names.
fn resolve(b: &mut dyn Backend, conn: &str, db: &str, object: &str) -> anyhow::Result<Vec<Found>> {
    let (schema, name) = name_parts(object)?;
    let in_schema = schema.map(|s| format!(" AND lower(o.schema) = lower({})", quote_literal(&s))).unwrap_or_default();
    let name = quote_literal(&name);
    let rows = b.fetch_in(
        conn,
        Some(db),
        &format!(
            "SELECT o.schema, o.name, o.type, o.oid, o.args FROM ({}) o WHERE lower(o.name) = lower({name}){in_schema} \
             ORDER BY o.name = {name} DESC, o.schema = 'public' DESC, o.schema, o.name, o.args",
            all_objects()
        ),
    )?;
    let mut found: Vec<Found> = rows
        .iter()
        .map(|r| {
            let c = |i| s(r, i).unwrap_or_default();
            Found { schema: c(0), name: c(1), ty: c(2), oid: c(3), args: c(4) }
        })
        .collect();
    let first = found.first().ok_or_else(|| anyhow!("No object `{object}` in database `{db}`"))?;
    let key = (first.schema.clone(), first.name.clone());
    found.retain(|f| (&f.schema, &f.name) == (&key.0, &key.1));
    Ok(found)
}

pub fn describe_object(b: &mut dyn Backend, args: &Value) -> anyhow::Result<String> {
    let (conn, db) = (arg(args, "connection")?, arg(args, "database")?);
    let found = resolve(b, conn, db, arg(args, "object")?)?;
    let o = &found[0];
    let oid = format!("{}::oid", quote_literal(&o.oid));
    let mut out = json!({ "schema": o.schema, "name": o.name, "type": o.ty });
    if matches!(o.ty.as_str(), "function" | "procedure") {
        let oids = found.iter().map(|f| quote_literal(&f.oid)).collect::<Vec<_>>().join(",");
        let rows = b.fetch_in(
            conn,
            Some(db),
            &format!(
                "SELECT pg_catalog.pg_get_function_arguments(p.oid), pg_catalog.pg_get_function_result(p.oid), l.lanname, \
                        pg_catalog.obj_description(p.oid, 'pg_proc') \
                 FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_language l ON l.oid = p.prolang WHERE p.oid IN ({oids}) ORDER BY 1"
            ),
        )?;
        out["overloads"] = objects(&["arguments", "returns", "language", "comment"], &rows);
        return Ok(to_json(&out));
    }
    let rows = b.fetch_in(
        conn,
        Some(db),
        &format!(
            "SELECT a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod), CASE WHEN a.attnotnull THEN 'no' ELSE 'yes' END, \
                    CASE a.attidentity WHEN '' THEN 'no' ELSE 'yes' END, \
                    CASE WHEN a.attgenerated <> '' THEN pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) END, \
                    CASE WHEN a.attgenerated = '' THEN pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) END, \
                    pg_catalog.col_description(a.attrelid, a.attnum) \
             FROM pg_catalog.pg_attribute a \
             LEFT JOIN pg_catalog.pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum \
             WHERE a.attrelid = {oid} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
        ),
    )?;
    let yes = |v: Option<String>| v.as_deref() == Some("yes");
    out["columns"] = rows
        .iter()
        .map(|r| {
            json!({ "name": s(r, 0), "type": s(r, 1), "nullable": yes(s(r, 2)), "identity": yes(s(r, 3)),
                    "computed": s(r, 4), "default": s(r, 5), "comment": s(r, 6) })
        })
        .collect();
    let rows = b.fetch_in(
        conn,
        Some(db),
        &format!(
            "SELECT c.relname, CASE WHEN i.indisprimary THEN 'yes' ELSE 'no' END, CASE WHEN i.indisunique THEN 'yes' ELSE 'no' END, \
                    pg_catalog.pg_get_indexdef(i.indexrelid) \
             FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid WHERE i.indrelid = {oid} ORDER BY 1"
        ),
    )?;
    out["indexes"] = rows
        .iter()
        .map(|r| json!({ "name": s(r, 0), "primary_key": yes(s(r, 1)), "unique": yes(s(r, 2)), "definition": s(r, 3) }))
        .collect();
    if o.ty == "table" {
        let rows = b.fetch_in(
            conn,
            Some(db),
            &format!(
                "SELECT k.conname, pg_catalog.pg_get_constraintdef(k.oid) FROM pg_catalog.pg_constraint k \
                 WHERE k.conrelid = {oid} AND k.contype IN ('p','u','x','f','c') ORDER BY k.contype, k.conname"
            ),
        )?;
        out["constraints"] = objects(&["name", "definition"], &rows);
    }
    if o.ty != "view" {
        // -1 until the first VACUUM or ANALYZE.
        let rows = b.fetch_in(
            conn,
            Some(db),
            &format!("SELECT CASE WHEN reltuples >= 0 THEN reltuples::bigint END FROM pg_catalog.pg_class WHERE oid = {oid}"),
        )?;
        out["approximate_rows"] = json!(rows.first().and_then(|r| s(r, 0)));
    }
    Ok(to_json(&out))
}

pub fn get_definition(b: &mut dyn Backend, args: &Value) -> anyhow::Result<String> {
    let (conn, db) = (arg(args, "connection")?, arg(args, "database")?);
    let mode = match opt(args, "mode").unwrap_or("create") {
        "create" => ScriptMode::Create,
        "alter" => ScriptMode::Alter,
        other => bail!("Unknown mode `{other}`"),
    };
    let mut scripts = Vec::new();
    for o in resolve(b, conn, db, arg(args, "object")?)? {
        let (db, schema, name) = (db.to_string(), o.schema.clone(), o.name.clone());
        let kind = match o.ty.as_str() {
            "table" => NodeKind::Table { db: db.clone(), schema, name },
            "view" => NodeKind::View { db: db.clone(), schema, name },
            "materialized view" => NodeKind::MatView { db: db.clone(), schema, name },
            ty => NodeKind::PgRoutine { db: db.clone(), schema, name, oid: o.oid, args: o.args, procedure: ty == "procedure" },
        };
        let q = super::explorer::script_query(&kind).ok_or_else(|| anyhow!("can't script this object"))?;
        let def = b.fetch_in(conn, Some(&db), &q)?.first().and_then(|r| s(r, 0));
        let def = def.ok_or_else(|| anyhow!("`{}.{}` can't be scripted (a foreign table or an aggregate)", o.schema, o.name))?;
        scripts.push(script(&kind, &def, mode));
    }
    Ok(scripts.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_plain_reads() {
        for q in [
            "SELECT * FROM orders WHERE status = 'DELETE'",
            "WITH c AS (SELECT 1 AS x) SELECT x FROM c;",
            "(SELECT 1) UNION (SELECT 2); TABLE t; VALUES (1)",
            "SELECT \"update\", CASE WHEN a THEN 1 END FROM t -- DROP TABLE x",
            "SHOW search_path",
            "EXPLAIN SELECT 1",
            "SELECT $$; COMMIT; $$",
        ] {
            assert_eq!(check_read_only(q), None, "{q}");
        }
    }

    #[test]
    fn refuses_writes_and_escapes() {
        for q in [
            "DELETE FROM orders",
            "SELECT 1; COMMIT",
            "SELECT 1; END",
            "SELECT 1; ABORT; DROP TABLE t",
            "SET TRANSACTION READ WRITE",
            "DO $$ BEGIN END $$",
            "CALL p()",
            "COPY t TO PROGRAM 'x'",
            "SELECT pg_terminate_backend(1)",
            "SELECT \"pg_terminate_backend\"(1)",
            "SELECT pg_catalog.pg_read_file('x')",
            "SELECT U&\"p\\0067_reload_conf\"()",
            "SELECT * FROM dblink_exec('x', 'y')",
            "SELECT query_to_xml('select 1', true, true, '')",
            "SELECT (1; COMMIT)",
            // Hides COMMIT in what looks like a string to a simpler lexer.
            "SELECT E'a'\n'\\' || '; COMMIT; --'",
            "SELECT 1 -- x\r; COMMIT",
        ] {
            assert!(check_read_only(q).is_some(), "allowed: {q}");
        }
    }

    #[test]
    fn object_names() {
        let p = |s: &str| name_parts(s).unwrap();
        assert_eq!(p("orders"), (None, "orders".into()));
        assert_eq!(p("sales.\"Order \"\"x\"\" Lines\""), (Some("sales".into()), "Order \"x\" Lines".into()));
        assert_eq!(p("public.f(integer, text)"), (Some("public".into()), "f".into()));
        assert!(name_parts("a.b.c").is_err());
    }
}
