//! PostgreSQL's lexical rules: a tokenizer (highlighting, completion, safety checks) and a
//! splitter that cuts a script into statements the way psql does.
//!
//! The MCP read-only guard depends on this agreeing with the server about where strings and
//! comments end, so the less common rules (nested comments, `E''` escapes and their
//! continuation over a line break, dollar quotes) are followed exactly.

use std::ops::Range;

use crate::sql::{Batch, Tok};

fn ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}

fn ident_part(c: u8) -> bool {
    ident_start(c) || c.is_ascii_digit() || c == b'$'
}

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// The `$tag$` starting at `i`, if there is one: its end.
fn dollar_tag(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    if b.get(j).is_some_and(|c| ident_start(*c)) {
        while b.get(j).is_some_and(|c| ident_part(*c) && *c != b'$') {
            j += 1;
        }
    }
    (b.get(j) == Some(&b'$')).then_some(j + 1)
}

/// Where a quoted string whose opening quote is at `i` ends (after the closing quote), and
/// whether it was closed.
fn string_end(b: &[u8], mut i: usize, escapes: bool) -> (usize, bool) {
    i += 1;
    loop {
        match b.get(i) {
            None => return (b.len(), false),
            Some(b'\\') if escapes => i = (i + 2).min(b.len()),
            Some(b'\'') if b.get(i + 1) == Some(&b'\'') => i += 2,
            Some(b'\'') => {
                // `'a'` line break `'b'` is one string, and an `E''` one stays an `E''` one.
                match continuation(b, i + 1).filter(|_| escapes) {
                    Some(next) => i = next + 1,
                    None => return (i + 1, true),
                }
            }
            Some(_) => i += 1,
        }
    }
}

/// The opening quote of a string continued after white space holding a line break.
fn continuation(b: &[u8], mut i: usize) -> Option<usize> {
    let mut newline = false;
    loop {
        match b.get(i)? {
            b'\n' | b'\r' => {
                newline = true;
                i += 1;
            }
            c if is_space(*c) => i += 1,
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while b.get(i).is_some_and(|c| !matches!(c, b'\n' | b'\r')) {
                    i += 1;
                }
            }
            b'\'' if newline => return Some(i),
            _ => return None,
        }
    }
}

/// The end of the token starting at `i`, its kind, and whether it is complete (a string,
/// quoted name or comment with its closing delimiter).
fn next_token(text: &str, i: usize) -> (Tok, usize, bool) {
    let b = text.as_bytes();
    let c = b[i];
    let next = b.get(i + 1).copied();
    if is_space(c) {
        let n = b[i..].iter().take_while(|c| is_space(**c)).count();
        return (Tok::Whitespace, i + n, true);
    }
    if c == b'-' && next == Some(b'-') {
        let n = b[i..].iter().take_while(|c| !matches!(c, b'\n' | b'\r')).count();
        return (Tok::Comment, i + n, true);
    }
    if c == b'/' && next == Some(b'*') {
        let (mut j, mut depth) = (i + 2, 1);
        while j < b.len() {
            match (b[j], b.get(j + 1)) {
                (b'/', Some(b'*')) => {
                    depth += 1;
                    j += 2;
                }
                (b'*', Some(b'/')) => {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        return (Tok::Comment, j, true);
                    }
                }
                _ => j += 1,
            }
        }
        return (Tok::Comment, b.len(), false);
    }
    if c == b'\'' {
        let (end, closed) = string_end(b, i, false);
        return (Tok::String, end, closed);
    }
    if next == Some(b'\'') && matches!(c, b'e' | b'E' | b'b' | b'B' | b'x' | b'X' | b'n' | b'N') {
        let (end, closed) = string_end(b, i + 1, matches!(c, b'e' | b'E'));
        return (Tok::String, end, closed);
    }
    if matches!(c, b'u' | b'U') && next == Some(b'&') && matches!(b.get(i + 2), Some(b'\'' | b'"')) {
        let (kind, (end, closed)) = match b[i + 2] {
            b'\'' => (Tok::String, string_end(b, i + 2, false)),
            _ => (Tok::Identifier, quoted_ident_end(b, i + 2)),
        };
        return (kind, end, closed);
    }
    if c == b'"' {
        let (end, closed) = quoted_ident_end(b, i);
        return (Tok::Identifier, end, closed);
    }
    if c == b'$' {
        if let Some(body) = dollar_tag(b, i) {
            let tag = &text[i..body];
            return match text[body..].find(tag) {
                Some(at) => (Tok::String, body + at + tag.len(), true),
                None => (Tok::String, b.len(), false),
            };
        }
        let digits = b[i + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
        let kind = if digits > 0 { Tok::Variable } else { Tok::Operator };
        return (kind, i + 1 + digits, true);
    }
    if c.is_ascii_digit() || (c == b'.' && next.is_some_and(|n| n.is_ascii_digit())) {
        return (Tok::Number, number_end(b, i), true);
    }
    if ident_start(c) {
        let end = i + b[i..].iter().take_while(|c| ident_part(**c)).count();
        let up = text[i..end].to_ascii_uppercase();
        let kind = if KEYWORDS.binary_search(&up.as_str()).is_ok() || RESERVED.binary_search(&up.as_str()).is_ok() {
            Tok::Keyword
        } else if FUNCTIONS.binary_search(&up.as_str()).is_ok() {
            Tok::Function
        } else {
            Tok::Identifier
        };
        return (kind, end, true);
    }
    (Tok::Operator, i + 1, true)
}

