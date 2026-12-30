//! Which database engine a connection talks to, and the small SQL differences that follow.

use serde::{Deserialize, Serialize};

use crate::sql;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum Engine {
    #[default]
    SqlServer,
    Postgres,
}

impl Engine {
    pub const ALL: [Engine; 2] = [Engine::SqlServer, Engine::Postgres];

    pub fn label(self) -> &'static str {
        match self {
            Engine::SqlServer => "SQL Server",
            Engine::Postgres => "PostgreSQL",
        }
    }

    /// The schema an unqualified name normally means.
    pub fn default_schema(self) -> &'static str {
        match self {
            Engine::SqlServer => "dbo",
            Engine::Postgres => "public",
        }
    }

    /// `[name]` or `"name"`.
    pub fn quote_ident(self, name: &str) -> String {
        match self {
            Engine::SqlServer => sql::quote_ident(name),
            Engine::Postgres => crate::pg::quote_ident(name),
        }
    }

    /// Names of the databases a query window can switch to.
    pub fn databases_query(self) -> &'static str {
        match self {
            Engine::SqlServer => "SELECT name FROM sys.databases WHERE state = 0 ORDER BY name",
            Engine::Postgres => {
                "SELECT datname FROM pg_catalog.pg_database WHERE datallowconn AND NOT datistemplate ORDER BY datname"
            }
        }
    }

    pub fn tokenize(self, text: &str) -> Vec<(sql::Tok, std::ops::Range<usize>)> {
        match self {
            Engine::SqlServer => sql::tokenize(text),
            Engine::Postgres => crate::pg::lex::tokenize(text),
        }
    }

    /// What Execute sends one at a time: `GO` batches, or for PostgreSQL single statements.
    pub fn split_batches(self, script: &str, line_offset: usize) -> Vec<sql::Batch> {
        match self {
            Engine::SqlServer => sql::split_batches(script, line_offset),
            Engine::Postgres => crate::pg::lex::split_statements(script, line_offset),
        }
    }
}
