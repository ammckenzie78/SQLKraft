//! Finds statements that change every row of a table: `DELETE` and `UPDATE` without a `WHERE`,
//! and `TRUNCATE TABLE`. The query window asks before running them, and Claude's MCP
//! connections refuse them.
//!
//! Works on the tokenizer's output, so keywords inside strings, comments and `[bracketed]`
//! names don't count. A `WHERE` only counts at the statement's own parenthesis depth (one in a
//! subquery filters the subquery, not the target). `TOP (n)` counts as a filter. Temp tables
//! and table variables (`#t`, `@t`) are skipped: emptying those is routine.
//!
//! PostgreSQL needs its own rules ([`in_statement`]): `;` is required between statements, and
//! `DELETE`, `UPDATE` and `TRUNCATE` are ordinary words that may name a column.

use crate::engine::Engine;
use crate::sql::Tok;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnfilteredWrite {
    /// `DELETE`, `UPDATE` or `TRUNCATE`.
    pub verb: &'static str,
    /// The target as written, e.g. `dbo.Orders`.
    pub target: String,
    /// 0-based line of the statement in the checked text, plus the caller's offset.
    pub line: usize,
}

impl std::fmt::Display for UnfilteredWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match self.verb {
            "TRUNCATE" => "TRUNCATE TABLE",
            v => v,
        };
        let why = if self.verb == "TRUNCATE" { "removes every row" } else { "has no WHERE clause" };
        write!(f, "Line {}: {what} {} {why}", self.line + 1, self.target)
    }
}

/// Words that start a new statement when seen at depth 0, ending the one before. T-SQL does
/// not require `;`, so `DELETE FROM a SELECT * FROM b WHERE x = 1` is two statements.
const STATEMENT_START: &[&str] = &[
    "ALTER", "BEGIN", "BREAK", "CLOSE", "COMMIT", "CONTINUE", "CREATE", "DEALLOCATE", "DECLARE",
    "DELETE", "DROP", "ELSE", "END", "EXEC", "EXECUTE", "FETCH", "GOTO", "GRANT", "IF", "INSERT",
    "MERGE", "OPEN", "PRINT", "RAISERROR", "RETURN", "REVOKE", "ROLLBACK", "SELECT", "THROW",
    "TRUNCATE", "UPDATE", "USE", "WAITFOR", "WHILE",
];

/// Words after which `DELETE` / `UPDATE` is not a statement: `ON DELETE CASCADE`,
/// `FOR UPDATE`, `AFTER INSERT, UPDATE`, `GRANT DELETE`, `WHEN MATCHED THEN DELETE` (MERGE has
/// its own `ON`), `INSTEAD OF DELETE`.
const NOT_A_STATEMENT_AFTER: &[&str] = &["ON", "FOR", "AFTER", "OF", "THEN", "GRANT", "DENY", "REVOKE", ","];

/// Every unfiltered write in `script`, which may hold several `GO` batches. `line_offset` is
/// added to the reported lines (the editor passes the selection's first line).
pub fn unfiltered_writes(engine: Engine, script: &str, line_offset: usize) -> Vec<UnfilteredWrite> {
    let check = match engine {
        Engine::SqlServer => in_batch,
        Engine::Postgres => in_statement,
    };
    engine.split_batches(script, line_offset).iter().flat_map(|b| check(&words(engine, &b.text, b.start_line))).collect()
}

/// A significant token: upper-cased text (brackets kept), kind, and line.
struct Word {
    up: String,
    raw: String,
    kind: Tok,
    line: usize,
}

fn words(engine: Engine, text: &str, line_offset: usize) -> Vec<Word> {
    let mut out = Vec::new();
    let mut line = line_offset;
    let mut pos = 0;
    for (kind, range) in engine.tokenize(text) {
        line += text[pos..range.start].matches('\n').count();
        pos = range.start;
        if !matches!(kind, Tok::Whitespace | Tok::Comment) {
            let raw = &text[range];
            out.push(Word { up: raw.to_ascii_uppercase(), raw: raw.to_string(), kind, line });
        }
    }
    out
}

fn is_word(w: &Word, s: &str) -> bool {
    matches!(w.kind, Tok::Keyword | Tok::Identifier | Tok::Function) && w.up == s
}

