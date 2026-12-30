//! Object Explorer queries and scripting for PostgreSQL.
//!
//! The queries return the same columns, in the same order and with the same `1` / `0` flags, as
//! the SQL Server ones in [`crate::explorer`], so the tree is built by the same code. Each runs
//! while connected to the node's own database (see [`crate::db::Session::fetch_in`]).

use super::{ident, quote_ident, quote_literal};
use crate::explorer::{Node, NodeKind};
use crate::scripting::ScriptMode;

/// Leaves out the system schemas, of a `pg_namespace` aliased `n`.
pub(super) const USER_SCHEMAS: &str = "n.nspname !~ '^pg_' AND n.nspname <> 'information_schema'";
/// Leaves out what `CREATE EXTENSION` installed, of a `pg_proc` aliased `p`.
const NOT_FROM_EXTENSION: &str = "NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend x \
     WHERE x.classid = 'pg_catalog.pg_proc'::regclass AND x.objid = p.oid AND x.deptype = 'e')";

pub(super) fn regclass(schema: &str, name: &str) -> String {
    format!("{}::regclass", quote_literal(&format!("{}.{}", quote_ident(schema), quote_ident(name))))
}

/// `schema.name`, quoted only where it must be.
pub fn object_name(kind: &NodeKind) -> Option<String> {
    match kind {
        NodeKind::Table { schema, name, .. }
        | NodeKind::View { schema, name, .. }
        | NodeKind::MatView { schema, name, .. }
        | NodeKind::PgRoutine { schema, name, .. } => Some(format!("{}.{}", ident(schema), ident(name))),
        _ => None,
    }
}

pub fn static_children(kind: &NodeKind) -> Option<Vec<Node>> {
    Some(match kind {
        NodeKind::Server => {
            vec![Node::folder("Databases", NodeKind::DatabasesFolder), Node::folder("Login/Group Roles", NodeKind::LoginsFolder)]
        }
        NodeKind::Database { db } => vec![
            Node::folder("Tables", NodeKind::TablesFolder { db: db.clone() }),
            Node::folder("Views", NodeKind::ViewsFolder { db: db.clone() }),
            Node::folder("Materialized Views", NodeKind::MatViewsFolder { db: db.clone() }),
            Node::folder("Functions", NodeKind::FunctionsFolder { db: db.clone() }),
            Node::folder("Procedures", NodeKind::ProceduresFolder { db: db.clone() }),
        ],
        NodeKind::Table { db, schema, name } | NodeKind::View { db, schema, name } | NodeKind::MatView { db, schema, name } => {
            let object_id = regclass(schema, name);
            let mut v =
                vec![Node::folder("Columns", NodeKind::ColumnsFolder { db: db.clone(), object_id: object_id.clone() })];
            if !matches!(kind, NodeKind::View { .. }) {
                v.push(Node::folder("Indexes", NodeKind::IndexesFolder { db: db.clone(), object_id }));
            }
            v
        }
        _ => return None,
    })
}

fn relations(kinds: &str) -> String {
    format!(
        "SELECT n.nspname, c.relname FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relkind IN ({kinds}) AND {USER_SCHEMAS} ORDER BY n.nspname, c.relname"
    )
}

fn routines(kinds: &str) -> String {
    format!(
        "SELECT n.nspname, p.proname, p.oid, pg_catalog.pg_get_function_identity_arguments(p.oid) \
         FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
         WHERE p.prokind IN ({kinds}) AND {USER_SCHEMAS} AND {NOT_FROM_EXTENSION} ORDER BY 1, 2, 4"
    )
}

