//! The worker task behind a PostgreSQL [`Session`](crate::db::Session).
//!
//! A PostgreSQL connection belongs to one database for life, so:
//! - switching a query window's database opens a new connection;
//! - catalog reads for other databases (Object Explorer) use side connections, closed again
//!   when idle because an open connection blocks `DROP DATABASE`.
//!
//! Catalog reads also move to a side connection once the main one has run a script: an error in
//! one would abort the user's open transaction, and an aborted transaction would refuse them.

use std::collections::HashMap;
use std::future::poll_fn;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow};
use futures_util::TryStreamExt;
use tokio::sync::mpsc;
use tokio_postgres::config::SslMode;
use tokio_postgres::error::{DbError, ErrorPosition};
use tokio_postgres::{AsyncMessage, Client, SimpleQueryMessage, SimpleQueryRow};
use tokio_util::sync::CancellationToken;

use super::lex;
use super::tls::Tls;
use crate::db::{Cell, ColumnMeta, ConnectionInfo, Encrypt, Event, FetchResult, Message, Out, Request, ServerFacts};
use crate::sql::{Batch, Tok};

/// The database used when the connection doesn't name one.
pub const DEFAULT_DATABASE: &str = "postgres";
/// Side connections close after this long without a request.
const SIDE_IDLE: Duration = Duration::from_secs(30);
/// How long the server gets to acknowledge a cancel.
const CANCEL_WAIT: Duration = Duration::from_secs(10);

struct Conn {
    client: Client,
    notices: mpsc::UnboundedReceiver<DbError>,
    tls: Tls,
}

/// `host`, `host,port` or `host:port`; an IPv6 address needs brackets to take a port.
pub fn parse_server(s: &str) -> anyhow::Result<(String, u16)> {
    let s = s.trim();
    let port = |p: &str| p.trim().parse::<u16>().with_context(|| format!("Invalid port '{p}'"));
    let (host, port) = if let Some((h, p)) = s.rsplit_once(',') {
        (h.trim(), port(p)?)
    } else if let Some((h, rest)) = s.strip_prefix('[').and_then(|r| r.split_once(']')) {
        (h, rest.strip_prefix(':').map_or(Ok(5432), port)?)
    } else {
        match s.split_once(':') {
            Some((h, p)) if !p.contains(':') => (h.trim(), port(p)?),
            _ => (s, 5432),
        }
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        anyhow::bail!("Server name is empty");
    }
    Ok((if host == "." { "localhost" } else { host }.to_string(), port))
}

fn database_of(info: &ConnectionInfo) -> &str {
    if info.database.is_empty() { DEFAULT_DATABASE } else { &info.database }
}

async fn connect(info: &ConnectionInfo) -> anyhow::Result<Conn> {
    let timeout = Duration::from_secs(info.connect_timeout_secs.max(1));
    tokio::time::timeout(timeout, connect_inner(info))
        .await
        .map_err(|_| anyhow!("Connection timed out after {}s", timeout.as_secs()))?
}

async fn connect_inner(info: &ConnectionInfo) -> anyhow::Result<Conn> {
    let (host, port) = parse_server(&info.server)?;
    let tls = Tls::new(info.trust_server_certificate)?;
    let mut config = tokio_postgres::Config::new();
    config.host(host.as_str()).port(port).dbname(database_of(info)).application_name("SQLKraft").ssl_mode(match info.encrypt {
        Encrypt::Mandatory => SslMode::Require,
        Encrypt::Optional => SslMode::Prefer,
        Encrypt::Off => SslMode::Disable,
    });
    if !info.user.is_empty() {
        config.user(info.user.as_str());
    }
    if !info.password.is_empty() {
        config.password(info.password.as_bytes());
    }
    let (client, mut connection) = config.connect(tls.clone()).await.map_err(|e| {
        let mut text = error_text(&e, None);
        if text.contains("does not support TLS") {
            text.push_str("\nSet Encrypt to Optional or Off to connect without encryption.");
        }
        anyhow!("Could not connect to {host}:{port}: {text}")
    })?;
    // The connection does its I/O in its own task, which ends when the client is dropped.
    let (tx, notices) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(Ok(m)) = poll_fn(|cx| connection.poll_message(cx)).await {
            if let AsyncMessage::Notice(n) = m {
                let _ = tx.send(n);
            }
        }
    });
    Ok(Conn { client, notices, tls })
}