fn in_batch(w: &[Word]) -> Vec<UnfilteredWrite> {
    let mut found = Vec::new();
    for i in 0..w.len() {
        let Some(verb) = ["DELETE", "UPDATE", "TRUNCATE"].into_iter().find(|v| is_word(&w[i], v)) else {
            continue;
        };
        if i > 0 && NOT_A_STATEMENT_AFTER.contains(&w[i - 1].up.as_str()) {
            continue;
        }
        let next = w.get(i + 1);
        // `UPDATE(col)` in a trigger, `UPDATE STATISTICS`.
        if next.is_some_and(|n| n.up == "(" || is_word(n, "STATISTICS")) {
            continue;
        }
        if let Some(hit) = check_statement(w, i, verb) {
            found.push(hit);
        }
    }
    found
}

/// The words a PostgreSQL `DELETE`, `UPDATE` or `TRUNCATE` can come after, besides starting the
/// statement: in or after a `WITH` query's parentheses, in a `BEGIN ATOMIC` body, a rule or
/// `PREPARE`, and after `EXPLAIN ANALYZE` (which runs it).
const PG_STATEMENT_AFTER: &[&str] = &[";", "(", ")", "ALSO", "ANALYZE", "AS", "ATOMIC", "INSTEAD", "VERBOSE"];

/// Unfiltered writes in one PostgreSQL statement.
fn in_statement(w: &[Word]) -> Vec<UnfilteredWrite> {
    let mut found = Vec::new();
    let explain = w.first().is_some_and(|t| is_word(t, "EXPLAIN"));
    for i in 0..w.len() {
        let Some(verb) = ["DELETE", "UPDATE", "TRUNCATE"].into_iter().find(|v| is_word(&w[i], v)) else {
            continue;
        };
        if i > 0 && !PG_STATEMENT_AFTER.contains(&w[i - 1].up.as_str()) {
            continue;
        }
        // Plain EXPLAIN only plans it.
        if explain && !w[..i].iter().any(|t| is_word(t, "ANALYZE")) {
            continue;
        }
        // The rest of this statement: to its `;` or the `)` closing the parentheses it is in.
        let mut depth = 0i32;
        let end = w[i..].iter().position(|t| {
            depth += i32::from(t.up == "(") - i32::from(t.up == ")");
            depth < 0 || (depth == 0 && t.up == ";")
        });
        let rest = &w[i + 1..end.map_or(w.len(), |e| i + e)];
        let mut j = 0;
        let mut skip = |s: &str| {
            let hit = rest.get(j).is_some_and(|t| is_word(t, s));
            j += usize::from(hit);
            hit
        };
        match verb {
            "TRUNCATE" => {
                skip("TABLE");
            }
            // `DELETE` always has its FROM; without one this is a name.
            "DELETE" if !skip("FROM") => continue,
            _ => {}
        }
        skip("ONLY");
        let Some(target) = target_name(rest, j) else { continue };
        let mut depth = 0i32;
        let mut has = |s: &str| {
            depth = 0;
            rest.iter().any(|t| {
                depth += i32::from(t.up == "(") - i32::from(t.up == ")");
                depth == 0 && is_word(t, s)
            })
        };
        if (verb == "UPDATE" && !has("SET")) || (verb != "TRUNCATE" && has("WHERE")) {
            continue;
        }
        found.push(UnfilteredWrite { verb, target, line: w[i].line });
    }
    found
}

/// Looks at the statement starting with `w[start]` (the verb).
fn check_statement(w: &[Word], start: usize, verb: &'static str) -> Option<UnfilteredWrite> {
    let mut j = start + 1;
    if verb == "TRUNCATE" {
        if !w.get(j).is_some_and(|t| is_word(t, "TABLE")) {
            return None;
        }
        j += 1;
    } else {
        if w.get(j).is_some_and(|t| is_word(t, "TOP")) {
            return None;
        }
        if verb == "DELETE" && w.get(j).is_some_and(|t| is_word(t, "FROM")) {
            j += 1;
        }
    }
    let target = target_name(w, j)?;
    if target.starts_with('@') || target.starts_with('#') {
        return None;
    }
    if verb != "TRUNCATE" && has_where(w, start + 1, verb) {
        return None;
    }
    Some(UnfilteredWrite { verb, target, line: w[start].line })
}

/// A possibly multi-part name starting at `w[j]`, as written.
fn target_name(w: &[Word], mut j: usize) -> Option<String> {
    let first = w.get(j)?;
    if !matches!(first.kind, Tok::Identifier | Tok::Keyword | Tok::Function | Tok::Variable) {
        return None;
    }
    let mut name = first.raw.clone();
    j += 1;
    while w.get(j).is_some_and(|t| t.up == ".") {
        name.push('.');
        j += 1;
        // `db..table` skips the schema.
        if let Some(t) = w.get(j).filter(|t| t.up != ".") {
            name.push_str(&t.raw);
            j += 1;
        }
    }
    Some(name)
}

