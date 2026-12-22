//! The Properties pane (F4): read-only facts about the node selected in Object Explorer.
//!
//! Each node kind maps to one single-row catalog query. Every value is cast to `nvarchar` on
//! the server, so `sql_variant` (SERVERPROPERTY, LOGINPROPERTY) and dates come back as text,
//! and the query only uses catalog views that exist on SQL Server 2008 and later and that any
//! user who can see the object can read.

use crate::db::{Cell, ConnectionInfo, ServerFacts};
use crate::engine::Engine;
use crate::explorer::{NodeKind, job_id_sql, type_spec};
use crate::sql::{quote_ident, quote_literal};

/// How a raw value is shown.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Fmt {
    Text,
    /// `1` / `0` shown as True / False.
    Bool,
    /// `yyyy-mm-dd hh:mi:ss`.
    Date,
    /// An integer with thousands separators.
    Int,
    /// A count of 8 KB pages shown in MB.
    Pages,
    /// `name|max_length|precision|scale` shown as `nvarchar(50)` etc.
    Type,
    /// An Agent duration packed as the integer `HHMMSS`, shown as `h:mm:ss`.
    Duration,
    /// An Agent schedule's `freq_*` and `active_*` columns joined with `|` (see
    /// [`schedule_columns`]), shown as a sentence.
    Schedule,
}

#[derive(Debug, Clone)]
pub(crate) struct Field {
    category: &'static str,
    label: &'static str,
    expr: String,
    fmt: Fmt,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Property {
    pub category: &'static str,
    pub label: &'static str,
    pub value: String,
}

/// A query plus the labels and formats of its columns.
#[derive(Debug, Clone)]
pub struct PropQuery {
    pub sql: String,
    fields: Vec<Field>,
}

impl PropQuery {
    fn new(fields: Vec<Field>, from: &str) -> Self {
        let cols: Vec<String> = fields
            .iter()
            .map(|f| match f.fmt {
                Fmt::Date => format!("CONVERT(nvarchar(30), CAST({} AS datetime2(0)), 120)", f.expr),
                _ => format!("CAST({} AS nvarchar(4000))", f.expr),
            })
            .collect();
        // The XML .value() used to join column and role names needs QUOTED_IDENTIFIER ON, and
        // a connection's default can be OFF. The SET returns no result set.
        let sql = format!("SET QUOTED_IDENTIFIER ON;\nSELECT {}\n{from}", cols.join(",\n       "));
        Self { sql: sql.trim_end().to_string(), fields }
    }

    pub(crate) fn postgres(fields: Vec<Field>, from: &str) -> Self {
        let cols: Vec<String> = fields
            .iter()
            .map(|f| match f.fmt {
                Fmt::Date => format!("to_char({}, 'YYYY-MM-DD HH24:MI:SS')", f.expr),
                Fmt::Bool => format!("({})::int::text", f.expr),
                _ => format!("({})::text", f.expr),
            })
            .collect();
        let sql = format!("SELECT {}\n{from}", cols.join(",\n       "));
        Self { sql: sql.trim_end().to_string(), fields }
    }

