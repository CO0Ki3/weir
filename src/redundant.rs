//! Indexes that another one makes unnecessary. They serve no read that the other
//! does not, but every write has to keep them up to date.

use crate::analyze::Severity;
use crate::catalog::{Catalog, Index, Method, Table};
use crate::diff;
use crate::ignore::Ignores;
use crate::plan::{ColumnRef, Statement};
use crate::suggest;
use serde::Serialize;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Redundant {
    pub table: String,
    pub index: String,
    /// The index that does the same and maybe more.
    pub covered_by: String,
    /// A column that a query may sort by, which takes the shorter index.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unless: Option<String>,
    #[serde(skip)]
    text: (String, String),
}

impl fmt::Display for Redundant {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let (own, other) = &self.text;
        write!(
            f,
            "index {}.{} {own} does nothing that {} {other} does not",
            self.table, self.index, self.covered_by
        )?;
        match &self.unless {
            Some(key) => write!(f, ", unless a query looks up {own} and sorts by {key}"),
            None => Ok(()),
        }
    }
}

/// Whether `other` finds and sorts all that `index` does.
fn covers(other: &Index, index: &Index) -> bool {
    let same_kind =
        other.method == index.method && other.describe_filter() == index.describe_filter();
    let starts = other.seek.len() >= index.seek.len()
        && index.seek.iter().zip(&other.seek).all(|(a, b)| a == b);
    // An index can be read backwards, so only a mix of directions matters.
    let mirrored = index.complete
        && index.method == Method::Ordered
        && other.parts.len() >= index.parts.len()
        && index.parts.iter().zip(&other.parts).all(|(a, b)| {
            a.column == b.column && a.desc != b.desc && a.nulls_first != b.nulls_first
        });
    let starts = starts || mirrored;
    // Other methods give no order, so a longer one is another index.
    let fits = index.method == Method::Ordered || other.seek.len() == index.seek.len();
    let holds = |c: &String| other.include.contains(c) || other.seek.iter().any(|s| s.key == *c);
    same_kind && starts && fits && index.include.iter().all(holds)
}

/// Pairs of an index and one that covers it.
fn pairs(table: &Table) -> Vec<(&Index, &Index)> {
    let mut found = vec![];
    for (i, index) in table.indexes.iter().enumerate() {
        // A key says more than where to find a row.
        if index.primary || index.clustered {
            continue;
        }
        let others = table.indexes.iter().enumerate();
        let mut others = others.filter(|(j, other)| {
            let equal =
                other.seek.len() == index.seek.len() && other.include.len() == index.include.len();
            let holds = !index.unique || (other.unique || other.primary) && equal;
            // Of two that are the same, the first one stays.
            let twin = equal && other.unique == index.unique && !other.primary;
            i != *j && holds && covers(other, index) && !(twin && i < *j)
        });
        if let Some((_, other)) = others.next() {
            found.push((index, other));
        }
    }
    found
}

/// Whether two schemas both have an index of this kind.
fn had(before: &Catalog, table: &str, index: &Index) -> bool {
    let indexes = before.table(table).into_iter().flat_map(|t| &t.indexes);
    let mut same = indexes.filter(|i| i.unique == index.unique && i.describe() == index.describe());
    same.next().is_some()
}

/// Indexes of `catalog` that others cover, and that none of `statements` needs.
/// Those that `before` had in the same way are left out.
pub fn find(
    catalog: &Catalog,
    before: Option<&Catalog>,
    statements: &[Statement],
) -> Vec<Redundant> {
    let mut found = vec![];
    for (name, table) in catalog.tables() {
        let pairs = pairs(table).into_iter().filter(|(a, b)| {
            before.is_none_or(|before| !(had(before, name, a) && had(before, name, b)))
        });
        for (index, other) in pairs {
            // Many databases add the primary key to every index. Then the shorter one
            // has its rows in an order that the longer one does not.
            let longer = other.seek.len() > index.seek.len() && catalog.rules.implied_key;
            let key = table.primary().filter(|_| longer);
            let key = key.and_then(|k| k.parts.first()).map(|p| &p.column);
            let key = key.filter(|k| !index.seek.iter().any(|s| s.key == **k));
            if needs(catalog, name, index, key, statements) {
                continue;
            }
            found.push(Redundant {
                table: name.clone(),
                index: index.name.clone(),
                covered_by: other.name.clone(),
                text: (index.describe(), other.describe()),
                unless: key.filter(|_| statements.is_empty()).cloned(),
            });
        }
    }
    found
}

/// Whether a statement gets a problem without the index.
fn needs(
    catalog: &Catalog,
    table: &str,
    index: &Index,
    key: Option<&String>,
    statements: &[Statement],
) -> bool {
    let reads = |s: &&Statement| {
        s.relations
            .iter()
            .any(|r| r.table.as_deref() == Some(table))
    };
    let mut readers = statements.iter().filter(reads).peekable();
    if readers.peek().is_none() {
        return false;
    }
    let mut trial = catalog.clone();
    let indexes = catalog.table(table).map(|t| t.indexes.clone());
    let mut left = indexes.unwrap_or_default();
    left.retain(|i| i.name != index.name);
    trial.set_indexes(table, left);
    readers.any(|s| {
        let by_key = |c: &ColumnRef| {
            Some(&c.name) == key && s.relations[c.rel.0].table.as_deref() == Some(table)
        };
        if suggest::sorts(&s.root)
            .iter()
            .flatten()
            .any(|(c, _)| by_key(c))
        {
            return true;
        }
        let change = diff::compare((s, catalog), (s, &trial), &Ignores::default());
        change.worse.iter().any(|d| d.severity == Severity::Warning)
    })
}