pub fn children_query(kind: &NodeKind) -> Option<String> {
    let databases = |filter: &str| {
        format!(
            "SELECT datname, CASE WHEN datistemplate THEN 1 ELSE 0 END, 'ONLINE', 0, 0 \
             FROM pg_catalog.pg_database WHERE datallowconn{filter} ORDER BY datname"
        )
    };
    Some(match kind {
        NodeKind::DatabasesFolder => databases(""),
        NodeKind::SystemDatabasesFolder => databases(" AND datistemplate"),
        NodeKind::LoginsFolder => "SELECT rolname, CASE WHEN rolcanlogin THEN 'login' ELSE 'group' END, 0 \
             FROM pg_catalog.pg_roles WHERE rolname !~ '^pg_' ORDER BY rolname"
            .into(),
        NodeKind::TablesFolder { .. } => relations("'r','p','f'"),
        NodeKind::ViewsFolder { .. } => relations("'v'"),
        NodeKind::MatViewsFolder { .. } => relations("'m'"),
        NodeKind::FunctionsFolder { .. } => routines("'f','w','a'"),
        NodeKind::ProceduresFolder { .. } => routines("'p'"),
        NodeKind::ColumnsFolder { object_id, .. } => format!(
            "SELECT a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod), '', '', '', \
                    CASE WHEN a.attnotnull THEN 0 ELSE 1 END, \
                    CASE WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_index i WHERE i.indrelid = a.attrelid \
                        AND i.indisprimary AND a.attnum = ANY (i.indkey)) THEN 1 ELSE 0 END, \
                    CASE WHEN a.attidentity <> '' THEN 1 ELSE 0 END, CASE WHEN a.attgenerated <> '' THEN 1 ELSE 0 END \
             FROM pg_catalog.pg_attribute a \
             WHERE a.attrelid = {object_id} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
        ),
        NodeKind::IndexesFolder { object_id, .. } => format!(
            "SELECT c.relname, am.amname, CASE WHEN i.indisunique THEN 1 ELSE 0 END, \
                    CASE WHEN i.indisprimary THEN 1 ELSE 0 END \
             FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid \
             JOIN pg_catalog.pg_am am ON am.oid = c.relam WHERE i.indrelid = {object_id} ORDER BY c.relname"
        ),
        _ => return None,
    })
}

/// The queries behind [`crate::completion::Catalog`]: schemas, objects, columns, and procedure
/// parameters (none: `CALL` takes them by position).
pub fn completion_queries() -> [String; 4] {
    [
        format!("SELECT n.nspname FROM pg_catalog.pg_namespace n WHERE {USER_SCHEMAS} ORDER BY n.nspname"),
        format!(
            "SELECT n.nspname, c.relname, CASE WHEN c.relkind IN ('v','m') THEN 'V' ELSE 'U' END \
             FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ('r','p','f','v','m') AND {USER_SCHEMAS} \
             UNION \
             SELECT n.nspname, p.proname, CASE WHEN p.prokind = 'p' THEN 'P' WHEN p.proretset THEN 'TF' ELSE 'FN' END \
             FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
             WHERE p.prorettype <> 'pg_catalog.trigger'::regtype AND {USER_SCHEMAS} AND {NOT_FROM_EXTENSION} ORDER BY 1, 2"
        ),
        format!(
            "SELECT n.nspname, c.relname, a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod), '', '', '', \
                    CASE WHEN a.attnotnull THEN 0 ELSE 1 END \
             FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ('r','p','f','v','m') AND a.attnum > 0 AND NOT a.attisdropped AND {USER_SCHEMAS} \
             ORDER BY n.nspname, c.relname, a.attnum"
        ),
        "SELECT 1 WHERE false".into(),
    ]
}

// ---------------------------------------------------------------------------------------------
// Scripting
// ---------------------------------------------------------------------------------------------

/// The indexes of `{oid}` that no constraint creates, each as a statement after a blank line.
fn index_script(oid: &str) -> String {
    format!(
        "COALESCE((SELECT string_agg(E'\\n\\n' || pg_catalog.pg_get_indexdef(i.indexrelid) || ';', '' ORDER BY ic.relname) \
          FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid \
          WHERE i.indrelid = {oid} AND NOT ic.relispartition \
            AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint k WHERE k.conindid = i.indexrelid AND k.conrelid = i.indrelid)), '')"
    )
}