async fn facts(conn: &Conn) -> anyhow::Result<ServerFacts> {
    let (_, rows) = fetch(
        conn,
        "SELECT pg_catalog.current_database(), pg_catalog.version(), pg_catalog.current_setting('server_version'), \
         session_user, pg_catalog.pg_backend_pid()",
    )
    .await?;
    let r = rows.first().context("Server returned no session information")?;
    let s = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
    Ok(ServerFacts {
        database: s(0),
        version: s(1),
        // Packagers add their own version: `16.4 (Debian 16.4-1.pgdg120+1)`.
        product_version: s(2).split(' ').next().unwrap_or_default().to_string(),
        login: s(3),
        spid: s(4).parse().unwrap_or(0),
        engine_edition: 0,
        contained_auth: false,
    })
}

/// Connects and reports [`Event::Connected`].
async fn open(info: &ConnectionInfo, out: &Out) -> anyhow::Result<Conn> {
    let conn = connect(info).await?;
    out.send(Event::Connected(facts(&conn).await?));
    Ok(conn)
}

struct Worker {
    /// `database` follows the query window's current database.
    info: ConnectionInfo,
    out: Out,
    main: Option<Conn>,
    /// The main connection has run a script, so it may hold a transaction.
    used: bool,
    side: HashMap<String, Conn>,
}

pub(crate) async fn worker(info: ConnectionInfo, mut rx: mpsc::UnboundedReceiver<Request>, out: Out) {
    let mut w = Worker { info, out, main: None, used: false, side: HashMap::new() };
    if !w.ensure_main().await {
        return;
    }
    loop {
        let req = if w.side.is_empty() {
            rx.recv().await
        } else {
            match tokio::time::timeout(SIDE_IDLE, rx.recv()).await {
                Ok(r) => r,
                Err(_) => {
                    w.side.clear();
                    continue;
                }
            }
        };
        match req {
            None | Some(Request::Close) => return,
            Some(Request::Fetch { sql, db, reply, timeout }) => {
                let r = w.fetch(db, &sql, timeout).await;
                let _ = reply.send(r);
            }
            Some(Request::UseDatabase(db)) => {
                if let Err(e) = w.use_database(&db).await {
                    w.out.send(Event::Message(Message::error(format!("{e:#}"))));
                }
            }
            Some(Request::Execute { batches, db, cancel }) => w.execute(db, &batches, &cancel).await,
        }
    }
}

impl Worker {
    /// Reopens the main connection if it broke.
    async fn ensure_main(&mut self) -> bool {
        if self.main.as_ref().is_some_and(|c| c.client.is_closed()) {
            self.main = None;
        }
        if self.main.is_none() {
            match open(&self.info, &self.out).await {
                Ok(c) => {
                    self.main = Some(c);
                    self.used = false;
                }
                Err(e) => self.out.send(Event::ConnectFailed(format!("{e:#}"))),
            }
        }
        self.main.is_some()
    }

    /// Moves the main connection to another database; on failure it stays where it was.
    async fn use_database(&mut self, db: &str) -> anyhow::Result<()> {
        if db == database_of(&self.info) && self.main.is_some() {
            return Ok(());
        }
        let info = self.info.with_database(db);
        self.main = Some(open(&info, &self.out).await?);
        self.used = false;
        self.info = info;
        Ok(())
    }

    async fn fetch(&mut self, db: Option<String>, sql: &str, timeout: Option<Duration>) -> FetchResult {
        let db = db.unwrap_or_else(|| database_of(&self.info).to_string());
        let on_main = !self.used && db == database_of(&self.info);
        if on_main && !self.ensure_main().await {
            return Err(anyhow!("Not connected"));
        }
        if !on_main && self.side.get(&db).is_none_or(|c| c.client.is_closed()) {
            let conn = connect(&self.info.with_database(&db)).await?;
            self.side.insert(db.clone(), conn);
        }
        let conn = if on_main { self.main.as_ref() } else { self.side.get(&db) }.context("Not connected")?;
        let Some(limit) = timeout else { return fetch(conn, sql).await };
        match tokio::time::timeout(limit, fetch(conn, sql)).await {
            Ok(r) => r,
            Err(_) => {
                let _ = tokio::time::timeout(CANCEL_WAIT, conn.client.cancel_token().cancel_query(conn.tls.clone())).await;
                Err(anyhow!("timed out after {} ms", limit.as_millis()))
            }
        }
    }