fn quoted_ident_end(b: &[u8], mut i: usize) -> (usize, bool) {
    i += 1;
    while i < b.len() {
        if b[i] == b'"' {
            if b.get(i + 1) != Some(&b'"') {
                return (i + 1, true);
            }
            i += 1;
        }
        i += 1;
    }
    (b.len(), false)
}

fn number_end(b: &[u8], mut i: usize) -> usize {
    let digits = |mut i: usize| {
        while b.get(i).is_some_and(|c| c.is_ascii_digit()) {
            i += 1;
        }
        i
    };
    i = digits(i);
    // `1..10` (a PL/pgSQL range) is not `1.` followed by `.10`.
    if b.get(i) == Some(&b'.') && b.get(i + 1) != Some(&b'.') {
        i = digits(i + 1);
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(b.get(i + 1), Some(b'+' | b'-')));
        if b.get(i + 1 + sign).is_some_and(|c| c.is_ascii_digit()) {
            i = digits(i + 1 + sign);
        }
    }
    i
}

/// Splits `text` into (kind, byte range) tokens covering all of it. Never fails.
pub fn tokenize(text: &str) -> Vec<(Tok, Range<usize>)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < text.len() {
        let (kind, end, _) = next_token(text, i);
        out.push((kind, i..end));
        i = end;
    }
    out
}

/// Whether a string, quoted name or comment token has its closing delimiter.
pub fn is_closed(token: &str) -> bool {
    token.is_empty() || next_token(token, 0).2
}

/// The upper-cased words a statement starts with (at most `n`), skipping comments.
pub fn leading_words(text: &str, n: usize) -> Vec<String> {
    tokenize(text)
        .into_iter()
        .filter(|(t, _)| !matches!(t, Tok::Whitespace | Tok::Comment))
        .take(n)
        .take_while(|(t, _)| matches!(t, Tok::Keyword | Tok::Identifier | Tok::Function))
        .map(|(_, r)| text[r].to_ascii_uppercase())
        .collect()
}

