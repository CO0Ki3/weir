//! Where databases differ in planning and in what they accept. Each entry was
//! measured on a real server; docs/support.md has the comparison.

use crate::catalog::TypeClass;
use sqlparser::dialect::{Dialect, MySqlDialect, PostgreSqlDialect};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    MySql,
    PostgreSql,
}

#[derive(Debug)]
pub struct Rules {
    pub engine: Engine,
    pub name: &'static str,
    pub dialect: &'static (dyn Dialect + Sync),
    /// Secondary indexes end with the primary key without saying so.
    pub implied_primary_key: bool,
    /// Rows that arrive ordered by the first sort keys are sorted in small
    /// batches, so a LIMIT can still stop early.
    pub incremental_sort: bool,
    /// Removing duplicates stops once a LIMIT has enough distinct rows.
    pub distinct_stops_early: bool,
    /// Whether an index on a text column serves `LIKE 'x%'` without having been
    /// made for it.
    pub like_uses_any_index: bool,
    /// A subquery in FROM hands on its rows as they come, unless its own work
    /// keeps it from doing so. Otherwise it is written out first.
    pub derived_streams: bool,
    /// An INSERT without a column list may give fewer values than columns.
    pub short_insert: bool,
    /// What an UPDATE or DELETE locks beyond the rows it changes.
    pub scan_locks: Option<&'static str>,
    /// Why an INSERT without a required column fails.
    pub required_column: &'static str,
    /// Whether an index on a text column serves a comparison with a column or
    /// value of another type. `None` stands for a number written in the query.
    pub text_index_serves: fn(own: &str, other: Option<&TypeClass>) -> bool,
}

impl Rules {
    pub fn is_postgres(&self) -> bool {
        self.engine == Engine::PostgreSql
    }
}

pub static MYSQL: Rules = Rules {
    engine: Engine::MySql,
    name: "MySQL",
    dialect: &MySqlDialect {},
    implied_primary_key: true,
    incremental_sort: false,
    distinct_stops_early: true,
    like_uses_any_index: true,
    derived_streams: false,
    short_insert: false,
    scan_locks: Some(
        "locks every row it reads until the transaction ends, not only those that match \
         (under REPEATABLE READ, the default)",
    ),
    required_column: "the column is NOT NULL without a default, so MySQL rejects this in strict \
                      mode, the default",
    text_index_serves: mysql_text_index_serves,
};

/// MySQL converts the column when the other side is no text, and then cannot
/// use its index. Two columns of one character set only compare if one is
/// `_bin`, which wins. Across character sets the narrower side is converted to
/// utf8mb4.
fn mysql_text_index_serves(own: &str, other: Option<&TypeClass>) -> bool {
    let other = match other {
        Some(TypeClass::String(other)) => other,
        Some(TypeClass::Other) => return true,
        _ => return false,
    };
    let charset = |c: &str| c.split('_').next().unwrap_or_default().to_string();
    if own == other {
        true
    } else if charset(own) == charset(other) {
        own.ends_with("_bin")
    } else {
        charset(own) == "utf8mb4"
    }
}

pub static POSTGRESQL: Rules = Rules {
    engine: Engine::PostgreSql,
    name: "PostgreSQL",
    dialect: &PostgreSqlDialect {},
    implied_primary_key: false,
    incremental_sort: true,
    distinct_stops_early: false,
    // Unless the database uses the C collation, which a dump does not tell.
    like_uses_any_index: false,
    derived_streams: true,
    short_insert: true,
    // Only the rows that match.
    scan_locks: None,
    required_column: "the column is NOT NULL without a default, so PostgreSQL rejects this",
    // Text and numbers do not compare at all, and collations do not matter
    // for equality.
    text_index_serves: |_, other| matches!(other, Some(TypeClass::String(_) | TypeClass::Other)),
};