    /// Turns the first result row into labelled, formatted properties.
    pub fn parse(&self, rows: &[Vec<Cell>]) -> Result<Vec<Property>, String> {
        let Some(row) = rows.first() else {
            return Err("The object was not found. It may have been dropped or renamed: refresh Object Explorer.".into());
        };
        Ok(self
            .fields
            .iter()
            .enumerate()
            .map(|(i, f)| Property {
                category: f.category,
                label: f.label,
                value: format_value(row.get(i).cloned().flatten().as_deref(), f.fmt),
            })
            .collect())
    }
}

pub(crate) fn f(category: &'static str, label: &'static str, expr: impl Into<String>, fmt: Fmt) -> Field {
    Field { category, label, expr: expr.into(), fmt }
}

pub fn format_value(v: Option<&str>, fmt: Fmt) -> String {
    let Some(v) = v else { return String::new() };
    match fmt {
        Fmt::Text | Fmt::Date => v.to_string(),
        Fmt::Bool => match v {
            "1" => "True".into(),
            "0" => "False".into(),
            _ => v.to_string(),
        },
        Fmt::Int => v.parse::<i64>().map(group_thousands).unwrap_or_else(|_| v.to_string()),
        Fmt::Pages => match v.parse::<f64>() {
            Ok(p) => format!("{:.2}", p * 8.0 / 1024.0),
            Err(_) => v.to_string(),
        },
        Fmt::Type => {
            let p: Vec<&str> = v.split('|').collect();
            match p.as_slice() {
                [ty, len, prec, scale] => type_spec(ty, len, prec, scale),
                _ => v.to_string(),
            }
        }
        Fmt::Duration => match v.parse::<i64>() {
            Ok(d) => format!("{}:{:02}:{:02}", d / 10000, d / 100 % 100, d % 100),
            Err(_) => v.to_string(),
        },
        Fmt::Schedule => {
            let n: Vec<i64> = v.split('|').filter_map(|x| x.parse().ok()).collect();
            match <[i64; 10]>::try_from(n) {
                Ok(n) => describe_schedule(&n),
                Err(_) => v.to_string(),
            }
        }
    }
}

/// The `sysschedules` columns `Fmt::Schedule` reads, in order, for a table aliased `sc`.
pub fn schedule_columns() -> String {
    [
        "freq_type",
        "freq_interval",
        "freq_subday_type",
        "freq_subday_interval",
        "freq_relative_interval",
        "freq_recurrence_factor",
        "active_start_date",
        "active_end_date",
        "active_start_time",
        "active_end_time",
    ]
    .iter()
    .map(|c| format!("CAST(sc.{c} AS nvarchar(12))"))
    .collect::<Vec<_>>()
    .join(" + N'|' + ")
}

/// `yyyymmdd` as `yyyy-mm-dd`.
fn agent_date(d: i64) -> String {
    format!("{:04}-{:02}-{:02}", d / 10000, d / 100 % 100, d % 100)
}

/// `hhmmss` as `hh:mm:ss`.
fn agent_time(t: i64) -> String {
    format!("{:02}:{:02}:{:02}", t / 10000, t / 100 % 100, t % 100)
}

fn plural(n: i64, unit: &str) -> String {
    if n == 1 { unit.to_string() } else { format!("{n} {unit}s") }
}

/// A schedule as SSMS's summary sentence, from the columns of [`schedule_columns`].
fn describe_schedule(n: &[i64; 10]) -> String {
    let [ty, interval, subday_type, subday_interval, relative, recurrence, start_date, end_date, start_time, end_time] =
        *n;
    const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    let recurs = match ty {
        1 => return format!("Once on {} at {}", agent_date(start_date), agent_time(start_time)),
        64 => return "Start automatically when SQL Server Agent starts".into(),
        128 => return "Start whenever the CPUs become idle".into(),
        4 => format!("Every {}", plural(interval, "day")),
        8 => {
            let days: Vec<&str> = (0..7).filter(|i| interval & (1 << i) != 0).map(|i| DAYS[i]).collect();
            format!("Every {} on {}", plural(recurrence, "week"), days.join(", "))
        }
        16 => format!("Day {interval} of every {}", plural(recurrence, "month")),
        32 => {
            let which = match relative {
                1 => "first",
                2 => "second",
                4 => "third",
                8 => "fourth",
                16 => "last",
                _ => "?",
            };
            let day = match interval {
                1..=7 => DAYS[interval as usize - 1],
                8 => "day",
                9 => "weekday",
                10 => "weekend day",
                _ => "?",
            };
            format!("The {which} {day} of every {}", plural(recurrence, "month"))
        }
        _ => return format!("Unknown frequency type {ty}"),
    };
    let when = match subday_type {
        2 | 4 | 8 => {
            let unit = match subday_type {
                2 => "second",
                4 => "minute",
                _ => "hour",
            };
            format!(
                "every {} between {} and {}",
                plural(subday_interval, unit),
                agent_time(start_time),
                agent_time(end_time)
            )
        }
        _ => format!("at {}", agent_time(start_time)),
    };
    let mut out = format!("{recurs} {when}, starting {}", agent_date(start_date));
    if end_date != 99991231 {
        out.push_str(&format!(", ending {}", agent_date(end_date)));
    }
    out
}

/// An Agent `yyyymmdd` date and `hhmmss` time column pair as a datetime, or NULL when not set.
fn agent_datetime(date: &str, time: &str) -> String {
    format!(
        "CASE WHEN {date} > 0 THEN DATEADD(second, {time} / 10000 * 3600 + {time} / 100 % 100 * 60 + {time} % 100, \
         CONVERT(datetime, CAST({date} AS char(8)), 112)) END"
    )
}

/// The text of a step's on-success or on-failure action.
fn step_action(action: &str, step: &str) -> String {
    format!(
        "CASE {action} WHEN 1 THEN N'Quit the job reporting success' WHEN 2 THEN N'Quit the job reporting failure' \
         WHEN 3 THEN N'Go to the next step' WHEN 4 THEN N'Go to step ' + CAST({step} AS nvarchar(10)) END"
    )
}

/// The text of a run outcome (`sysjobservers.last_run_outcome`, `sysjobsteps.last_run_outcome`).
fn run_outcome(col: &str) -> String {
    format!(
        "CASE {col} WHEN 0 THEN N'Failed' WHEN 1 THEN N'Succeeded' WHEN 2 THEN N'Retry' WHEN 3 THEN N'Canceled' \
         WHEN 4 THEN N'In progress' ELSE N'Unknown' END"
    )
}

fn group_thousands(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

/// What the pane calls this kind of node, e.g. "Table".
pub fn type_name(kind: &NodeKind) -> &'static str {
    match kind {
        NodeKind::Server => "Server",
        NodeKind::Database { .. } => "Database",
        NodeKind::Table { .. } => "Table",
        NodeKind::View { .. } => "View",
        NodeKind::Procedure { .. } => "Stored Procedure",
        NodeKind::Function { .. } | NodeKind::PgRoutine { procedure: false, .. } => "Function",
        NodeKind::PgRoutine { .. } => "Procedure",
        NodeKind::MatView { .. } => "Materialized View",
        NodeKind::Column { .. } => "Column",
        NodeKind::Index { .. } => "Index",
        NodeKind::Login { .. } => "Login",
        NodeKind::AgentFolder => "SQL Server Agent",
        NodeKind::Job { .. } => "Job",
        NodeKind::JobStep { .. } => "Job Step",
        NodeKind::JobSchedule { .. } => "Schedule",
        NodeKind::Leaf => "Item",
        _ => "Folder",
    }
}

/// Properties that come from the connection rather than the server.
pub fn connection_properties(info: &ConnectionInfo, facts: Option<&ServerFacts>) -> Vec<Property> {
    let c = |label, value: String| Property { category: "Connection", label, value };
    let mut v = vec![
        c("Server name", info.server.clone()),
        c("Server type", info.engine.label().to_string()),
        c("Authentication", info.auth_label().to_string()),
        c("User name", info.display_user()),
        c("Encryption", info.encrypt.label(info.engine).to_string()),
        c("Trust server certificate", if info.trust_server_certificate { "True" } else { "False" }.into()),
    ];
    if let Some(f) = facts {
        v.push(c("Login", f.login.clone()));
        v.push(c(if info.engine == Engine::Postgres { "Process ID" } else { "SPID" }, f.spid.to_string()));
    }
    v
}

/// `(SELECT MS_Description ...)` for an object (minor 0) or one of its columns.
fn description(d: &str, major: &str, minor: &str) -> String {
    format!(
        "(SELECT TOP (1) CAST(ep.value AS nvarchar(4000)) FROM {d}.sys.extended_properties ep \
         WHERE ep.class = 1 AND ep.major_id = {major} AND ep.minor_id = {minor} AND ep.name = N'MS_Description')"
    )
}

/// `SUM(used_pages)` of a table's or index's allocation units.
fn used_pages(d: &str, object: &str, index_filter: &str) -> String {
    format!(
        "(SELECT SUM(a.used_pages) FROM {d}.sys.partitions p \
         JOIN {d}.sys.allocation_units a ON a.container_id = p.partition_id \
         WHERE p.object_id = {object} AND {index_filter})"
    )
}

fn rows(d: &str, object: &str, index_filter: &str) -> String {
    format!("(SELECT SUM(p.rows) FROM {d}.sys.partitions p WHERE p.object_id = {object} AND {index_filter})")
}

/// `N'[db].[schema].[name]'` wrapped in OBJECT_ID.
fn object_id(db: &str, schema: &str, name: &str) -> String {
    format!("OBJECT_ID({})", quote_literal(&format!("{}.{}.{}", quote_ident(db), quote_ident(schema), quote_ident(name))))
}

/// Comma-separated index columns, in key order or (for included columns) column order.
fn index_columns(d: &str, included: bool) -> String {
    let (filter, order) = if included { ("1", "ic.index_column_id") } else { ("0", "ic.key_ordinal") };
    format!(
        "STUFF((SELECT N', ' + QUOTENAME(c.name) + CASE WHEN ic.is_descending_key = 1 THEN N' DESC' ELSE N'' END \
         FROM {d}.sys.index_columns ic JOIN {d}.sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
         WHERE ic.object_id = i.object_id AND ic.index_id = i.index_id AND ic.is_included_column = {filter} \
         ORDER BY {order} FOR XML PATH(''), TYPE).value('.', 'nvarchar(max)'), 1, 2, N'')"
    )
}