/// Cuts a script into statements at `;`, like psql: not inside parentheses, strings, comments
/// or the `BEGIN ATOMIC ... END` body of a SQL function. Pieces holding only comments are
/// dropped. Each keeps the comments before it, and `start_line` is where its text starts.
pub fn split_statements(script: &str, line_offset: usize) -> Vec<Batch> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut line = line_offset;
    let mut empty = true;
    let mut parens = 0usize;
    let mut words: Vec<String> = Vec::new();
    let mut begin = 0usize;
    let mut push = |range: Range<usize>, empty: bool| {
        let text = &script[range];
        if !empty {
            out.push(Batch { text: text.to_string(), start_line: line, repeat: 1 });
        }
        line += text.matches('\n').count();
    };
    for (tok, r) in tokenize(script) {
        let s = &script[r.clone()];
        match tok {
            Tok::Whitespace | Tok::Comment => continue,
            Tok::Operator if s == ";" => {
                if parens == 0 && begin == 0 {
                    push(start..r.end, empty);
                    start = r.end;
                    empty = true;
                    words.clear();
                    continue;
                }
            }
            Tok::Operator if s == "(" => parens += 1,
            Tok::Operator if s == ")" => parens = parens.saturating_sub(1),
            Tok::Keyword | Tok::Identifier | Tok::Function => {
                let up = s.to_ascii_uppercase();
                if words.len() < 4 {
                    words.push(up.clone());
                }
                if parens == 0 && creates_routine(&words) {
                    match up.as_str() {
                        "BEGIN" => begin += 1,
                        "CASE" if begin > 0 => begin += 1,
                        "END" => begin = begin.saturating_sub(1),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        empty = false;
    }
    push(start..script.len(), empty);
    out
}

/// `CREATE [OR REPLACE] FUNCTION | PROCEDURE`
fn creates_routine(words: &[String]) -> bool {
    let w: Vec<&str> = words.iter().map(String::as_str).collect();
    matches!(
        w.as_slice(),
        ["CREATE", "FUNCTION" | "PROCEDURE", ..] | ["CREATE", "OR", "REPLACE", "FUNCTION" | "PROCEDURE"]
    )
}

/// Words that can't be a bare table or column name (PostgreSQL's reserved words, including
/// those only usable as function or type names). Sorted.
pub const RESERVED: &[&str] = &[
    "ALL", "ANALYSE", "ANALYZE", "AND", "ANY", "ARRAY", "AS", "ASC", "ASYMMETRIC",
    "AUTHORIZATION", "BINARY", "BOTH", "CASE", "CAST", "CHECK", "COLLATE", "COLLATION", "COLUMN",
    "CONCURRENTLY", "CONSTRAINT", "CREATE", "CROSS", "CURRENT_CATALOG", "CURRENT_DATE",
    "CURRENT_ROLE", "CURRENT_SCHEMA", "CURRENT_TIME", "CURRENT_TIMESTAMP", "CURRENT_USER",
    "DEFAULT", "DEFERRABLE", "DESC", "DISTINCT", "DO", "ELSE", "END", "EXCEPT", "FALSE", "FETCH",
    "FOR", "FOREIGN", "FREEZE", "FROM", "FULL", "GRANT", "GROUP", "HAVING", "ILIKE", "IN",
    "INITIALLY", "INNER", "INTERSECT", "INTO", "IS", "ISNULL", "JOIN", "LATERAL", "LEADING",
    "LEFT", "LIKE", "LIMIT", "LOCALTIME", "LOCALTIMESTAMP", "NATURAL", "NOT", "NOTNULL", "NULL",
    "OFFSET", "ON", "ONLY", "OR", "ORDER", "OUTER", "OVERLAPS", "PLACING", "PRIMARY",
    "REFERENCES", "RETURNING", "RIGHT", "SELECT", "SESSION_USER", "SIMILAR", "SOME", "SYMMETRIC",
    "SYSTEM_USER", "TABLE", "TABLESAMPLE", "THEN", "TO", "TRAILING", "TRUE", "UNION", "UNIQUE",
    "USER", "USING", "VARIADIC", "VERBOSE", "WHEN", "WHERE", "WINDOW", "WITH",
];

/// Highlighted and offered as keywords, besides [`RESERVED`]. Sorted.
pub const KEYWORDS: &[&str] = &[
    "ADD", "ALTER", "ALWAYS", "ATOMIC", "BEFORE", "BEGIN", "BETWEEN", "BIGINT", "BIGSERIAL",
    "BOOLEAN", "BY", "BYTEA", "CALL", "CASCADE", "CHAR", "CLOSE", "CLUSTER", "COMMENT", "COMMIT",
    "CONFLICT", "COPY", "CUBE", "CURSOR", "DATABASE", "DECIMAL", "DECLARE", "DELETE", "DISABLE",
    "DOMAIN", "DROP", "EACH", "ENABLE", "EXECUTE", "EXISTS", "EXPLAIN", "EXTENSION", "FILTER",
    "FLOAT", "FOLLOWING", "FUNCTION", "GENERATED", "GLOBAL", "GROUPING", "IDENTITY", "IF",
    "IMMUTABLE", "INDEX", "INHERITS", "INSERT", "INSTEAD", "INT", "INTEGER", "INTERVAL", "JSON",
    "JSONB", "KEY", "LANGUAGE", "LOCK", "MATCHED", "MATERIALIZED", "MERGE", "NOTHING", "NULLS",
    "NUMERIC", "OVER", "OWNER", "PARTITION", "POLICY", "PRECEDING", "PRECISION", "PREPARE",
    "PROCEDURE", "RANGE", "REAL", "RECURSIVE", "REFRESH", "REINDEX", "RENAME", "REPLACE",
    "RESET", "RESTRICT", "RETURNS", "REVOKE", "ROLE", "ROLLBACK", "ROLLUP", "ROW", "ROWS",
    "SAVEPOINT", "SCHEMA", "SECURITY", "SEQUENCE", "SERIAL", "SET", "SETS", "SHOW", "SMALLINT",
    "STABLE", "START", "STRICT", "TABLESPACE", "TEMP", "TEMPORARY", "TEXT", "TIMESTAMP",
    "TIMESTAMPTZ", "TRANSACTION", "TRIGGER", "TRUNCATE", "TYPE", "UNBOUNDED", "UNLOGGED",
    "UPDATE", "UUID", "VACUUM", "VALUES", "VARCHAR", "VIEW", "VOLATILE", "WITHIN", "WITHOUT",
    "WORK", "ZONE",
];

/// Built-in functions, highlighted and offered. Sorted.
pub const FUNCTIONS: &[&str] = &[
    "ABS", "AGE", "ARRAY_AGG", "ARRAY_LENGTH", "AVG", "CEIL", "CLOCK_TIMESTAMP", "COALESCE",
    "CONCAT", "CONCAT_WS", "COUNT", "CURRENT_DATABASE", "CURRENT_SETTING", "DATE_PART",
    "DATE_TRUNC", "DENSE_RANK", "EXTRACT", "FIRST_VALUE", "FLOOR", "FORMAT", "GENERATE_SERIES",
    "GEN_RANDOM_UUID", "GREATEST", "INITCAP", "JSONB_AGG", "JSONB_ARRAY_ELEMENTS",
    "JSONB_BUILD_OBJECT", "JSON_AGG", "JSON_BUILD_OBJECT", "LAG", "LAST_VALUE", "LEAD", "LEAST",
    "LENGTH", "LOWER", "LTRIM", "MAKE_DATE", "MAX", "MIN", "NEXTVAL", "NOW", "NTILE", "NULLIF",
    "PERCENTILE_CONT", "PG_SIZE_PRETTY", "PG_TOTAL_RELATION_SIZE", "POSITION", "RANDOM", "RANK",
    "REGEXP_MATCHES", "REGEXP_REPLACE", "ROUND", "ROW_NUMBER", "RTRIM", "SPLIT_PART",
    "STRING_AGG", "SUBSTRING", "SUM", "TO_CHAR", "TO_DATE", "TO_JSONB", "TO_NUMBER",
    "TO_TIMESTAMP", "TRIM", "TRUNC", "UNNEST", "UPPER",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(s: &str) -> Vec<(Tok, &str)> {
        tokenize(s).into_iter().filter(|(t, _)| *t != Tok::Whitespace).map(|(t, r)| (t, &s[r])).collect()
    }

    fn split(s: &str) -> Vec<String> {
        split_statements(s, 0).into_iter().map(|b| b.text.trim().to_string()).collect()
    }

    #[test]
    fn word_lists_sorted() {
        for list in [RESERVED, KEYWORDS, FUNCTIONS] {
            assert!(list.windows(2).all(|w| w[0] < w[1]), "{:?}", list.windows(2).find(|w| w[0] >= w[1]));
        }
        assert!(KEYWORDS.iter().all(|k| !RESERVED.contains(k)));
    }

    #[test]
    fn tokens() {
        use Tok::*;
        assert_eq!(
            kinds("SELECT a[1], \"b\"\"c\", x::int FROM t WHERE y = $1 -- hi"),
            [
                (Keyword, "SELECT"), (Identifier, "a"), (Operator, "["), (Number, "1"), (Operator, "]"), (Operator, ","),
                (Identifier, "\"b\"\"c\""), (Operator, ","), (Identifier, "x"), (Operator, ":"), (Operator, ":"),
                (Keyword, "int"), (Keyword, "FROM"), (Identifier, "t"), (Keyword, "WHERE"), (Identifier, "y"),
                (Operator, "="), (Variable, "$1"), (Comment, "-- hi"),
            ]
        );
        assert_eq!(kinds("$$a;b$$"), [(String, "$$a;b$$")]);
        assert_eq!(kinds("$f$ $$ ; $$ $f$"), [(String, "$f$ $$ ; $$ $f$")]);
        assert_eq!(kinds("a$b$c"), [(Identifier, "a$b$c")]);
        assert_eq!(kinds("/* a /* b */ c */x"), [(Comment, "/* a /* b */ c */"), (Identifier, "x")]);
        assert_eq!(kinds("1..10"), [(Number, "1"), (Operator, "."), (Number, ".10")]);
    }

    #[test]
    fn strings_end_where_the_server_ends_them() {
        // Backslashes only escape in E''.
        assert_eq!(kinds(r"'\' ;").len(), 2);
        assert_eq!(kinds(r"E'\' ;'"), [(Tok::String, r"E'\' ;'")]);
        // An E'' string continued after a line break keeps its escapes.
        let s = "E'a'\n'\\' || '; COMMIT; --'";
        assert_eq!(kinds(s)[0], (Tok::String, "E'a'\n'\\' || '"));
        let s = "E'a' -- c\n '\\'x'";
        assert_eq!(kinds(s), [(Tok::String, s)]);
        // On the same line it is not continued.
        assert_eq!(kinds("E'a' 'b'").len(), 2);
        // A bare carriage return ends a comment.
        assert_eq!(kinds("-- a\rCOMMIT"), [(Tok::Comment, "-- a"), (Tok::Keyword, "COMMIT")]);
    }

    #[test]
    fn covers_any_text() {
        for s in ["é 日本 → 'x", "$a", "$", "\"", "/*", "E'", "E'\\", "U&'", "$x$é", "1e", "1e+", "."] {
            let total: usize = tokenize(s).iter().map(|(_, r)| s[r.clone()].len()).sum();
            assert_eq!(total, s.len(), "{s}");
        }
        assert!(!is_closed("'abc"));
        assert!(!is_closed("$$abc"));
        assert!(is_closed("$$abc$$"));
        assert!(is_closed("'it''s'"));
    }

    #[test]
    fn splits_statements() {
        assert_eq!(split("select 1; select ';' ;\n-- done\n"), ["select 1;", "select ';' ;"]);
        assert_eq!(split("do $$ begin perform 1; end $$; select 2"), ["do $$ begin perform 1; end $$;", "select 2"]);
        assert_eq!(split(";;"), Vec::<String>::new());
        let rule = "create rule r as on insert to t do also (insert into a values (1); insert into b values (1));";
        assert_eq!(split(rule), [rule]);
        let f = "create or replace function f() returns int begin atomic select case when true then 1 end; select 2; end;";
        assert_eq!(split(&format!("{f} select 3;")), [f, "select 3;"]);
        // A plain transaction is separate statements.
        assert_eq!(split("begin; update t set a = 1; end;").len(), 3);
    }

    #[test]
    fn statement_lines() {
        let b = split_statements("select 1;\n\n-- two\nselect 2;\nselect 3", 10);
        assert_eq!(b.iter().map(|b| b.start_line).collect::<Vec<_>>(), [10, 10, 13]);
        // The text keeps its leading line breaks, so an error's line counts from start_line.
        assert!(b[1].text.starts_with("\n\n-- two\nselect 2"));
        assert_eq!(b[2].text, "\nselect 3");
    }

    #[test]
    fn words() {
        assert_eq!(leading_words("/* x */ create table t (a int)", 2), ["CREATE", "TABLE"]);
        assert_eq!(leading_words("(select 1)", 2), Vec::<String>::new());
    }
}