    async fn execute(&mut self, db: Option<String>, statements: &[Batch], cancel: &CancellationToken) {
        let started = Instant::now();
        let mut end = End::default();
        let ready = match db {
            Some(db) => match self.use_database(&db).await {
                // Never run the script in the wrong database.
                Err(e) => {
                    self.out.send(Event::Message(Message::error(format!("{e:#}"))));
                    end.error = true;
                    false
                }
                Ok(()) => self.ensure_main().await,
            },
            None => self.ensure_main().await,
        };
        self.out.send(Event::ExecStarted);
        if ready && let Some(conn) = self.main.as_mut() {
            self.used = true;
            for (i, s) in statements.iter().enumerate() {
                end = run_one(conn, s, cancel, &self.out).await;
                if end.cancelled {
                    self.out.send(Event::Message(Message::error("Query was cancelled by user.")));
                    break;
                }
                if end.error {
                    let left = statements.len() - i - 1;
                    if left > 0 {
                        let s = if left == 1 { "" } else { "s" };
                        self.out.send(Event::Message(Message::info(format!(
                            "Stopped at the first error: {left} later statement{s} not run."
                        ))));
                    }
                    break;
                }
            }
        } else {
            end.error = true;
        }
        self.out.send(Event::Message(Message::info(format!(
            "\nCompletion time: {}",
            chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f%:z")
        ))));
        self.out.send(Event::ExecFinished { elapsed: started.elapsed(), cancelled: end.cancelled, had_errors: end.error });
        if end.broken {
            self.main = None;
            self.out.send(Event::Disconnected(
                "Connection lost; it will be reopened on the next request. Temporary tables, settings and any open \
                 transaction are gone."
                    .into(),
            ));
        }
    }
}

async fn fetch(conn: &Conn, sql: &str) -> FetchResult {
    let stream = conn.client.simple_query_raw(sql).await.map_err(|e| anyhow!(error_text(&e, None)))?;
    futures_util::pin_mut!(stream);
    let mut sets = 0;
    let mut cols = Vec::new();
    let mut rows = Vec::new();
    while let Some(m) = stream.try_next().await.map_err(|e| anyhow!(error_text(&e, None)))? {
        match m {
            SimpleQueryMessage::RowDescription(c) => {
                sets += 1;
                if sets == 1 {
                    cols = c.iter().map(|c| column(c.name(), false)).collect();
                }
            }
            SimpleQueryMessage::Row(r) if sets == 1 => rows.push(cells(&r)),
            _ => {}
        }
    }
    Ok((cols, rows))
}

fn cells(r: &SimpleQueryRow) -> Vec<Cell> {
    (0..r.len()).map(|i| r.get(i).map(str::to_string)).collect()
}

fn column(name: &str, numeric: bool) -> ColumnMeta {
    ColumnMeta { name: name.to_string(), type_name: String::new(), numeric }
}

#[derive(Default)]
struct End {
    error: bool,
    cancelled: bool,
    broken: bool,
}

/// Buffers a result set's rows on their way to the window. The simple protocol gives text
/// without its type, so whether a column is numeric (right-aligned) is judged from the first
/// rows, and the result set is only announced with them.
struct Grid<'a> {
    out: &'a Out,
    names: Option<Vec<String>>,
    rows: Vec<Vec<Cell>>,
    flushed: Instant,
}

impl Grid<'_> {
    fn start(&mut self, names: Vec<String>) {
        self.flush();
        self.names = Some(names);
    }

    /// Returns whether the buffered rows were sent on.
    fn push(&mut self, row: Vec<Cell>) -> bool {
        self.rows.push(row);
        let full = self.rows.len() >= 2000 || self.flushed.elapsed() > Duration::from_millis(100);
        if full {
            self.flush();
        }
        full
    }

    fn flush(&mut self) {
        if let Some(names) = self.names.take() {
            let cols = names.iter().enumerate().map(|(i, n)| column(n, looks_numeric(&self.rows, i))).collect();
            self.out.send(Event::ResultSet(cols));
        }
        if !self.rows.is_empty() {
            self.out.send(Event::Rows(std::mem::take(&mut self.rows)));
        }
        self.flushed = Instant::now();
    }
}

