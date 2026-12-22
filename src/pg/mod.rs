//! PostgreSQL support: the parts that differ from SQL Server.
//!
//! - [`lex`]: tokenizer and statement splitter;
//! - [`session`]: the connection worker behind [`crate::db::Session`];
//! - [`explorer`]: Object Explorer queries and scripting;
//! - [`properties`]: the Properties pane;
//! - [`tools`]: the MCP tools and their read-only guard.
//!
//! The catalog queries need PostgreSQL 12 or later.

pub mod explorer;
pub mod lex;
pub mod properties;
pub mod session;
pub mod tools;
mod tls;

/// `"name"`, with `"` doubled.
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `name` when it can be written bare, else `"name"`.
pub fn ident(name: &str) -> String {
    if needs_quoting(name) { quote_ident(name) } else { name.to_string() }
}

/// A string literal that means the same whatever `standard_conforming_strings` is.
pub fn quote_literal(s: &str) -> String {
    let doubled = s.replace('\'', "''");
    if s.contains('\\') { format!("E'{}'", doubled.replace('\\', "\\\\")) } else { format!("'{doubled}'") }
}

/// Unquoted names fold to lower case, so anything else needs quotes, as do reserved words.
pub fn needs_quoting(name: &str) -> bool {
    let mut chars = name.chars();
    let plain = chars.next().is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '$'));
    !plain || lex::RESERVED.binary_search(&name.to_ascii_uppercase().as_str()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(quote_literal("o'neil"), "'o''neil'");
        assert_eq!(quote_literal(r"a\'b"), r"E'a\\''b'");
        assert_eq!(ident("orders"), "orders");
        assert_eq!(ident("Orders"), "\"Orders\"");
        assert_eq!(ident("order"), "\"order\"");
        assert_eq!(ident("2x"), "\"2x\"");
        assert_eq!(ident(""), "\"\"");
    }
}