/// A query returning an object's CREATE script in a single cell. No row (or NULL) when it can't
/// be scripted: foreign tables and aggregates.
pub fn script_query(kind: &NodeKind) -> Option<String> {
    Some(match kind {
        NodeKind::Table { schema, name, .. } => {
            let oid = regclass(schema, name);
            // An integer column owning the sequence of its nextval() default is a serial.
            let serial = "ad.adbin IS NOT NULL AND a.attidentity = '' AND a.attgenerated = '' \
                 AND a.atttypid IN ('int2'::regtype, 'int4'::regtype, 'int8'::regtype) \
                 AND pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) LIKE 'nextval(%' \
                 AND pg_catalog.pg_get_serial_sequence(format('%I.%I', t.nspname, t.relname), a.attname) IS NOT NULL";
            let columns = format!(
                "(SELECT string_agg(format('    %I ', a.attname) || \
                   CASE WHEN {serial} THEN CASE a.atttypid WHEN 'int2'::regtype THEN 'smallserial' \
                                                WHEN 'int4'::regtype THEN 'serial' ELSE 'bigserial' END \
                   ELSE pg_catalog.format_type(a.atttypid, a.atttypmod) || \
                     CASE WHEN a.attcollation <> 0 AND a.attcollation <> ty.typcollation \
                          THEN (SELECT format(' COLLATE %I.%I', cn.nspname, co.collname) FROM pg_catalog.pg_collation co \
                                JOIN pg_catalog.pg_namespace cn ON cn.oid = co.collnamespace WHERE co.oid = a.attcollation) \
                          ELSE '' END || \
                     CASE WHEN a.attidentity = 'a' THEN ' GENERATED ALWAYS AS IDENTITY' \
                          WHEN a.attidentity = 'd' THEN ' GENERATED BY DEFAULT AS IDENTITY' \
                          WHEN a.attgenerated <> '' THEN ' GENERATED ALWAYS AS (' || pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) \
                               || CASE a.attgenerated WHEN 's' THEN ') STORED' ELSE ') VIRTUAL' END \
                          WHEN ad.adbin IS NOT NULL THEN ' DEFAULT ' || pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) \
                          ELSE '' END \
                   END || CASE WHEN a.attnotnull THEN ' NOT NULL' ELSE '' END, E',\\n' ORDER BY a.attnum) \
                 FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_type ty ON ty.oid = a.atttypid \
                 LEFT JOIN pg_catalog.pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum \
                 WHERE a.attrelid = t.oid AND a.attnum > 0 AND NOT a.attisdropped)"
            );
            let constraints = "(SELECT string_agg(format('    CONSTRAINT %I %s', k.conname, pg_catalog.pg_get_constraintdef(k.oid)), \
                 E',\\n' ORDER BY position(k.contype::text IN 'puxfc'), k.conname) \
                 FROM pg_catalog.pg_constraint k WHERE k.conrelid = t.oid AND k.contype IN ('p','u','x','f','c'))";
            format!(
                "WITH t AS (SELECT c.oid, c.relname, c.relkind, c.relpersistence, c.relispartition, c.relpartbound, n.nspname \
                 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = {oid}) \
                 SELECT format('CREATE %sTABLE %I.%I', CASE t.relpersistence WHEN 'u' THEN 'UNLOGGED ' ELSE '' END, t.nspname, t.relname) || \
                   CASE WHEN t.relispartition \
                     THEN (SELECT format(' PARTITION OF %I.%I ', pn.nspname, pc.relname) FROM pg_catalog.pg_inherits h \
                           JOIN pg_catalog.pg_class pc ON pc.oid = h.inhparent \
                           JOIN pg_catalog.pg_namespace pn ON pn.oid = pc.relnamespace WHERE h.inhrelid = t.oid) \
                          || pg_catalog.pg_get_expr(t.relpartbound, t.oid) \
                     ELSE E' (\\n' || concat_ws(E',\\n', {columns}, {constraints}) || E'\\n)' END || \
                   CASE t.relkind WHEN 'p' THEN ' PARTITION BY ' || pg_catalog.pg_get_partkeydef(t.oid) ELSE '' END || ';' || {indexes} \
                 FROM t WHERE t.relkind IN ('r','p')",
                indexes = index_script("t.oid")
            )
        }
        NodeKind::View { schema, name, .. } | NodeKind::MatView { schema, name, .. } => {
            let create = if matches!(kind, NodeKind::View { .. }) { "CREATE OR REPLACE VIEW" } else { "CREATE MATERIALIZED VIEW" };
            format!(
                "SELECT format('{create} %I.%I', n.nspname, c.relname) \
                   || COALESCE(' WITH (' || array_to_string(c.reloptions, ', ') || ')', '') \
                   || E' AS\\n' || pg_catalog.pg_get_viewdef(c.oid, true) || {indexes} \
                 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = {oid}",
                indexes = index_script("c.oid"),
                oid = regclass(schema, name)
            )
        }
        NodeKind::PgRoutine { oid, .. } => format!(
            "SELECT rtrim(pg_catalog.pg_get_functiondef(p.oid), E'\\n') || ';' FROM pg_catalog.pg_proc p \
             WHERE p.oid = {}::oid AND p.prokind <> 'a'",
            quote_literal(oid)
        ),
        _ => return None,
    })
}