fn looks_numeric(rows: &[Vec<Cell>], col: usize) -> bool {
    let mut values = rows.iter().filter_map(|r| r.get(col).and_then(|c| c.as_deref())).peekable();
    values.peek().is_some()
        && values.all(|v| {
            let digits = v.strip_prefix('-').unwrap_or(v);
            // `007` is a code, not a number.
            let code = digits.len() > 1 && digits.starts_with('0') && !digits.starts_with("0.");
            digits.starts_with(|c: char| c.is_ascii_digit()) && !code && digits.parse::<f64>().is_ok()
        })
}

fn send_notices(conn: &mut Conn, out: &Out) {
    while let Ok(n) = conn.notices.try_recv() {
        out.send(Event::Message(Message::info(db_error_text(&n, None))));
    }
}

async fn run_one(conn: &mut Conn, statement: &Batch, cancel: &CancellationToken, out: &Out) -> End {
    let mut end = End::default();
    if cancel.is_cancelled() {
        end.cancelled = true;
        return end;
    }
    if copies_through_client(&statement.text) {
        end.error = true;
        out.send(Event::Message(Message::error(
            "COPY FROM STDIN and COPY TO STDOUT stream data through the client, which SQLKraft doesn't support. Use a \
             file on the server, psql's \\copy, or Export Results to CSV.",
        )));
        return end;
    }
    let result = {
        let mut grid = Grid { out, names: None, rows: Vec::new(), flushed: Instant::now() };
        let notices = &mut conn.notices;
        let client = &conn.client;
        let mut run = std::pin::pin!(async {
            let stream = client.simple_query_raw(&statement.text).await?;
            futures_util::pin_mut!(stream);
            while let Some(m) = stream.try_next().await? {
                match m {
                    SimpleQueryMessage::RowDescription(c) => grid.start(c.iter().map(|c| c.name().to_string()).collect()),
                    SimpleQueryMessage::Row(r) => {
                        // Rows that keep coming would never let the select below see a cancel.
                        if grid.push(cells(&r)) {
                            tokio::task::yield_now().await;
                        }
                    }
                    SimpleQueryMessage::CommandComplete(n) => {
                        grid.flush();
                        out.send(Event::Message(Message::info(completed(&statement.text, n))));
                    }
                    _ => {}
                }
            }
            grid.flush();
            Ok::<(), tokio_postgres::Error>(())
        });
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled(), if !end.cancelled => {
                    end.cancelled = true;
                    // The query then fails with "canceling statement due to user request".
                    let token = client.cancel_token();
                    let sent = tokio::time::timeout(CANCEL_WAIT, token.cancel_query(conn.tls.clone())).await;
                    if !matches!(sent, Ok(Ok(()))) {
                        end.broken = true;
                        break Ok(());
                    }
                    match tokio::time::timeout(CANCEL_WAIT, run.as_mut()).await {
                        Ok(r) => break r,
                        Err(_) => {
                            end.broken = true;
                            break Ok(());
                        }
                    }
                }
                // RAISE NOTICE shows while a long statement is still running.
                Some(n) = notices.recv() => out.send(Event::Message(Message::info(db_error_text(&n, None)))),
                r = run.as_mut() => break r,
            }
        }
    };
    send_notices(conn, out);
    if let Err(e) = result {
        // Anything but an error the server reported leaves the connection in an unknown state.
        end.broken |= e.as_db_error().is_none_or(|d| matches!(d.severity(), "FATAL" | "PANIC")) || conn.client.is_closed();
        if !end.cancelled {
            end.error = true;
            out.send(Event::Message(Message::error(error_text(&e, Some(statement)))));
        }
    }
    end
}

/// `COPY ... FROM STDIN` / `TO STDOUT`.
fn copies_through_client(text: &str) -> bool {
    lex::leading_words(text, 1).first().is_some_and(|w| w == "COPY")
        && lex::tokenize(text).into_iter().any(|(t, r)| {
            t == Tok::Identifier && ["STDIN", "STDOUT"].iter().any(|w| text[r.clone()].eq_ignore_ascii_case(w))
        })
}