/// The query for a node on `engine`, or `None` when it has no properties.
pub fn query_for(engine: Engine, kind: &NodeKind) -> Option<PropQuery> {
    match engine {
        Engine::SqlServer => query(kind),
        Engine::Postgres => crate::pg::properties::query(kind),
    }
}

/// The SQL Server properties query for a node, or None for folders.
pub fn query(kind: &NodeKind) -> Option<PropQuery> {
    use Fmt::*;
    Some(match kind {
        NodeKind::Server => {
            let cfg = |name: &str| format!("(SELECT value_in_use FROM sys.configurations WHERE name = N'{name}')");
            PropQuery::new(
                vec![
                    f("General", "Name", "SERVERPROPERTY('ServerName')", Text),
                    f("General", "Machine name", "SERVERPROPERTY('MachineName')", Text),
                    f("General", "Instance", "ISNULL(CAST(SERVERPROPERTY('InstanceName') AS nvarchar(128)), N'(default)')", Text),
                    f("General", "Edition", "SERVERPROPERTY('Edition')", Text),
                    f(
                        "General",
                        "Engine edition",
                        "CASE CAST(SERVERPROPERTY('EngineEdition') AS int) WHEN 1 THEN N'Personal or Desktop' \
                         WHEN 2 THEN N'Standard' WHEN 3 THEN N'Enterprise' WHEN 4 THEN N'Express' \
                         WHEN 5 THEN N'Azure SQL Database' WHEN 6 THEN N'Azure Synapse Analytics' \
                         WHEN 8 THEN N'Azure SQL Managed Instance' WHEN 9 THEN N'Azure SQL Edge' \
                         ELSE CAST(SERVERPROPERTY('EngineEdition') AS nvarchar(10)) END",
                        Text,
                    ),
                    f("General", "Version", "SERVERPROPERTY('ProductVersion')", Text),
                    f("General", "Product level", "SERVERPROPERTY('ProductLevel')", Text),
                    f("General", "Update level", "SERVERPROPERTY('ProductUpdateLevel')", Text),
                    f("General", "Collation", "SERVERPROPERTY('Collation')", Text),
                    f("General", "Clustered", "SERVERPROPERTY('IsClustered')", Bool),
                    f("General", "Always On availability groups", "SERVERPROPERTY('IsHadrEnabled')", Bool),
                    f("General", "Started", "(SELECT create_date FROM sys.databases WHERE name = N'tempdb')", Date),
                    f(
                        "Security",
                        "Server authentication",
                        "CASE CAST(SERVERPROPERTY('IsIntegratedSecurityOnly') AS int) WHEN 1 THEN N'Windows Authentication' \
                         ELSE N'SQL Server and Windows Authentication' END",
                        Text,
                    ),
                    f("Configuration", "Min server memory (MB)", cfg("min server memory (MB)"), Int),
                    f("Configuration", "Max server memory (MB)", cfg("max server memory (MB)"), Int),
                    f("Configuration", "Max degree of parallelism", cfg("max degree of parallelism"), Int),
                    f("Configuration", "Cost threshold for parallelism", cfg("cost threshold for parallelism"), Int),
                ],
                "",
            )
        }
        NodeKind::Database { db } => {
            let files = |filter: &str| {
                format!(
                    "(SELECT SUM(CAST(mf.size AS bigint)) FROM sys.master_files mf WHERE mf.database_id = d.database_id{filter})"
                )
            };
            PropQuery::new(
                vec![
                    f("General", "Name", "d.name", Text),
                    f("General", "Status", "d.state_desc", Text),
                    f("General", "Owner", "SUSER_SNAME(d.owner_sid)", Text),
                    f("General", "Date created", "d.create_date", Date),
                    f("General", "Database ID", "d.database_id", Text),
                    f("Size", "Size (MB)", files(""), Pages),
                    f("Size", "Data files (MB)", files(" AND mf.type = 0"), Pages),
                    f("Size", "Log files (MB)", files(" AND mf.type = 1"), Pages),
                    f("Options", "Recovery model", "d.recovery_model_desc", Text),
                    f("Options", "Compatibility level", "d.compatibility_level", Text),
                    f("Options", "Collation", "d.collation_name", Text),
                    f("Options", "Page verify", "d.page_verify_option_desc", Text),
                    f("Options", "Restrict access", "d.user_access_desc", Text),
                    f("Options", "Read-only", "d.is_read_only", Bool),
                    f("Options", "Auto close", "d.is_auto_close_on", Bool),
                    f("Options", "Auto shrink", "d.is_auto_shrink_on", Bool),
                    f("Options", "Auto create statistics", "d.is_auto_create_stats_on", Bool),
                    f("Options", "Auto update statistics", "d.is_auto_update_stats_on", Bool),
                    f("Options", "Auto update statistics asynchronously", "d.is_auto_update_stats_async_on", Bool),
                    f("Advanced", "Snapshot isolation", "d.snapshot_isolation_state_desc", Text),
                    f("Advanced", "Read committed snapshot", "d.is_read_committed_snapshot_on", Bool),
                    f("Advanced", "Service Broker enabled", "d.is_broker_enabled", Bool),
                    f("Advanced", "Trustworthy", "d.is_trustworthy_on", Bool),
                    f("Advanced", "Encrypted", "d.is_encrypted", Bool),
                ],
                &format!("FROM sys.databases d WHERE d.name = {}", quote_literal(db)),
            )
        }
        NodeKind::Table { db, schema, name } => {
            let d = &quote_ident(db);
            PropQuery::new(
                vec![
                    f("General", "Name", "t.name", Text),
                    f("General", "Schema", "s.name", Text),
                    f("General", "Created", "t.create_date", Date),
                    f("General", "Last modified", "t.modify_date", Date),
                    f("General", "Object ID", "t.object_id", Text),
                    f("General", "System object", "t.is_ms_shipped", Bool),
                    f("General", "Description", description(d, "t.object_id", "0"), Text),
                    f("Storage", "Row count", rows(d, "t.object_id", "p.index_id IN (0, 1)"), Int),
                    f("Storage", "Data space (MB)", used_pages(d, "t.object_id", "p.index_id IN (0, 1)"), Pages),
                    f("Storage", "Index space (MB)", used_pages(d, "t.object_id", "p.index_id > 1"), Pages),
                    f(
                        "Storage",
                        "Partitions",
                        format!("(SELECT COUNT(*) FROM {d}.sys.partitions p WHERE p.object_id = t.object_id AND p.index_id IN (0, 1))"),
                        Int,
                    ),
                    f(
                        "Storage",
                        "Filegroup / partition scheme",
                        format!(
                            "(SELECT ds.name FROM {d}.sys.indexes i JOIN {d}.sys.data_spaces ds ON ds.data_space_id = i.data_space_id \
                             WHERE i.object_id = t.object_id AND i.index_id IN (0, 1))"
                        ),
                        Text,
                    ),
                    f(
                        "Storage",
                        "Text filegroup",
                        format!("(SELECT ds.name FROM {d}.sys.data_spaces ds WHERE ds.data_space_id = t.lob_data_space_id)"),
                        Text,
                    ),
                    f(
                        "Storage",
                        "Heap",
                        format!(
                            "CASE WHEN EXISTS (SELECT 1 FROM {d}.sys.indexes i WHERE i.object_id = t.object_id AND i.index_id = 0) \
                             THEN 1 ELSE 0 END"
                        ),
                        Bool,
                    ),
                    f(
                        "Options",
                        "Columns",
                        format!("(SELECT COUNT(*) FROM {d}.sys.columns c WHERE c.object_id = t.object_id)"),
                        Int,
                    ),
                    f("Options", "Lock escalation", "t.lock_escalation_desc", Text),
                    f("Options", "ANSI NULLs", "t.uses_ansi_nulls", Bool),
                    f("Options", "Replicated", "t.is_replicated", Bool),
                ],
                &format!(
                    "FROM {d}.sys.tables t JOIN {d}.sys.schemas s ON s.schema_id = t.schema_id WHERE t.object_id = {}",
                    object_id(db, schema, name)
                ),
            )
        }
        NodeKind::View { db, schema, name } => {
            let d = &quote_ident(db);
            PropQuery::new(
                vec![
                    f("General", "Name", "v.name", Text),
                    f("General", "Schema", "s.name", Text),
                    f("General", "Created", "v.create_date", Date),
                    f("General", "Last modified", "v.modify_date", Date),
                    f("General", "Object ID", "v.object_id", Text),
                    f("General", "System object", "v.is_ms_shipped", Bool),
                    f("General", "Description", description(d, "v.object_id", "0"), Text),
                    f(
                        "Options",
                        "Columns",
                        format!("(SELECT COUNT(*) FROM {d}.sys.columns c WHERE c.object_id = v.object_id)"),
                        Int,
                    ),
                    f("Options", "Schema bound", "m.is_schema_bound", Bool),
                    f("Options", "Check option", "v.with_check_option", Bool),
                    f(
                        "Options",
                        "Indexed",
                        format!(
                            "CASE WHEN EXISTS (SELECT 1 FROM {d}.sys.indexes i WHERE i.object_id = v.object_id AND i.index_id > 0) \
                             THEN 1 ELSE 0 END"
                        ),
                        Bool,
                    ),
                    f("Options", "ANSI NULLs", "m.uses_ansi_nulls", Bool),
                    f("Options", "Quoted identifier", "m.uses_quoted_identifier", Bool),
                ],
                &format!(
                    "FROM {d}.sys.views v JOIN {d}.sys.schemas s ON s.schema_id = v.schema_id \
                     LEFT JOIN {d}.sys.sql_modules m ON m.object_id = v.object_id WHERE v.object_id = {}",
                    object_id(db, schema, name)
                ),
            )
        }
        NodeKind::Procedure { db, schema, name } => {
            let d = &quote_ident(db);
            PropQuery::new(
                vec![
                    f("General", "Name", "o.name", Text),
                    f("General", "Schema", "s.name", Text),
                    f("General", "Created", "o.create_date", Date),
                    f("General", "Last modified", "o.modify_date", Date),
                    f("General", "Object ID", "o.object_id", Text),
                    f("General", "Type", "o.type_desc", Text),
                    f("General", "System object", "o.is_ms_shipped", Bool),
                    f("General", "Description", description(d, "o.object_id", "0"), Text),
                    f(
                        "Options",
                        "Parameters",
                        format!("(SELECT COUNT(*) FROM {d}.sys.parameters pa WHERE pa.object_id = o.object_id)"),
                        Int,
                    ),
                    f("Options", "Execute as", execute_as(d), Text),
                    f("Options", "Recompile", "m.is_recompiled", Bool),
                    f("Options", "Runs at startup", "o.is_auto_executed", Bool),
                    f("Options", "ANSI NULLs", "m.uses_ansi_nulls", Bool),
                    f("Options", "Quoted identifier", "m.uses_quoted_identifier", Bool),
                ],
                &format!(
                    "FROM {d}.sys.procedures o JOIN {d}.sys.schemas s ON s.schema_id = o.schema_id \
                     LEFT JOIN {d}.sys.sql_modules m ON m.object_id = o.object_id WHERE o.object_id = {}",
                    object_id(db, schema, name)
                ),
            )
        }
        NodeKind::Function { db, schema, name, .. } => {
            let d = &quote_ident(db);
            PropQuery::new(
                vec![
                    f("General", "Name", "o.name", Text),
                    f("General", "Schema", "s.name", Text),
                    f("General", "Created", "o.create_date", Date),
                    f("General", "Last modified", "o.modify_date", Date),
                    f("General", "Object ID", "o.object_id", Text),
                    f(
                        "General",
                        "Type",
                        "CASE o.type WHEN 'FN' THEN N'Scalar' WHEN 'IF' THEN N'Inline table-valued' \
                         WHEN 'TF' THEN N'Multi-statement table-valued' WHEN 'FS' THEN N'CLR scalar' \
                         WHEN 'FT' THEN N'CLR table-valued' WHEN 'AF' THEN N'CLR aggregate' ELSE o.type_desc END",
                        Text,
                    ),
                    f("General", "System object", "o.is_ms_shipped", Bool),
                    f("General", "Description", description(d, "o.object_id", "0"), Text),
                    f(
                        "Options",
                        "Returns",
                        format!(
                            "CASE WHEN o.type IN ('IF', 'TF', 'FT') THEN N'table' ELSE \
                             (SELECT ty.name + N'|' + CAST(pa.max_length AS nvarchar(10)) + N'|' + CAST(pa.precision AS nvarchar(10)) \
                                     + N'|' + CAST(pa.scale AS nvarchar(10)) \
                              FROM {d}.sys.parameters pa JOIN {d}.sys.types ty ON ty.user_type_id = pa.user_type_id \
                              WHERE pa.object_id = o.object_id AND pa.parameter_id = 0) END"
                        ),
                        Type,
                    ),
                    f(
                        "Options",
                        "Parameters",
                        format!(
                            "(SELECT COUNT(*) FROM {d}.sys.parameters pa WHERE pa.object_id = o.object_id AND pa.parameter_id > 0)"
                        ),
                        Int,
                    ),
                    f("Options", "Schema bound", "m.is_schema_bound", Bool),
                    f("Options", "Execute as", execute_as(d), Text),
                    f("Options", "ANSI NULLs", "m.uses_ansi_nulls", Bool),
                    f("Options", "Quoted identifier", "m.uses_quoted_identifier", Bool),
                ],
                &format!(
                    "FROM {d}.sys.objects o JOIN {d}.sys.schemas s ON s.schema_id = o.schema_id \
                     LEFT JOIN {d}.sys.sql_modules m ON m.object_id = o.object_id WHERE o.object_id = {}",
                    object_id(db, schema, name)
                ),
            )
        }
        NodeKind::Column { db, object_id, name } => {
            let d = &quote_ident(db);
            PropQuery::new(
                vec![
                    f("General", "Name", "c.name", Text),
                    f("General", "Position", "c.column_id", Int),
                    f(
                        "General",
                        "Data type",
                        "ty.name + N'|' + CAST(c.max_length AS nvarchar(10)) + N'|' + CAST(c.precision AS nvarchar(10)) \
                         + N'|' + CAST(c.scale AS nvarchar(10))",
                        Type,
                    ),
                    f("General", "Allow nulls", "c.is_nullable", Bool),
                    f("General", "Collation", "c.collation_name", Text),
                    f("General", "Description", description(d, "c.object_id", "c.column_id"), Text),
                    f(
                        "Keys",
                        "Primary key",
                        format!(
                            "CASE WHEN EXISTS (SELECT 1 FROM {d}.sys.index_columns ic JOIN {d}.sys.indexes i \
                             ON i.object_id = ic.object_id AND i.index_id = ic.index_id \
                             WHERE i.is_primary_key = 1 AND ic.object_id = c.object_id AND ic.column_id = c.column_id) \
                             THEN 1 ELSE 0 END"
                        ),
                        Bool,
                    ),
                    f("Keys", "Default", "dc.definition", Text),
                    f("Keys", "Default constraint", "dc.name", Text),
                    f("Identity", "Identity", "c.is_identity", Bool),
                    f("Identity", "Identity seed", "idc.seed_value", Text),
                    f("Identity", "Identity increment", "idc.increment_value", Text),
                    f("Identity", "RowGuid", "c.is_rowguidcol", Bool),
                    f("Computed", "Computed", "c.is_computed", Bool),
                    f("Computed", "Formula", "cc.definition", Text),
                    f("Computed", "Persisted", "cc.is_persisted", Bool),
                    f("Computed", "Sparse", "c.is_sparse", Bool),
                ],
                &format!(
                    "FROM {d}.sys.columns c JOIN {d}.sys.types ty ON ty.user_type_id = c.user_type_id \
                     LEFT JOIN {d}.sys.computed_columns cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id \
                     LEFT JOIN {d}.sys.default_constraints dc ON dc.parent_object_id = c.object_id AND dc.parent_column_id = c.column_id \
                     LEFT JOIN {d}.sys.identity_columns idc ON idc.object_id = c.object_id AND idc.column_id = c.column_id \
                     WHERE c.object_id = {object_id} AND c.name = {}",
                    quote_literal(name)
                ),
            )
        }
        NodeKind::Index { db, object_id, name } => {
            let d = &quote_ident(db);
            let this = "p.index_id = i.index_id";
            PropQuery::new(
                vec![
                    f("General", "Name", "i.name", Text),
                    f("General", "Index ID", "i.index_id", Text),
                    f("General", "Type", "i.type_desc", Text),
                    f("General", "Unique", "i.is_unique", Bool),
                    f("General", "Primary key", "i.is_primary_key", Bool),
                    f("General", "Unique constraint", "i.is_unique_constraint", Bool),
                    f("General", "Disabled", "i.is_disabled", Bool),
                    f("Columns", "Key columns", index_columns(d, false), Text),
                    f("Columns", "Included columns", index_columns(d, true), Text),
                    f("Columns", "Filter", "i.filter_definition", Text),
                    f("Options", "Fill factor", "i.fill_factor", Int),
                    f("Options", "Pad index", "i.is_padded", Bool),
                    f("Options", "Ignore duplicate keys", "i.ignore_dup_key", Bool),
                    f("Options", "Allow row locks", "i.allow_row_locks", Bool),
                    f("Options", "Allow page locks", "i.allow_page_locks", Bool),
                    f("Storage", "Filegroup / partition scheme", "ds.name", Text),
                    f("Storage", "Rows", rows(d, "i.object_id", this), Int),
                    f("Storage", "Space used (MB)", used_pages(d, "i.object_id", this), Pages),
                ],
                &format!(
                    "FROM {d}.sys.indexes i LEFT JOIN {d}.sys.data_spaces ds ON ds.data_space_id = i.data_space_id \
                     WHERE i.object_id = {object_id} AND i.name = {}",
                    quote_literal(name)
                ),
            )
        }
        NodeKind::Login { name } => PropQuery::new(
            vec![
                f("General", "Name", "p.name", Text),
                f("General", "Type", "p.type_desc", Text),
                f("General", "Created", "p.create_date", Date),
                f("General", "Last modified", "p.modify_date", Date),
                f("General", "Disabled", "p.is_disabled", Bool),
                f("General", "Default database", "p.default_database_name", Text),
                f("General", "Default language", "p.default_language_name", Text),
                f("General", "SID", "CONVERT(nvarchar(200), p.sid, 1)", Text),
                f(
                    "General",
                    "Server roles",
                    "STUFF((SELECT N', ' + r.name FROM sys.server_role_members rm \
                     JOIN sys.server_principals r ON r.principal_id = rm.role_principal_id \
                     WHERE rm.member_principal_id = p.principal_id ORDER BY r.name \
                     FOR XML PATH(''), TYPE).value('.', 'nvarchar(max)'), 1, 2, N'')",
                    Text,
                ),
                f("Password policy", "Enforce password policy", "l.is_policy_checked", Bool),
                f("Password policy", "Enforce password expiration", "l.is_expiration_checked", Bool),
                f("Password policy", "Locked out", "LOGINPROPERTY(p.name, 'IsLocked')", Bool),
                f("Password policy", "Password last set", "LOGINPROPERTY(p.name, 'PasswordLastSetTime')", Date),
            ],
            &format!(
                "FROM sys.server_principals p LEFT JOIN sys.sql_logins l ON l.principal_id = p.principal_id WHERE p.name = {}",
                quote_literal(name)
            ),
        ),
        NodeKind::AgentFolder => PropQuery::new(
            vec![
                f("General", "Agent XPs enabled", "(SELECT value_in_use FROM sys.configurations WHERE name = N'Agent XPs')", Bool),
                f("General", "Jobs", "(SELECT COUNT(*) FROM msdb.dbo.sysjobs)", Int),
                f("General", "Enabled jobs", "(SELECT COUNT(*) FROM msdb.dbo.sysjobs WHERE enabled = 1)", Int),
            ],
            "",
        ),
        NodeKind::Job { job_id, .. } => {
            let id = job_id_sql(job_id);
            let next = "(SELECT MIN(CASE WHEN js.next_run_date > 0 THEN DATEADD(second, js.next_run_time / 10000 * 3600 \
                        + js.next_run_time / 100 % 100 * 60 + js.next_run_time % 100, \
                        CONVERT(datetime, CAST(js.next_run_date AS char(8)), 112)) END) \
                        FROM msdb.dbo.sysjobschedules js JOIN msdb.dbo.sysschedules sc ON sc.schedule_id = js.schedule_id \
                        WHERE js.job_id = j.job_id AND sc.enabled = 1)";
            PropQuery::new(
                vec![
                    f("General", "Name", "j.name", Text),
                    f("General", "Enabled", "j.enabled", Bool),
                    f("General", "Description", "j.description", Text),
                    f("General", "Category", "c.name", Text),
                    f("General", "Owner", "SUSER_SNAME(j.owner_sid)", Text),
                    f("General", "Date created", "j.date_created", Date),
                    f("General", "Date modified", "j.date_modified", Date),
                    f("General", "Job ID", "j.job_id", Text),
                    f("Steps", "Steps", "(SELECT COUNT(*) FROM msdb.dbo.sysjobsteps s WHERE s.job_id = j.job_id)", Int),
                    f("Steps", "Start step", "j.start_step_id", Text),
                    f(
                        "Schedules",
                        "Schedules",
                        "(SELECT COUNT(*) FROM msdb.dbo.sysjobschedules js WHERE js.job_id = j.job_id)",
                        Int,
                    ),
                    f("Schedules", "Next run", next, Date),
                    f("Last run", "Outcome", format!("CASE WHEN sv.last_run_date > 0 THEN {} END", run_outcome("sv.last_run_outcome")), Text),
                    f("Last run", "Date", agent_datetime("sv.last_run_date", "sv.last_run_time"), Date),
                    f("Last run", "Duration", "CASE WHEN sv.last_run_date > 0 THEN sv.last_run_duration END", Duration),
                    f("Last run", "Message", "sv.last_outcome_message", Text),
                    f("Notifications", "Email operator", "oe.name", Text),
                    f(
                        "Notifications",
                        "Write to the Windows event log",
                        "CASE j.notify_level_eventlog WHEN 0 THEN N'Never' WHEN 1 THEN N'When the job succeeds' \
                         WHEN 2 THEN N'When the job fails' WHEN 3 THEN N'When the job completes' END",
                        Text,
                    ),
                    f(
                        "Notifications",
                        "Automatically delete job",
                        "CASE j.delete_level WHEN 0 THEN N'Never' WHEN 1 THEN N'When the job succeeds' \
                         WHEN 2 THEN N'When the job fails' WHEN 3 THEN N'When the job completes' END",
                        Text,
                    ),
                ],
                &format!(
                    "FROM msdb.dbo.sysjobs j \
                     LEFT JOIN msdb.dbo.syscategories c ON c.category_id = j.category_id \
                     LEFT JOIN msdb.dbo.sysjobservers sv ON sv.job_id = j.job_id AND sv.server_id = 0 \
                     LEFT JOIN msdb.dbo.sysoperators oe ON oe.id = j.notify_email_operator_id AND j.notify_level_email > 0 \
                     WHERE j.job_id = {id}"
                ),
            )
        }
        NodeKind::JobStep { job_id, step_id, .. } => PropQuery::new(
            vec![
                f("General", "Step ID", "s.step_id", Text),
                f("General", "Name", "s.step_name", Text),
                f(
                    "General",
                    "Type",
                    "CASE s.subsystem WHEN N'TSQL' THEN N'T-SQL' WHEN N'CmdExec' THEN N'Operating system (CmdExec)' \
                     WHEN N'SSIS' THEN N'SSIS package' ELSE s.subsystem END",
                    Text,
                ),
                f("General", "Database", "s.database_name", Text),
                f("General", "Run as user", "s.database_user_name", Text),
                f("General", "Run as proxy", "p.name", Text),
                f("General", "Command", "s.command", Text),
                f("Advanced", "On success", step_action("s.on_success_action", "s.on_success_step_id"), Text),
                f("Advanced", "On failure", step_action("s.on_fail_action", "s.on_fail_step_id"), Text),
                f("Advanced", "Retry attempts", "s.retry_attempts", Int),
                f("Advanced", "Retry interval (minutes)", "s.retry_interval", Int),
                f("Advanced", "Output file", "s.output_file_name", Text),
                f("Last run", "Outcome", format!("CASE WHEN s.last_run_date > 0 THEN {} END", run_outcome("s.last_run_outcome")), Text),
                f("Last run", "Date", agent_datetime("s.last_run_date", "s.last_run_time"), Date),
                f("Last run", "Duration", "CASE WHEN s.last_run_date > 0 THEN s.last_run_duration END", Duration),
                f("Last run", "Retries", "CASE WHEN s.last_run_date > 0 THEN s.last_run_retries END", Int),
            ],
            &format!(
                "FROM msdb.dbo.sysjobsteps s LEFT JOIN msdb.dbo.sysproxies p ON p.proxy_id = s.proxy_id \
                 WHERE s.job_id = {} AND s.step_id = {step_id}",
                job_id_sql(job_id)
            ),
        ),
        NodeKind::JobSchedule { schedule_id, .. } => PropQuery::new(
            vec![
                f("General", "Name", "sc.name", Text),
                f("General", "Enabled", "sc.enabled", Bool),
                f("General", "Schedule ID", "sc.schedule_id", Text),
                f("General", "Owner", "SUSER_SNAME(sc.owner_sid)", Text),
                f("General", "Date created", "sc.date_created", Date),
                f("General", "Date modified", "sc.date_modified", Date),
                f("Frequency", "Summary", schedule_columns(), Schedule),
                f(
                    "Frequency",
                    "Used by jobs",
                    "(SELECT COUNT(*) FROM msdb.dbo.sysjobschedules js WHERE js.schedule_id = sc.schedule_id)",
                    Int,
                ),
            ],
            &format!("FROM msdb.dbo.sysschedules sc WHERE sc.schedule_id = {schedule_id}"),
        ),
        _ => return None,
    })
}

