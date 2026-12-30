//! T-SQL text utilities: batch splitting on `GO`, quoting, and a tokenizer for highlighting.

use crate::engine::Engine;

#[derive(Debug, Clone, PartialEq)]
pub struct Batch {
    pub text: String,
    /// 0-based line in the editor where the batch starts; added to server error line numbers.
    pub start_line: usize,
    /// `GO 5` runs the batch five times.
    pub repeat: u32,
}

/// Wraps an identifier in brackets, escaping `]`.
pub fn quote_ident(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

/// An N'...' literal with quotes escaped.
pub fn quote_literal(s: &str) -> String {
    format!("N'{}'", s.replace('\'', "''"))
}

/// Splits a script into batches separated by lines containing only `GO [count]`, ignoring `GO`
/// inside strings and block comments, like sqlcmd/SSMS.
pub fn split_batches(script: &str, line_offset: usize) -> Vec<Batch> {
    let mut batches = Vec::new();
    let mut current = String::new();
    let mut start_line = line_offset;
    let mut in_block_comment = 0usize; // block comments nest in T-SQL
    let mut in_string = false;
    let mut in_bracket = false;

    for (idx, line) in script.split_inclusive('\n').enumerate() {
        let line_no = line_offset + idx;
        if in_block_comment == 0 && !in_string && !in_bracket {
            if let Some(repeat) = go_line(line) {
                push_batch(&mut batches, &mut current, start_line, repeat);
                start_line = line_no + 1;
                continue;
            }
        }
        // Advance lexical state across this line.
        let b = line.as_bytes();
        let mut i = 0;
        while i < b.len() {
            let c = b[i];
            let next = b.get(i + 1).copied();
            if in_block_comment > 0 {
                if c == b'*' && next == Some(b'/') {
                    in_block_comment -= 1;
                    i += 1;
                } else if c == b'/' && next == Some(b'*') {
                    in_block_comment += 1;
                    i += 1;
                }
            } else if in_string {
                if c == b'\'' {
                    if next == Some(b'\'') {
                        i += 1;
                    } else {
                        in_string = false;
                    }
                }
            } else if in_bracket {
                if c == b']' {
                    if next == Some(b']') {
                        i += 1;
                    } else {
                        in_bracket = false;
                    }
                }
            } else {
                match (c, next) {
                    (b'-', Some(b'-')) => break,
                    (b'/', Some(b'*')) => {
                        in_block_comment += 1;
                        i += 1;
                    }
                    (b'\'', _) => in_string = true,
                    (b'[', _) => in_bracket = true,
                    _ => {}
                }
            }
            i += 1;
        }
        current.push_str(line);
    }
    push_batch(&mut batches, &mut current, start_line, 1);
    batches
}

fn push_batch(batches: &mut Vec<Batch>, current: &mut String, start_line: usize, repeat: u32) {
    let text = std::mem::take(current);
    if !text.trim().is_empty() {
        batches.push(Batch { text, start_line, repeat });
    }
}

/// `GO`, `go 3`, `GO -- comment` → Some(repeat).
fn go_line(line: &str) -> Option<u32> {
    let line = match line.find("--") {
        Some(i) => &line[..i],
        None => line,
    };
    let mut parts = line.split_whitespace();
    let first = parts.next()?;
    if !first.eq_ignore_ascii_case("go") {
        return None;
    }
    let repeat = match parts.next() {
        None => 1,
        Some(n) => n.parse::<u32>().ok().filter(|n| *n > 0)?,
    };
    if parts.next().is_some() {
        return None;
    }
    Some(repeat)
}

// ---------------------------------------------------------------------------------------------
// Tokenizer (for syntax highlighting)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tok {
    Keyword,
    Function,
    Identifier,
    String,
    Number,
    Comment,
    Variable,
    Operator,
    Whitespace,
}