/// `(3 rows affected)`, or for statements that don't count rows what was done, as psql says it.
fn completed(statement: &str, rows: u64) -> String {
    let words = lex::leading_words(statement, 2);
    let first = words.first().map(String::as_str).unwrap_or("SELECT");
    match first {
        "SELECT" | "WITH" | "VALUES" | "TABLE" | "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "FETCH" | "MOVE" | "COPY"
        | "EXECUTE" | "SHOW" | "EXPLAIN" => {
            format!("({rows} row{} affected)", if rows == 1 { "" } else { "s" })
        }
        "CREATE" | "ALTER" | "DROP" | "REFRESH" | "TRUNCATE" | "REINDEX" => format!("{} completed.", words.join(" ")),
        w => format!("{w} completed."),
    }
}

/// The server's error (with its line in the editor when `statement` is given), or the driver's
/// with its causes.
fn error_text(e: &tokio_postgres::Error, statement: Option<&Batch>) -> String {
    if let Some(d) = e.as_db_error() {
        return db_error_text(d, statement);
    }
    let mut text = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(s) = source {
        text.push_str(&format!(": {s}"));
        source = s.source();
    }
    text
}

fn db_error_text(d: &DbError, statement: Option<&Batch>) -> String {
    let mut head = d.severity().to_string();
    if !matches!(d.severity(), "NOTICE" | "INFO" | "LOG" | "DEBUG") {
        head.push_str(&format!(" {}", d.code().code()));
    }
    if let (Some(b), Some(ErrorPosition::Original(at))) = (statement, d.position()) {
        // `at` counts characters from 1.
        let before = b.text.chars().take((*at as usize).saturating_sub(1)).filter(|c| *c == '\n').count();
        head.push_str(&format!(", Line {}", b.start_line + before + 1));
    }
    let mut text = format!("{head}: {}", d.message());
    for (label, part) in [("DETAIL", d.detail()), ("HINT", d.hint()), ("CONTEXT", d.where_())] {
        if let Some(p) = part.filter(|_| label != "CONTEXT" || head.starts_with("ERROR")) {
            text.push_str(&format!("\n{label}: {p}"));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_names() {
        let p = |s: &str| parse_server(s).unwrap();
        assert_eq!(p("db1"), ("db1".into(), 5432));
        assert_eq!(p("db1:5433"), ("db1".into(), 5433));
        assert_eq!(p("db1, 5433"), ("db1".into(), 5433));
        assert_eq!(p("."), ("localhost".into(), 5432));
        assert_eq!(p("::1"), ("::1".into(), 5432));
        assert_eq!(p("[::1]:5433"), ("::1".into(), 5433));
        assert!(parse_server("db1:x").is_err());
        assert!(parse_server(" ").is_err());
    }

    #[test]
    fn numeric_columns() {
        let rows = |v: &[Option<&str>]| -> Vec<Vec<Cell>> { v.iter().map(|x| vec![x.map(String::from)]).collect() };
        assert!(looks_numeric(&rows(&[Some("1"), None, Some("-2.50")]), 0));
        assert!(looks_numeric(&rows(&[Some("0"), Some("0.5")]), 0));
        assert!(!looks_numeric(&rows(&[Some("007")]), 0));
        assert!(!looks_numeric(&rows(&[Some("1"), Some("x")]), 0));
        assert!(!looks_numeric(&rows(&[None]), 0));
        assert!(!looks_numeric(&rows(&[Some("2024-01-01")]), 0));
    }

    #[test]
    fn completion_messages() {
        assert_eq!(completed("-- x\nselect 1", 1), "(1 row affected)");
        assert_eq!(completed("create table t (a int)", 0), "CREATE TABLE completed.");
        assert_eq!(completed("begin", 0), "BEGIN completed.");
    }

    #[test]
    fn client_side_copy() {
        assert!(copies_through_client("COPY t FROM STDIN"));
        assert!(copies_through_client("copy (select 1) to stdout"));
        assert!(!copies_through_client("COPY t FROM '/tmp/stdin'"));
        assert!(!copies_through_client("SELECT stdin FROM t"));
    }
}
