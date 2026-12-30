//! The Properties pane (F4) for PostgreSQL.

use super::explorer::regclass;
use super::quote_literal;
use crate::explorer::NodeKind;
use crate::properties::{Field, Fmt, PropQuery, f};

fn relation(schema: &str, name: &str, extra: Vec<Field>) -> PropQuery {
    let mut fields = vec![
        f("General", "Name", "c.relname", Fmt::Text),
        f("General", "Schema", "n.nspname", Fmt::Text),
        f("General", "Owner", "pg_catalog.pg_get_userbyid(c.relowner)", Fmt::Text),
        f("General", "OID", "c.oid", Fmt::Text),
        f("General", "Description", "pg_catalog.obj_description(c.oid, 'pg_class')", Fmt::Text),
    ];
    fields.extend(extra);
    PropQuery::postgres(
        fields,
        &format!(
            "FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             LEFT JOIN pg_catalog.pg_stat_all_tables st ON st.relid = c.oid WHERE c.oid = {}",
            regclass(schema, name)
        ),
    )
}

fn storage() -> Vec<Field> {
    let size = |x: &str| format!("pg_catalog.pg_size_pretty({x})");
    vec![
        f("Storage", "Rows (estimated)", "CASE WHEN c.reltuples >= 0 THEN c.reltuples::bigint END", Fmt::Int),
        f("Storage", "Total size", size("pg_catalog.pg_total_relation_size(c.oid)"), Fmt::Text),
        f("Storage", "Table size", size("pg_catalog.pg_table_size(c.oid)"), Fmt::Text),
        f("Storage", "Indexes size", size("pg_catalog.pg_indexes_size(c.oid)"), Fmt::Text),
        f(
            "Storage",
            "Tablespace",
            "COALESCE((SELECT spcname FROM pg_catalog.pg_tablespace s WHERE s.oid = c.reltablespace), '(database default)')",
            Fmt::Text,
        ),
        f("Maintenance", "Dead rows (estimated)", "st.n_dead_tup", Fmt::Int),
        f("Maintenance", "Last vacuum", "GREATEST(st.last_vacuum, st.last_autovacuum)", Fmt::Date),
        f("Maintenance", "Last analyze", "GREATEST(st.last_analyze, st.last_autoanalyze)", Fmt::Date),
    ]
}