pub fn drop_script(kind: &NodeKind) -> Option<String> {
    let name = object_name(kind)?;
    Some(match kind {
        NodeKind::Table { .. } => format!("DROP TABLE IF EXISTS {name};\n"),
        NodeKind::View { .. } => format!("DROP VIEW IF EXISTS {name};\n"),
        NodeKind::MatView { .. } => format!("DROP MATERIALIZED VIEW IF EXISTS {name};\n"),
        // Overloads share a name, so the arguments say which one.
        NodeKind::PgRoutine { args, procedure, .. } => {
            format!("DROP {} IF EXISTS {name}({args});\n", if *procedure { "PROCEDURE" } else { "FUNCTION" })
        }
        _ => return None,
    })
}

/// The script for `mode` from the CREATE script [`script_query`] returned.
pub fn script(kind: &NodeKind, create: &str, mode: ScriptMode) -> String {
    let create = create.trim_end();
    match mode {
        ScriptMode::Drop => drop_script(kind).unwrap_or_default(),
        ScriptMode::DropAndCreate => format!("{}\n{create}\n", drop_script(kind).unwrap_or_default()),
        // The definitions are already CREATE OR REPLACE.
        ScriptMode::Create | ScriptMode::Alter => format!("{create}\n"),
    }
}

pub fn column_names_query(kind: &NodeKind) -> Option<String> {
    let (NodeKind::Table { schema, name, .. } | NodeKind::View { schema, name, .. } | NodeKind::MatView { schema, name, .. }) =
        kind
    else {
        return None;
    };
    Some(format!(
        "SELECT attname FROM pg_catalog.pg_attribute WHERE attrelid = {} AND attnum > 0 AND NOT attisdropped ORDER BY attnum",
        regclass(schema, name)
    ))
}

pub fn select_top_script(kind: &NodeKind, cols: &[String]) -> Option<String> {
    let name = object_name(kind)?;
    let list = if cols.is_empty() { "*".into() } else { cols.iter().map(|c| ident(c)).collect::<Vec<_>>().join(",\n       ") };
    Some(format!("SELECT {list}\nFROM {name}\nLIMIT 1000;\n"))
}

/// `CALL` for a procedure, `SELECT` for a function, with its parameters as a comment.
pub fn execute_script(kind: &NodeKind) -> Option<String> {
    let NodeKind::PgRoutine { args, procedure, .. } = kind else { return None };
    let name = object_name(kind)?;
    // A default can't end the comment early.
    let args = args.replace("*/", "* /");
    let hint = if args.is_empty() { String::new() } else { format!("/* {args} */") };
    Some(if *procedure { format!("CALL {name}({hint});\n") } else { format!("SELECT * FROM {name}({hint});\n") })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routine(procedure: bool) -> NodeKind {
        NodeKind::PgRoutine {
            db: "shop".into(),
            schema: "public".into(),
            name: "Add Tax".into(),
            oid: "16400".into(),
            args: "amount numeric, rate numeric".into(),
            procedure,
        }
    }

    #[test]
    fn names_are_quoted_when_needed() {
        let t = NodeKind::Table { db: "shop".into(), schema: "sales".into(), name: "Order Lines".into() };
        assert_eq!(object_name(&t).unwrap(), "sales.\"Order Lines\"");
        assert_eq!(regclass("s", "it's \"x\""), "'\"s\".\"it''s \"\"x\"\"\"'::regclass");
        assert_eq!(
            select_top_script(&t, &["id".into(), "Line No".into()]).unwrap(),
            "SELECT id,\n       \"Line No\"\nFROM sales.\"Order Lines\"\nLIMIT 1000;\n"
        );
    }

    #[test]
    fn routine_scripts_name_the_overload() {
        assert_eq!(
            drop_script(&routine(false)).unwrap(),
            "DROP FUNCTION IF EXISTS public.\"Add Tax\"(amount numeric, rate numeric);\n"
        );
        assert_eq!(execute_script(&routine(true)).unwrap(), "CALL public.\"Add Tax\"(/* amount numeric, rate numeric */);\n");
        let s = script(&routine(true), "CREATE OR REPLACE PROCEDURE x;", ScriptMode::DropAndCreate);
        assert!(s.starts_with("DROP PROCEDURE IF EXISTS") && s.ends_with("\n\nCREATE OR REPLACE PROCEDURE x;\n"), "{s}");
    }
}
