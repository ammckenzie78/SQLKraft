//! Context-aware completion for the query editor: what the caret is in, which tables are in
//! scope, what to offer, how to rank it and how to insert it, plus the database metadata model
//! and the catalog queries that fill it. No UI: see `app::completion_popup`.

mod catalog;
mod context;
mod suggest;
pub mod values;

pub use catalog::{Catalog, Column, DbObject, Literal, ObjKind, Param, has_ddl, script_has_ddl};
pub use context::{Clause, Context, ProcCall, TableRef, context, context_for, unquote};
pub use suggest::{MAX_ITEMS, Metadata, Suggestions, suggest};

use crate::engine::Engine;
use crate::sql::KEYWORDS;

/// What an offered item is; shown in the popup next to its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Keyword,
    Function,
    Table,
    View,
    Column,
    Procedure,
    Schema,
    Database,
    /// A column's value (experimental value suggestions).
    Value,
    /// A stored procedure's parameter, in an EXEC's arguments.
    Parameter,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Keyword => "keyword",
            Kind::Function => "function",
            Kind::Table => "table",
            Kind::View => "view",
            Kind::Column => "column",
            Kind::Procedure => "procedure",
            Kind::Schema => "schema",
            Kind::Database => "database",
            Kind::Value => "value",
            Kind::Parameter => "parameter",
        }
    }
}

/// One entry in the completion list.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub name: String,
    pub kind: Kind,
    /// A column's type, an object's schema, ...
    pub detail: String,
    /// What replaces the word under the caret when accepted.
    pub insert: String,
    /// Byte range of the text replaced instead of the context's word (`= '` becomes
    /// `IS NULL`).
    pub replace: Option<std::ops::Range<usize>>,
}


/// How well `name` matches what was typed, best first, case-insensitive:
/// - 0: exact;
/// - 1: prefix (`cust` → `CustomerId`);
/// - 2: segments from the start (`cuid` → `CustomerId`, `ord_li` → `order_lines`);
/// - 3: segments from a later word (`id` → `CustomerId`, `lines` → `order_lines`);
/// - 4: anywhere in the name (`tome` → `CustomerId`);
///
/// 3 and 4 need at least two typed characters.
/// - `None`: not at all.
pub fn score(prefix: &str, name: &str) -> Option<u8> {
    if prefix.is_empty() {
        return Some(1);
    }
    let (p, n) = (prefix.to_lowercase(), name.to_lowercase());
    if p == n {
        return Some(0);
    }
    if n.starts_with(&p) {
        return Some(1);
    }
    let segs: Vec<Vec<char>> = segments(name).iter().map(|s| s.to_lowercase().chars().collect()).collect();
    let squeezed: Vec<char> = p.chars().filter(|c| !matches!(c, '_' | ' ')).collect();
    if segment_match(&squeezed, &segs) {
        Some(2)
    } else if p.chars().count() < 2 {
        // One letter would match almost everything.
        None
    } else if (1..segs.len()).any(|j| segment_match(&squeezed, &segs[j..])) {
        Some(3)
    } else {
        n.contains(&p).then_some(4)
    }
}

/// Splits `CustomerId`, `order_lines`, `XMLParser2` into `Customer`/`Id`, `order`/`lines`,
/// `XML`/`Parser`/`2`.
pub fn segments(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if matches!(c, '_' | ' ' | '-' | '.') {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if let Some(prev) = cur.chars().last() {
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            let boundary = (c.is_uppercase() && (prev.is_lowercase() || prev.is_ascii_digit()))
                || (c.is_uppercase() && prev.is_uppercase() && next_lower)
                || (c.is_ascii_digit() != prev.is_ascii_digit());
            if boundary {
                out.push(std::mem::take(&mut cur));
            }
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Can `p` be spelled by prefixes of `segs`, in order (segments may be skipped, the first
/// may not)?
fn segment_match(p: &[char], segs: &[Vec<char>]) -> bool {
    fn go(p: &[char], segs: &[Vec<char>], first: bool) -> bool {
        if p.is_empty() {
            return true;
        }
        for (j, seg) in segs.iter().enumerate() {
            if first && j > 0 {
                break;
            }
            let max = seg.len().min(p.len());
            for k in (1..=max).rev() {
                if seg[..k] == p[..k] && go(&p[k..], &segs[j + 1..], false) {
                    return true;
                }
            }
        }
        false
    }
    go(p, segs, true)
}

/// Needs `[...]`: not a regular identifier, or a reserved word.
pub fn needs_quoting(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else { return true };
    if !(first.is_alphabetic() || matches!(first, '_' | '#' | '@')) {
        return true;
    }
    if !chars.all(|c| c.is_alphanumeric() || matches!(c, '_' | '#' | '@' | '$')) {
        return true;
    }
    KEYWORDS.binary_search(&name.to_ascii_uppercase().as_str()).is_ok()
}

fn quote_unless_plain(engine: Engine, name: &str) -> String {
    let quote = match engine {
        Engine::SqlServer => needs_quoting(name),
        Engine::Postgres => crate::pg::needs_quoting(name),
    };
    if quote { engine.quote_ident(name) } else { name.to_string() }
}

#[cfg(test)]
mod tests;