/// Whether a `WHERE` at depth 0 comes before the statement ends.
fn has_where(w: &[Word], from: usize, verb: &str) -> bool {
    let mut depth = 0i32;
    // `CASE ... ELSE ... END` must not end the statement.
    let mut cases = 0u32;
    let mut seen_set = false;
    for (k, t) in w.iter().enumerate().skip(from) {
        match t.up.as_str() {
            "(" => depth += 1,
            ")" => {
                depth -= 1;
                if depth < 0 {
                    // The statement was inside parentheses that just closed.
                    return false;
                }
            }
            ";" if depth == 0 => return false,
            _ if depth != 0 => {}
            "CASE" => cases += 1,
            "END" if cases > 0 => cases -= 1,
            _ if cases > 0 => {}
            "WHERE" => return true,
            // `UPDATE t SET ...` has one SET; a second one is `SET NOCOUNT ON` or the like.
            "SET" if verb == "UPDATE" && !seen_set => seen_set = true,
            "SET" => return false,
            // `WITH (ROWLOCK)` is a table hint; `WITH x AS (` starts the next statement.
            "WITH" if !w.get(k + 1).is_some_and(|n| n.up == "(") => return false,
            // `OUTPUT ... INTO @t` / `OUTPUT deleted.*` stay in this statement; the INSERT of
            // `INSERT INTO` never follows a DELETE/UPDATE target without starting anew.
            s if STATEMENT_START.contains(&s) => return false,
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verbs(sql: &str) -> Vec<(&'static str, String)> {
        unfiltered_writes(Engine::SqlServer, sql, 0).into_iter().map(|u| (u.verb, u.target)).collect()
    }

    #[test]
    fn flags_writes_without_where() {
        for (q, verb, target) in [
            ("DELETE FROM dbo.Orders", "DELETE", "dbo.Orders"),
            ("delete Orders;", "DELETE", "Orders"),
            ("UPDATE [sales].[Order Lines] SET Qty = 0", "UPDATE", "[sales].[Order Lines]"),
            ("update o set x = 1 from dbo.Orders o join dbo.C c on c.id = o.cid", "UPDATE", "o"),
            ("UPDATE t SET a = (SELECT MAX(b) FROM u WHERE u.id = 1)", "UPDATE", "t"),
            ("DELETE FROM t WHERE_x", "DELETE", "t"),
            ("TRUNCATE TABLE dbo.Log", "TRUNCATE", "dbo.Log"),
            ("WITH c AS (SELECT * FROM t WHERE x = 1) DELETE FROM c", "DELETE", "c"),
            ("UPDATE t WITH (ROWLOCK) SET a = 1", "UPDATE", "t"),
            ("DELETE FROM t OUTPUT deleted.* ", "DELETE", "t"),
            ("DELETE FROM mydb..t", "DELETE", "mydb..t"),
            ("BEGIN TRAN\nDELETE FROM t\nCOMMIT", "DELETE", "t"),
            ("IF 1 = 1 DELETE FROM t ELSE SELECT 1 WHERE 1 = 0", "DELETE", "t"),
            ("UPDATE t SET a = CASE WHEN b = 1 THEN 2 ELSE 3 END", "UPDATE", "t"),
        ] {
            assert_eq!(verbs(q), vec![(verb, target.to_string())], "{q}");
        }
    }

    #[test]
    fn allows_filtered_and_unrelated_statements() {
        for q in [
            "DELETE FROM dbo.Orders WHERE Id = 5",
            "UPDATE t SET a = 1 WHERE b IN (SELECT b FROM u)",
            "UPDATE t SET a = 1 FROM t JOIN u ON u.id = t.id WHERE u.x = 2",
            "DELETE FROM t OUTPUT deleted.* INTO @log WHERE id = 1",
            "DELETE TOP (100) FROM t",
            "UPDATE TOP (10) t SET a = 1",
            "DELETE FROM @rows",
            "DELETE #work; TRUNCATE TABLE #stage",
            "UPDATE STATISTICS dbo.Orders",
            "SELECT 'DELETE FROM t' AS s -- UPDATE t SET a = 1",
            "SELECT [Delete], [Update] FROM dbo.Audit",
            "/* TRUNCATE TABLE t */ SELECT 1",
            "ALTER TABLE t ADD CONSTRAINT fk FOREIGN KEY (a) REFERENCES u (a) ON DELETE CASCADE ON UPDATE NO ACTION",
            "CREATE TRIGGER tr ON t AFTER INSERT, UPDATE, DELETE AS IF UPDATE(a) PRINT 1",
            "DECLARE c CURSOR FOR SELECT a FROM t FOR UPDATE OF a",
            "GRANT DELETE, UPDATE ON t TO bob",
            "MERGE t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = s.a WHEN NOT MATCHED BY SOURCE THEN DELETE;",
            "DELETE FROM t WHERE CURRENT OF c",
            "UPDATE t\nSET a = 1\n-- note\nWHERE id = 2",
        ] {
            assert_eq!(verbs(q), vec![], "{q}");
        }
    }

    fn pg(sql: &str) -> Vec<(&'static str, String)> {
        unfiltered_writes(Engine::Postgres, sql, 0).into_iter().map(|u| (u.verb, u.target)).collect()
    }

    #[test]
    fn postgres_flags_writes_without_where() {
        for (q, verb, target) in [
            ("DELETE FROM public.orders", "DELETE", "public.orders"),
            ("delete from only \"Order Lines\";", "DELETE", "\"Order Lines\""),
            ("DELETE FROM a USING b", "DELETE", "a"),
            ("UPDATE t SET a = (SELECT max(b) FROM u WHERE u.id = 1)", "UPDATE", "t"),
            ("UPDATE t SET a = CASE WHEN b THEN 1 END RETURNING *", "UPDATE", "t"),
            ("TRUNCATE log", "TRUNCATE", "log"),
            ("TRUNCATE TABLE ONLY log CASCADE", "TRUNCATE", "log"),
            ("WITH gone AS (DELETE FROM t RETURNING *) SELECT * FROM gone WHERE x = 1", "DELETE", "t"),
            ("WITH c AS (SELECT 1 WHERE true) UPDATE t SET a = 1", "UPDATE", "t"),
            ("EXPLAIN (ANALYZE, BUFFERS) DELETE FROM t", "DELETE", "t"),
            ("BEGIN; DELETE FROM t; SELECT 1 WHERE true", "DELETE", "t"),
        ] {
            assert_eq!(pg(q), vec![(verb, target.to_string())], "{q}");
        }
    }

    #[test]
    fn postgres_allows_filtered_and_unrelated_statements() {
        for q in [
            "DELETE FROM t WHERE id = 5",
            "UPDATE t SET open = true, set = 1 WHERE id = 5",
            "INSERT INTO t VALUES (1) ON CONFLICT (id) DO UPDATE SET a = 1",
            "SELECT * FROM t FOR UPDATE",
            "SELECT * FROM t FOR NO KEY UPDATE OF t",
            "SELECT delete, update FROM audit",
            "SELECT $$DELETE FROM t$$, E'it\\'s; DELETE FROM t'",
            "CREATE TRIGGER x BEFORE UPDATE OR DELETE OR TRUNCATE ON t EXECUTE FUNCTION f()",
            "GRANT SELECT, UPDATE, DELETE, TRUNCATE ON t TO bob",
            "ALTER TABLE t ADD FOREIGN KEY (a) REFERENCES u ON DELETE CASCADE ON UPDATE SET NULL",
            "EXPLAIN DELETE FROM t",
            "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = 1 WHEN NOT MATCHED THEN DO NOTHING",
        ] {
            assert_eq!(pg(q), vec![], "{q}");
        }
    }

    #[test]
    fn statement_ends_before_a_later_where() {
        assert_eq!(verbs("DELETE FROM a\nSELECT * FROM b WHERE x = 1").len(), 1);
        assert_eq!(verbs("DELETE FROM a; SELECT * FROM b WHERE x = 1").len(), 1);
        assert_eq!(verbs("UPDATE a SET x = 1\nSET NOCOUNT ON\nSELECT 1 WHERE 1 = 1").len(), 1);
        assert_eq!(verbs("DELETE FROM a\nGO\nSELECT 1 WHERE 1 = 1").len(), 1);
        assert_eq!(verbs("DELETE FROM a\nWITH c AS (SELECT 1 x) SELECT x FROM c WHERE x = 1").len(), 1);
    }

    #[test]
    fn reports_lines_across_batches_and_offset() {
        let found = unfiltered_writes(Engine::SqlServer, "SELECT 1\nGO\n\nUPDATE t SET a = 1\nDELETE u", 10);
        assert_eq!(found.iter().map(|u| u.line).collect::<Vec<_>>(), vec![13, 14]);
        assert_eq!(found[0].to_string(), "Line 14: UPDATE t has no WHERE clause");
        assert_eq!(found[1].to_string(), "Line 15: DELETE u has no WHERE clause");
    }
}