/// EXECUTE AS for a module joined as `m`.
fn execute_as(d: &str) -> String {
    format!(
        "CASE WHEN m.object_id IS NULL THEN NULL WHEN m.execute_as_principal_id IS NULL THEN N'CALLER' \
         WHEN m.execute_as_principal_id = -2 THEN N'OWNER' \
         ELSE (SELECT dp.name FROM {d}.sys.database_principals dp WHERE dp.principal_id = m.execute_as_principal_id) END"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_kinds() -> Vec<NodeKind> {
        let (db, schema, name) = ("sh]op".to_string(), "dbo".to_string(), "O'Brien".to_string());
        let object_id = object_id(&db, &schema, &name);
        vec![
            NodeKind::Server,
            NodeKind::Database { db: db.clone() },
            NodeKind::Table { db: db.clone(), schema: schema.clone(), name: name.clone() },
            NodeKind::View { db: db.clone(), schema: schema.clone(), name: name.clone() },
            NodeKind::Procedure { db: db.clone(), schema: schema.clone(), name: name.clone() },
            NodeKind::Function { db: db.clone(), schema: schema.clone(), name: name.clone(), table_valued: false },
            NodeKind::Column { db: db.clone(), object_id: object_id.clone(), name: name.clone() },
            NodeKind::Index { db: db.clone(), object_id, name: name.clone() },
            NodeKind::Login { name: name.clone() },
            NodeKind::Job { job_id: name.clone(), name: name.clone() },
            NodeKind::JobStep { job_id: name.clone(), step_id: 1, name: name.clone() },
            NodeKind::JobSchedule { job_id: name.clone(), schedule_id: 1, name },
        ]
    }

    #[test]
    fn every_object_kind_has_a_query() {
        for kind in all_kinds() {
            let q = query(&kind).unwrap_or_else(|| panic!("no query for {kind:?}"));
            assert!(q.sql.starts_with("SET QUOTED_IDENTIFIER ON;\nSELECT "));
            // Names are quoted, never pasted in raw.
            assert!(!q.sql.contains("O'Brien"), "{kind:?}");
            assert!(!q.sql.contains("[sh]op]"), "{kind:?}");
        }
        assert!(query(&NodeKind::TablesFolder { db: "x".into() }).is_none());
        assert!(query(&NodeKind::Leaf).is_none());
    }

    #[test]
    fn identifiers_are_escaped() {
        let q = query(&NodeKind::Table { db: "sh]op".into(), schema: "dbo".into(), name: "O'Brien".into() }).unwrap();
        assert!(q.sql.contains("[sh]]op].sys.tables"));
        assert!(q.sql.contains("OBJECT_ID(N'[sh]]op].[dbo].[O''Brien]')"));
        let q = query(&NodeKind::Login { name: "O'Brien".into() }).unwrap();
        assert!(q.sql.contains("WHERE p.name = N'O''Brien'"));
    }

    #[test]
    fn parse_formats_values() {
        let q = query(&NodeKind::Column { db: "d".into(), object_id: "1".into(), name: "c".into() }).unwrap();
        let mut row: Vec<Cell> = vec![None; q.fields.len()];
        row[0] = Some("Note".into());
        row[1] = Some("12345".into());
        row[2] = Some("nvarchar|200|0|0".into());
        row[3] = Some("1".into());
        let props = q.parse(&[row]).unwrap();
        assert_eq!(props.len(), q.fields.len());
        assert_eq!(props[0], Property { category: "General", label: "Name", value: "Note".into() });
        assert_eq!(props[1].value, "12,345");
        assert_eq!(props[2].value, "nvarchar(100)");
        assert_eq!(props[3].value, "True");
        assert_eq!(props[4].value, "");
        assert!(q.parse(&[]).is_err());
    }

    #[test]
    fn schedules() {
        let d = |v: &str| format_value(Some(v), Fmt::Schedule);
        assert_eq!(
            d("4|1|1|0|0|0|20260101|99991231|20000|235959"),
            "Every day at 02:00:00, starting 2026-01-01"
        );
        assert_eq!(
            d("8|34|4|15|0|2|20260101|20261231|0|235959"),
            "Every 2 weeks on Monday, Friday every 15 minutes between 00:00:00 and 23:59:59, starting 2026-01-01, ending 2026-12-31"
        );
        assert_eq!(d("16|15|1|0|0|1|20260101|99991231|30000|235959"), "Day 15 of every month at 03:00:00, starting 2026-01-01");
        assert_eq!(
            d("32|9|8|2|16|3|20260101|99991231|0|235959"),
            "The last weekday of every 3 months every 2 hours between 00:00:00 and 23:59:59, starting 2026-01-01"
        );
        assert_eq!(d("1|0|0|0|0|0|20261201|99991231|143000|235959"), "Once on 2026-12-01 at 14:30:00");
        assert_eq!(d("64|0|0|0|0|0|20260101|99991231|0|235959"), "Start automatically when SQL Server Agent starts");
        assert_eq!(d("garbage"), "garbage");
    }

    #[test]
    fn formats() {
        assert_eq!(format_value(Some("13005"), Fmt::Duration), "1:30:05");
        assert_eq!(format_value(Some("1230000"), Fmt::Duration), "123:00:00");
        assert_eq!(format_value(Some("0"), Fmt::Bool), "False");
        assert_eq!(format_value(Some("1280"), Fmt::Pages), "10.00");
        assert_eq!(format_value(Some("-1234567"), Fmt::Int), "-1,234,567");
        assert_eq!(format_value(Some("999"), Fmt::Int), "999");
        assert_eq!(format_value(Some("table"), Fmt::Type), "table");
        assert_eq!(format_value(None, Fmt::Int), "");
    }
}
