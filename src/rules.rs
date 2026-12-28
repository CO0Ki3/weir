//! Where databases differ in planning and in what they accept. Each entry was
//! measured on a real server; docs/support.md has the comparison.

use crate::catalog::TypeClass;

#[derive(Debug)]
pub struct Rules {
    pub name: &'static str,
    /// Secondary indexes end with the primary key without saying so.
    pub implied_primary_key: bool,
    /// Rows that arrive ordered by the first sort keys are sorted in small
    /// batches, so a LIMIT can still stop early.
    pub incremental_sort: bool,
    /// Removing duplicates stops once a LIMIT has enough distinct rows.
    pub distinct_stops_early: bool,
    /// What an UPDATE or DELETE locks beyond the rows it changes.
    pub scan_locks: Option<&'static str>,
    /// Why an INSERT without a required column fails.
    pub required_column: &'static str,
    /// Whether an index on a text column serves a comparison with a column or
    /// value of another type. `None` stands for a number written in the query.
    pub text_index_serves: fn(own: &str, other: Option<&TypeClass>) -> bool,
}

pub static MYSQL: Rules = Rules {
    name: "MySQL",
    implied_primary_key: true,
    incremental_sort: false,
    distinct_stops_early: true,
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