pub fn query(kind: &NodeKind) -> Option<PropQuery> {
    let setting = |name: &str| format!("pg_catalog.current_setting('{name}')");
    Some(match kind {
        NodeKind::Server => PropQuery::postgres(
            vec![
                f("Server", "Version", setting("server_version"), Fmt::Text),
                f("Server", "Build", "pg_catalog.version()", Fmt::Text),
                f("Server", "Started", "pg_catalog.pg_postmaster_start_time()", Fmt::Date),
                f("Server", "Standby (in recovery)", "pg_catalog.pg_is_in_recovery()", Fmt::Bool),
                f("Server", "Time zone", setting("TimeZone"), Fmt::Text),
                f("Server", "Encoding", setting("server_encoding"), Fmt::Text),
                f("Resources", "Max connections", setting("max_connections"), Fmt::Int),
                f("Resources", "Shared buffers", setting("shared_buffers"), Fmt::Text),
                f("Resources", "Work memory", setting("work_mem"), Fmt::Text),
                f("Resources", "Effective cache size", setting("effective_cache_size"), Fmt::Text),
                f("Resources", "WAL level", setting("wal_level"), Fmt::Text),
            ],
            "",
        ),
        NodeKind::Database { db } => PropQuery::postgres(
            vec![
                f("General", "Name", "d.datname", Fmt::Text),
                f("General", "Owner", "pg_catalog.pg_get_userbyid(d.datdba)", Fmt::Text),
                f("General", "OID", "d.oid", Fmt::Text),
                f("General", "Description", "pg_catalog.shobj_description(d.oid, 'pg_database')", Fmt::Text),
                f(
                    "General",
                    "Size",
                    "CASE WHEN pg_catalog.has_database_privilege(d.oid, 'CONNECT') \
                     THEN pg_catalog.pg_size_pretty(pg_catalog.pg_database_size(d.oid)) END",
                    Fmt::Text,
                ),
                f("Options", "Encoding", "pg_catalog.pg_encoding_to_char(d.encoding)", Fmt::Text),
                f("Options", "Collation", "d.datcollate", Fmt::Text),
                f("Options", "Character type", "d.datctype", Fmt::Text),
                f("Options", "Connection limit", "CASE d.datconnlimit WHEN -1 THEN 'none' ELSE d.datconnlimit::text END", Fmt::Text),
                f("Options", "Template", "d.datistemplate", Fmt::Bool),
                f(
                    "Activity",
                    "Connections",
                    "(SELECT count(*) FROM pg_catalog.pg_stat_activity a WHERE a.datid = d.oid)",
                    Fmt::Int,
                ),
            ],
            &format!("FROM pg_catalog.pg_database d WHERE d.datname = {}", quote_literal(db)),
        ),
        NodeKind::Table { schema, name, .. } => {
            let kind = "CASE c.relkind WHEN 'p' THEN 'partitioned table' WHEN 'f' THEN 'foreign table' \
                 ELSE CASE WHEN c.relispartition THEN 'partition' ELSE 'table' END END";
            let mut v = vec![
                f("General", "Kind", kind, Fmt::Text),
                f("Options", "Unlogged", "c.relpersistence = 'u'", Fmt::Bool),
                f("Options", "Row-level security", "c.relrowsecurity", Fmt::Bool),
            ];
            v.extend(storage());
            relation(schema, name, v)
        }
        NodeKind::View { schema, name, .. } => {
            relation(schema, name, vec![f("Options", "Options", "array_to_string(c.reloptions, ', ')", Fmt::Text)])
        }
        NodeKind::MatView { schema, name, .. } => {
            let mut v = vec![f("Options", "Populated", "c.relispopulated", Fmt::Bool)];
            v.extend(storage());
            relation(schema, name, v)
        }
        NodeKind::PgRoutine { oid, .. } => PropQuery::postgres(
            vec![
                f("General", "Name", "p.proname", Fmt::Text),
                f("General", "Schema", "n.nspname", Fmt::Text),
                f("General", "Owner", "pg_catalog.pg_get_userbyid(p.proowner)", Fmt::Text),
                f("General", "OID", "p.oid", Fmt::Text),
                f("General", "Description", "pg_catalog.obj_description(p.oid, 'pg_proc')", Fmt::Text),
                f(
                    "Definition",
                    "Kind",
                    "CASE p.prokind WHEN 'p' THEN 'procedure' WHEN 'a' THEN 'aggregate' WHEN 'w' THEN 'window function' ELSE 'function' END",
                    Fmt::Text,
                ),
                f("Definition", "Arguments", "pg_catalog.pg_get_function_arguments(p.oid)", Fmt::Text),
                f("Definition", "Returns", "pg_catalog.pg_get_function_result(p.oid)", Fmt::Text),
                f("Definition", "Language", "l.lanname", Fmt::Text),
                f(
                    "Options",
                    "Volatility",
                    "CASE p.provolatile WHEN 'i' THEN 'immutable' WHEN 's' THEN 'stable' ELSE 'volatile' END",
                    Fmt::Text,
                ),
                f("Options", "Strict", "p.proisstrict", Fmt::Bool),
                f("Options", "Security definer", "p.prosecdef", Fmt::Bool),
            ],
            &format!(
                "FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
                 JOIN pg_catalog.pg_language l ON l.oid = p.prolang WHERE p.oid = {}::oid",
                quote_literal(oid)
            ),
        ),
        NodeKind::Column { object_id, name, .. } => PropQuery::postgres(
            vec![
                f("General", "Name", "a.attname", Fmt::Text),
                f("General", "Data type", "pg_catalog.format_type(a.atttypid, a.atttypmod)", Fmt::Text),
                f("General", "Nullable", "NOT a.attnotnull", Fmt::Bool),
                f("General", "Position", "a.attnum", Fmt::Int),
                f("General", "Description", "pg_catalog.col_description(a.attrelid, a.attnum)", Fmt::Text),
                f(
                    "Value",
                    "Default",
                    "CASE WHEN a.attgenerated = '' THEN pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) END",
                    Fmt::Text,
                ),
                f(
                    "Value",
                    "Generated as",
                    "CASE WHEN a.attgenerated <> '' THEN pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) END",
                    Fmt::Text,
                ),
                f("Value", "Identity", "CASE a.attidentity WHEN 'a' THEN 'always' WHEN 'd' THEN 'by default' ELSE 'no' END", Fmt::Text),
                f("Value", "Collation", "(SELECT collname FROM pg_catalog.pg_collation k WHERE k.oid = a.attcollation)", Fmt::Text),
            ],
            &format!(
                "FROM pg_catalog.pg_attribute a \
                 LEFT JOIN pg_catalog.pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum \
                 WHERE a.attrelid = {object_id} AND a.attname = {} AND NOT a.attisdropped",
                quote_literal(name)
            ),
        ),
        NodeKind::Index { object_id, name, .. } => PropQuery::postgres(
            vec![
                f("General", "Name", "c.relname", Fmt::Text),
                f("General", "Access method", "am.amname", Fmt::Text),
                f("General", "Unique", "i.indisunique", Fmt::Bool),
                f("General", "Primary key", "i.indisprimary", Fmt::Bool),
                f("General", "Valid", "i.indisvalid", Fmt::Bool),
                f("Definition", "Definition", "pg_catalog.pg_get_indexdef(i.indexrelid)", Fmt::Text),
                f("Definition", "Filter", "pg_catalog.pg_get_expr(i.indpred, i.indrelid)", Fmt::Text),
                f("Storage", "Size", "pg_catalog.pg_size_pretty(pg_catalog.pg_relation_size(c.oid))", Fmt::Text),
                f("Storage", "Scans", "st.idx_scan", Fmt::Int),
            ],
            &format!(
                "FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid \
                 JOIN pg_catalog.pg_am am ON am.oid = c.relam \
                 LEFT JOIN pg_catalog.pg_stat_all_indexes st ON st.indexrelid = c.oid \
                 WHERE i.indrelid = {object_id} AND c.relname = {}",
                quote_literal(name)
            ),
        ),
        NodeKind::Login { name } => PropQuery::postgres(
            vec![
                f("General", "Name", "r.rolname", Fmt::Text),
                f("General", "OID", "r.oid", Fmt::Text),
                f("General", "Description", "pg_catalog.shobj_description(r.oid, 'pg_authid')", Fmt::Text),
                f("Privileges", "Can log in", "r.rolcanlogin", Fmt::Bool),
                f("Privileges", "Superuser", "r.rolsuper", Fmt::Bool),
                f("Privileges", "Create databases", "r.rolcreatedb", Fmt::Bool),
                f("Privileges", "Create roles", "r.rolcreaterole", Fmt::Bool),
                f("Privileges", "Replication", "r.rolreplication", Fmt::Bool),
                f("Privileges", "Bypass row security", "r.rolbypassrls", Fmt::Bool),
                f("Options", "Connection limit", "CASE r.rolconnlimit WHEN -1 THEN 'none' ELSE r.rolconnlimit::text END", Fmt::Text),
                f("Options", "Password expires", "NULLIF(r.rolvaliduntil, 'infinity')", Fmt::Date),
                f(
                    "Membership",
                    "Member of",
                    "(SELECT string_agg(g.rolname, ', ' ORDER BY g.rolname) FROM pg_catalog.pg_auth_members m \
                     JOIN pg_catalog.pg_roles g ON g.oid = m.roleid WHERE m.member = r.oid)",
                    Fmt::Text,
                ),
            ],
            &format!("FROM pg_catalog.pg_roles r WHERE r.rolname = {}", quote_literal(name)),
        ),
        _ => return None,
    })
}