/// Splits `text` into (kind, byte range) tokens. Never fails; unknown bytes become operators.
pub fn tokenize(text: &str) -> Vec<(Tok, std::ops::Range<usize>)> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        let c = b[i];
        let next = b.get(i + 1).copied();
        let kind = if c.is_ascii_whitespace() {
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            Tok::Whitespace
        } else if c == b'-' && next == Some(b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            Tok::Comment
        } else if c == b'/' && next == Some(b'*') {
            let mut depth = 0usize;
            while i < b.len() {
                if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            Tok::Comment
        } else if c == b'\'' || ((c == b'N' || c == b'n') && next == Some(b'\'')) {
            i += if c == b'\'' { 1 } else { 2 };
            while i < b.len() {
                if b[i] == b'\'' {
                    if b.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            Tok::String
        } else if c == b'[' {
            while i < b.len() {
                if b[i] == b']' {
                    if b.get(i + 1) == Some(&b']') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            Tok::Identifier
        } else if c == b'"' {
            i += 1;
            while i < b.len() && b[i] != b'"' {
                i += 1;
            }
            i = (i + 1).min(b.len());
            Tok::Identifier
        } else if c == b'@' {
            i += 1;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'@') {
                i += 1;
            }
            Tok::Variable
        } else if c.is_ascii_digit() || (c == b'.' && next.is_some_and(|n| n.is_ascii_digit())) {
            if c == b'0' && matches!(next, Some(b'x' | b'X')) {
                i += 2;
                while i < b.len() && b[i].is_ascii_hexdigit() {
                    i += 1;
                }
            } else {
                while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
                    i += 1;
                }
                if i < b.len() && matches!(b[i], b'e' | b'E') {
                    i += 1;
                    if i < b.len() && matches!(b[i], b'+' | b'-') {
                        i += 1;
                    }
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            Tok::Number
        } else if c.is_ascii_alphabetic() || c == b'_' || c == b'#' || c >= 0x80 {
            while i < b.len()
                && (b[i].is_ascii_alphanumeric() || matches!(b[i], b'_' | b'#' | b'$') || b[i] >= 0x80)
            {
                i += 1;
            }
            // Never split a UTF-8 sequence.
            while !text.is_char_boundary(i) {
                i += 1;
            }
            let word = &text[start..i];
            if is_keyword(word) {
                Tok::Keyword
            } else if is_function(word) {
                Tok::Function
            } else {
                Tok::Identifier
            }
        } else {
            i += 1;
            while !text.is_char_boundary(i) {
                i += 1;
            }
            Tok::Operator
        };
        out.push((kind, start..i));
    }
    out
}

fn is_keyword(w: &str) -> bool {
    let up = w.to_ascii_uppercase();
    KEYWORDS.binary_search(&up.as_str()).is_ok()
}

fn is_function(w: &str) -> bool {
    let up = w.to_ascii_uppercase();
    FUNCTIONS.binary_search(&up.as_str()).is_ok()
}

/// Sorted for binary search.
pub const KEYWORDS: &[&str] = &[
    "ADD", "ALL", "ALTER", "AND", "ANY", "AS", "ASC", "AUTHORIZATION", "BACKUP", "BEGIN",
    "BETWEEN", "BIGINT", "BINARY", "BIT", "BREAK", "BROWSE", "BULK", "BY", "CASCADE", "CASE",
    "CATCH", "CHAR", "CHECK", "CHECKPOINT", "CLOSE", "CLUSTERED", "COLLATE", "COLUMN", "COMMIT",
    "COMPUTE", "CONSTRAINT", "CONTAINS", "CONTINUE", "CREATE", "CROSS", "CURRENT", "CURSOR",
    "DATABASE", "DATE", "DATETIME", "DATETIME2", "DATETIMEOFFSET", "DBCC", "DEALLOCATE",
    "DECIMAL", "DECLARE", "DEFAULT", "DELETE", "DENY", "DESC", "DISTINCT", "DROP", "ELSE", "END",
    "ESCAPE", "EXCEPT", "EXEC", "EXECUTE", "EXISTS", "EXIT", "FETCH", "FILE", "FLOAT", "FOR",
    "FOREIGN", "FROM", "FULL", "FUNCTION", "GO", "GOTO", "GRANT", "GROUP", "HAVING", "IDENTITY",
    "IF", "IMAGE", "IN", "INDEX", "INNER", "INSERT", "INT", "INTERSECT", "INTO", "IS", "JOIN",
    "KEY", "KILL", "LEFT", "LIKE", "MAX", "MERGE", "MONEY", "NCHAR", "NOCHECK", "NOCOUNT",
    "NOLOCK", "NONCLUSTERED", "NOT", "NTEXT", "NULL", "NUMERIC", "NVARCHAR", "OF", "OFF",
    "OFFSET", "ON", "OPEN", "OPTION", "OR", "ORDER", "OUTER", "OUTPUT", "OVER", "PARTITION",
    "PERCENT", "PIVOT", "PRIMARY", "PRINT", "PROC", "PROCEDURE", "RAISERROR", "READ", "REAL",
    "REFERENCES", "RESTORE", "RETURN", "RETURNS", "REVOKE", "RIGHT", "ROLLBACK", "ROWS",
    "SCHEMA", "SELECT", "SET", "SMALLDATETIME", "SMALLINT", "SMALLMONEY", "SYSNAME", "TABLE",
    "TEXT", "THEN", "THROW", "TIES", "TIME", "TINYINT", "TO", "TOP", "TRAN", "TRANSACTION",
    "TRIGGER", "TRUNCATE", "TRY", "UNION", "UNIQUE", "UNIQUEIDENTIFIER", "UNPIVOT", "UPDATE",
    "USE", "VALUES", "VARBINARY", "VARCHAR", "VIEW", "WAITFOR", "WHEN", "WHERE", "WHILE", "WITH",
    "XML",
];

pub const FUNCTIONS: &[&str] = &[
    "ABS", "AVG", "CAST", "CEILING", "CHARINDEX", "COALESCE", "CONCAT", "CONVERT", "COUNT",
    "COUNT_BIG", "DATEADD", "DATEDIFF", "DATENAME", "DATEPART", "DB_ID", "DB_NAME", "DENSE_RANK",
    "EOMONTH", "FLOOR", "FORMAT", "GETDATE", "GETUTCDATE", "IIF", "ISNULL", "JSON_VALUE", "LAG",
    "LEAD", "LEN", "LOWER", "LTRIM", "MIN", "NEWID", "NTILE", "NULLIF", "OBJECT_ID",
    "OBJECT_NAME", "RANK", "REPLACE", "ROUND", "ROW_NUMBER", "RTRIM", "SCOPE_IDENTITY",
    "STRING_AGG", "STRING_SPLIT", "STUFF", "SUBSTRING", "SUM", "SYSDATETIME", "TRIM",
    "TRY_CAST", "TRY_CONVERT", "UPPER",
];

/// How much of a script [`summarize`] looks at.
pub const SUMMARY_SCAN_BYTES: usize = 4096;

/// A few words saying what a script is about, for a query tab's label: a leading `--` comment
/// if the script starts with one, else its first statement that reads or changes something
/// (`SELECT Orders`, `UPDATE Customers`, `EXEC usp_Load`, `CREATE PROCEDURE usp_X`), else its
/// first line. Only the first [`SUMMARY_SCAN_BYTES`] are read. `None` for a blank script.
pub fn summarize(engine: Engine, text: &str) -> Option<String> {
    const MAX_CHARS: usize = 40;
    let mut end = text.len().min(SUMMARY_SCAN_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let text = &text[..end];
    let toks: Vec<(Tok, &str)> = engine.tokenize(text).into_iter().map(|(t, r)| (t, &text[r])).collect();

    // A script that starts with a comment is usually titled by it.
    if let Some((Tok::Comment, c)) = toks.iter().find(|(t, _)| *t != Tok::Whitespace) {
        let line = c
            .lines()
            .map(|l| l.trim_start_matches(['-', '/', '*', ' ', '\t']).trim_end_matches(['-', '/', '*', ' ', '\t', '\r']))
            .find(|l| l.chars().any(char::is_alphanumeric));
        if let Some(line) = line {
            return Some(clip(line, MAX_CHARS));
        }
    }

    let sig: Vec<(Tok, &str)> = toks.into_iter().filter(|(t, _)| !matches!(t, Tok::Whitespace | Tok::Comment)).collect();
    let is = |i: usize, w: &str| sig.get(i).is_some_and(|(_, s)| s.eq_ignore_ascii_case(w));
    // A (possibly dotted, bracketed) object name starting at `i`, without a `dbo.` (`public.`) prefix.
    let name_at = |mut i: usize| -> Option<String> {
        let mut parts = Vec::new();
        loop {
            let (t, s) = sig.get(i)?;
            if !matches!(t, Tok::Identifier | Tok::Keyword | Tok::Function) && !s.starts_with('#') {
                break;
            }
            parts.push(s.trim_start_matches(['[', '"']).trim_end_matches([']', '"']).to_string());
            if sig.get(i + 1).is_some_and(|(_, s)| *s == ".") {
                i += 2;
            } else {
                break;
            }
        }
        if parts.len() > 1 && parts[parts.len() - 2].eq_ignore_ascii_case(engine.default_schema()) {
            parts.remove(parts.len() - 2);
        }
        (!parts.is_empty()).then(|| parts.join("."))
    };

    for (i, (t, word)) in sig.iter().enumerate() {
        if *t != Tok::Keyword {
            continue;
        }
        let verb = word.to_ascii_uppercase();
        let what = match verb.as_str() {
            "SELECT" => {
                // The first FROM, at any depth: for a summary the main table is a fair guess.
                let from = (i + 1..sig.len()).find(|&j| is(j, "FROM"));
                match from.and_then(|j| name_at(j + 1)) {
                    Some(n) => n,
                    None => sig.get(i + 1).map(|(_, s)| s.to_string()).unwrap_or_default(),
                }
            }
            "INSERT" | "MERGE" | "DELETE" => {
                let j = if is(i + 1, "INTO") || is(i + 1, "FROM") || is(i + 1, "TOP") { i + 2 } else { i + 1 };
                // DELETE TOP (n) FROM t
                let j = if is(i + 1, "TOP") { (j..sig.len()).find(|&k| is(k, "FROM")).map_or(j, |k| k + 1) } else { j };
                name_at(j).unwrap_or_default()
            }
            "UPDATE" => name_at(i + 1).unwrap_or_default(),
            "CALL" => name_at(i + 1).unwrap_or_default(),
            "EXEC" | "EXECUTE" => {
                // EXEC @rc = dbo.usp_X
                let j = if sig.get(i + 1).is_some_and(|(t, _)| *t == Tok::Variable) && is(i + 2, "=") { i + 3 } else { i + 1 };
                match sig.get(j) {
                    Some((Tok::Operator, "(")) => "(dynamic SQL)".into(),
                    Some((Tok::Variable, v)) => v.to_string(),
                    _ => name_at(j).unwrap_or_default(),
                }
            }
            "TRUNCATE" => name_at(if is(i + 1, "TABLE") { i + 2 } else { i + 1 }).unwrap_or_default(),
            "CREATE" | "ALTER" | "DROP" => {
                let mut j = i + 1;
                if is(j, "OR") && (is(j + 1, "ALTER") || is(j + 1, "REPLACE")) {
                    j += 2;
                }
                // The object type: PROCEDURE, TABLE, NONCLUSTERED INDEX, ...
                let mut kind = Vec::new();
                while let Some((Tok::Keyword, s)) = sig.get(j) {
                    if kind.len() == 3 || s.eq_ignore_ascii_case("IF") {
                        break;
                    }
                    kind.push(s.to_ascii_uppercase());
                    j += 1;
                }
                if is(j, "IF") {
                    j += if is(j + 1, "NOT") { 3 } else { 2 };
                }
                let kind = kind.join(" ").replace("PROC ", "PROCEDURE ");
                let kind = if kind == "PROC" { "PROCEDURE".to_string() } else { kind };
                let name = name_at(j).unwrap_or_default();
                format!("{kind} {name}").trim().to_string()
            }
            _ => continue,
        };
        return Some(clip(format!("{verb} {what}").trim(), MAX_CHARS));
    }
    text.lines().map(str::trim).find(|l| !l.is_empty()).map(|l| clip(l, MAX_CHARS))
}

fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    match s.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", s[..at].trim_end()),
        None => s.to_string(),
    }
}

/// Byte ranges of the non-overlapping occurrences of `needle` in `hay`, for Find. `whole_word`
/// only keeps those not touching a letter, digit or `_` on either side.
pub fn find_all(hay: &str, needle: &str, match_case: bool, whole_word: bool) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    if needle.is_empty() {
        return out;
    }
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let bounded = |r: &std::ops::Range<usize>| {
        !whole_word || (!word(hay[..r.start].chars().next_back()) && !word(hay[r.end..].chars().next()))
    };
    if match_case {
        out.extend(hay.match_indices(needle).map(|(i, m)| i..i + m.len()).filter(&bounded));
    } else if needle.is_ascii() {
        // An ASCII needle only matches ASCII bytes, so every match starts on a char boundary.
        let (h, n) = (hay.as_bytes(), needle.as_bytes());
        let mut i = 0;
        while i + n.len() <= h.len() {
            if h[i..i + n.len()].eq_ignore_ascii_case(n) {
                let r = i..i + n.len();
                if bounded(&r) {
                    out.push(r);
                    i += n.len();
                    continue;
                }
            }
            i += 1;
        }
    } else {
        let lower = |c: char| c.to_lowercase().next().unwrap_or(c);
        let n: Vec<char> = needle.chars().map(lower).collect();
        let mut starts = hay.char_indices();
        while let Some((i, _)) = starts.next() {
            let mut end = i;
            let mut chars = hay[i..].chars();
            let matched = n.iter().all(|&want| match chars.next() {
                Some(c) if lower(c) == want => {
                    end += c.len_utf8();
                    true
                }
                _ => false,
            });
            if matched && bounded(&(i..end)) {
                out.push(i..end);
                // Skip past the match.
                while starts.as_str().len() > hay.len() - end {
                    starts.next();
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries() {
        let s = |t: &str| summarize(Engine::SqlServer, t);
        assert_eq!(s(""), None);
        assert_eq!(s("  \n\n"), None);
        assert_eq!(s("SELECT * FROM dbo.Orders o JOIN Customers c ON 1=1").as_deref(), Some("SELECT Orders"));
        assert_eq!(s("select top 10 * from [Sales].[Order Lines]").as_deref(), Some("SELECT Sales.Order Lines"));
        assert_eq!(s("SELECT @@VERSION").as_deref(), Some("SELECT @@VERSION"));
        assert_eq!(s("USE [Shop];\nGO\nSET NOCOUNT ON;\nUPDATE dbo.Customers SET x = 1").as_deref(), Some("UPDATE Customers"));
        assert_eq!(s("DECLARE @n int = 1;\nDELETE FROM #work WHERE id = @n").as_deref(), Some("DELETE #work"));
        assert_eq!(s("DELETE TOP (100) FROM dbo.Log").as_deref(), Some("DELETE Log"));
        assert_eq!(s("INSERT INTO audit.Events (a) VALUES (1)").as_deref(), Some("INSERT audit.Events"));
        assert_eq!(s("EXEC @rc = dbo.usp_Load @x = 1").as_deref(), Some("EXEC usp_Load"));
        assert_eq!(s("exec ('select 1')").as_deref(), Some("EXEC (dynamic SQL)"));
        assert_eq!(s("CREATE OR ALTER PROC dbo.usp_X AS SELECT 1").as_deref(), Some("CREATE PROCEDURE usp_X"));
        assert_eq!(s("CREATE NONCLUSTERED INDEX IX_A ON dbo.T (a)").as_deref(), Some("CREATE NONCLUSTERED INDEX IX_A"));
        assert_eq!(s("DROP TABLE IF EXISTS dbo.Tmp").as_deref(), Some("DROP TABLE Tmp"));
        assert_eq!(s("TRUNCATE TABLE stage.Rows").as_deref(), Some("TRUNCATE stage.Rows"));
        assert_eq!(s("WITH x AS (SELECT 1 a) SELECT a FROM x").as_deref(), Some("SELECT x"));
        // A leading comment titles the script; decorative rulers are skipped.
        assert_eq!(s("-- Month-end reconciliation\nSELECT 1").as_deref(), Some("Month-end reconciliation"));
        assert_eq!(s("/*********\n * Fix dupes in Orders\n *********/\nDELETE x").as_deref(), Some("Fix dupes in Orders"));
        assert_eq!(s("--------\nSELECT 1 FROM t").as_deref(), Some("SELECT t"));
        // Nothing recognisable: the first line.
        assert_eq!(s("\n  PRINT 'hello'\n").as_deref(), Some("PRINT 'hello'"));
        let long = format!("-- {}", "x".repeat(100));
        assert_eq!(s(&long).unwrap().chars().count(), 41);
        // Only the start of a big script is read, and a char boundary is respected.
        let big = format!("{}SELECT 1 FROM t", "é".repeat(SUMMARY_SCAN_BYTES));
        assert!(s(&big).is_some());
    }

    #[test]
    fn find() {
        assert_eq!(find_all("Select a, b FROM t select", "select", false, false), vec![0..6, 19..25]);
        assert_eq!(find_all("Select a, b FROM t select", "select", true, false), vec![19..25]);
        assert_eq!(find_all("aaaa", "aa", true, false), vec![0..2, 2..4]);
        assert_eq!(find_all("aaaa", "AA", false, false), vec![0..2, 2..4]);
        assert_eq!(find_all("id, user_id, id2, [id]", "id", false, true), vec![0..2, 19..21]);
        assert_eq!(find_all("x", "", false, false), Vec::<std::ops::Range<usize>>::new());
        // Non-ASCII, case-insensitive, and byte ranges stay on char boundaries.
        let hay = "café CAFÉ Café";
        let found = find_all(hay, "CAFÉ", false, false);
        assert_eq!(found.len(), 3);
        assert!(found.iter().all(|r| hay.is_char_boundary(r.start) && hay.is_char_boundary(r.end)));
        assert_eq!(&hay[found[1].clone()], "CAFÉ");
        assert_eq!(find_all("ééé", "é", false, true), Vec::<std::ops::Range<usize>>::new());
    }

    #[test]
    fn word_lists_sorted() {
        assert!(KEYWORDS.windows(2).all(|w| w[0] < w[1]));
        assert!(FUNCTIONS.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn splits_on_go() {
        let s = "select 1\nGO\nselect 2\n  go 3  \nselect 3";
        let b = split_batches(s, 0);
        assert_eq!(b.len(), 3);
        assert_eq!(b[0].text, "select 1\n");
        assert_eq!(b[1], Batch { text: "select 2\n".into(), start_line: 2, repeat: 3 });
        assert_eq!(b[2].start_line, 4);
    }

    #[test]
    fn go_inside_comment_or_string_is_ignored() {
        let s = "select 'a\nGO\nb'\n/* \nGO\n*/\nselect 1\ngo";
        let b = split_batches(s, 0);
        assert_eq!(b.len(), 1);
        assert!(b[0].text.contains("select 1"));
    }

    #[test]
    fn not_go() {
        assert_eq!(go_line("GOTO label"), None);
        assert_eq!(go_line("go x"), None);
        assert_eq!(go_line("Go -- run it"), Some(1));
    }

    #[test]
    fn tokens() {
        let t = tokenize("SELECT [a]], b], N'it''s', @x -- hi\n");
        let kinds: Vec<_> = t.iter().filter(|(k, _)| *k != Tok::Whitespace).map(|(k, _)| *k).collect();
        assert_eq!(
            kinds,
            vec![Tok::Keyword, Tok::Identifier, Tok::Operator, Tok::String, Tok::Operator, Tok::Variable, Tok::Comment]
        );
    }

    #[test]
    fn tokenize_unicode_does_not_panic() {
        let t = tokenize("select N'héllo', ñame, 日本 → x");
        let total: usize = t.iter().map(|(_, r)| r.len()).sum();
        assert_eq!(total, "select N'héllo', ñame, 日本 → x".len());
    }

    #[test]
    fn quoting() {
        assert_eq!(quote_ident("a]b"), "[a]]b]");
        assert_eq!(quote_literal("o'neil"), "N'o''neil'");
    }
}
