//! Indexes that would solve a problem. Each one is tried first: it is added to
//! the schema, and only suggested if the analysis then no longer finds the problem.

use crate::access::{self, Block, Kind};
use crate::analyze::{Diagnostic, Severity, analyze};
use crate::catalog::{Catalog, Column, Index, IndexPart, Method, SeekPart, Table};
use crate::facts::Context;
use crate::plan::{ColumnRef, Expr, Op, RelId, Statement};
use serde::Serialize;
use std::collections::BTreeSet;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Suggestion {
    pub table: String,
    /// Such as `created_at desc`.
    pub columns: Vec<String>,
    /// Indexes that start the new one, so that it may take their place.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub replaces: Vec<String>,
}

impl fmt::Display for Suggestion {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let columns = self.columns.join(", ");
        write!(f, "an index on {} ({columns}) would avoid this", self.table)?;
        match self.replaces.as_slice() {
            [] => Ok(()),
            names => write!(f, " and may replace {}", names.join(", ")),
        }
    }
}

/// Problems that an index can solve.
const SOLVABLE: &[&str] = &["correlated-subquery", "full-scan", "limit-not-bounding"];
const MAX_COLUMNS: usize = 4;
/// Characters. Databases limit the bytes of a key, to between 1700 and 3072.
const MAX_LENGTH: usize = 400;

/// Each column with whether it descends.
type Columns = Vec<(String, bool)>;

pub struct Suggester {
    /// The schema, in which indexes are tried.
    trial: Catalog,
}

impl Suggester {
    pub fn new(catalog: &Catalog) -> Suggester {
        Suggester {
            trial: catalog.clone(),
        }
    }

    /// Adds suggestions to problems of `statement` that have not been ignored.
    pub fn fill(&mut self, statement: &Statement, found: &mut [Diagnostic]) {
        let open = |d: &Diagnostic| {
            d.severity == Severity::Warning && d.ignored.is_none() && SOLVABLE.contains(&d.code)
        };
        if !found.iter().any(open) {
            return;
        }
        let mut changed: Vec<(String, Vec<Index>)> = vec![];
        let mut now = analyze(statement, &self.trial);
        for i in 0..found.len() {
            // An index that was suggested for another problem can solve this one.
            if !open(&found[i]) || found[i].suggestion.is_some() || count(&now, &found[i]) == 0 {
                continue;
            }
            for (table, columns) in self.candidates(statement, &found[i]) {
                let Some(own) = self.trial.table(&table) else {
                    continue;
                };
                let before = own.indexes.clone();
                let suggestion = describe(&table, own, &columns);
                let index = index(&columns, self.trial.rules.nulls_last);
                let indexes = [before.clone(), vec![index]].concat();
                self.trial.set_indexes(&table, indexes);
                let then = analyze(statement, &self.trial);
                let warns = |d: &&Diagnostic| d.severity == Severity::Warning;
                let worse = then.iter().filter(warns).any(|d| count(&now, d) == 0);
                if worse || count(&then, &found[i]) >= count(&now, &found[i]) {
                    self.trial.set_indexes(&table, before);
                    continue;
                }
                for d in found.iter_mut().filter(|d| open(d)) {
                    if d.suggestion.is_none() && count(&then, d) < count(&now, d) {
                        d.suggestion = Some(suggestion.clone());
                    }
                }
                now = then;
                changed.push((table, before));
                break;
            }
        }
        for (table, indexes) in changed.into_iter().rev() {
            self.trial.set_indexes(&table, indexes);
        }
    }

    /// Indexes worth trying, the most promising first.
    fn candidates(&self, statement: &Statement, problem: &Diagnostic) -> Vec<(String, Columns)> {
        let cx = Context {
            catalog: &self.trial,
            relations: &statement.relations,
        };
        let sorts = match problem.code {
            "limit-not-bounding" => sorts(&statement.root),
            _ => vec![],
        };
        let mut first = vec![];
        let mut second = vec![];
        for block in access::of_statement(statement, &cx) {
            for rel in block.tables.iter().map(|t| t.rel) {
                let Some(table) = &statement.relations[rel.0].table else {
                    continue;
                };
                // A stored view may not take any index.
                if !problem.tables.contains(table) || self.trial.views.contains_key(table) {
                    continue;
                }
                let (good, fair) = match problem.code {
                    "limit-not-bounding" => (ordering(&block, rel, &sorts), vec![]),
                    _ => narrowing(&block, rel),
                };
                first.extend(good.into_iter().map(|c| (table.clone(), c)));
                second.extend(fair.into_iter().map(|c| (table.clone(), c)));
            }
        }
        first.extend(second);
        let fits = |(table, columns): &(String, Columns)| {
            self.trial.table(table).is_some_and(|t| usable(t, columns))
        };
        first.retain(fits);
        first
    }
}

/// How often `problem` occurs in `found`.
fn count(found: &[Diagnostic], problem: &Diagnostic) -> usize {
    let same = |d: &&Diagnostic| {
        d.code == problem.code && d.message == problem.message && d.tables == problem.tables
    };
    found.iter().filter(same).count()
}

/// Columns to look up: those with a fixed value, then one with a range. Those
/// that a join compares come second, since they need another table first.
fn narrowing(block: &Block, rel: RelId) -> (Vec<Columns>, Vec<Columns>) {
    let of = |kinds: &[Kind], joined: bool| -> Vec<String> {
        let seeks = block.seeks.iter().filter(|s| s.column.rel == rel);
        let seeks = seeks.filter(|s| kinds.contains(&s.kind) && s.sources.is_empty() != joined);
        seeks.map(|s| s.column.name.clone()).collect()
    };
    let list = |names: Vec<String>| -> Columns {
        let mut seen = BTreeSet::new();
        let names = names.into_iter().filter(|n| seen.insert(n.clone()));
        names.map(|n| (n, false)).take(MAX_COLUMNS).collect()
    };
    let fixed = [of(&[Kind::One], false), of(&[Kind::Many], false)].concat();
    let range: Vec<String> = of(&[Kind::Range, Kind::Prefix], false)
        .into_iter()
        .take(1)
        .collect();
    let joins = of(&[Kind::One, Kind::Many], true);
    let own = list([fixed.clone(), range].concat());
    let all = list([joins.clone(), fixed].concat());
    let joined = if joins.is_empty() { vec![] } else { vec![all] };
    (vec![own], joined)
}

/// Columns that give the order of a sort. None if a condition would then be
/// checked row by row: an index can take long to find enough rows that way.
fn ordering(block: &Block, rel: RelId, sorts: &[Vec<(ColumnRef, bool)>]) -> Vec<Columns> {
    let fixed = block
        .seeks
        .iter()
        .filter(|s| s.column.rel == rel && s.kind == Kind::One && s.sources.is_empty());
    let fixed: Vec<&String> = fixed.map(|s| &s.column.name).collect();
    // Databases rarely see that a key from another table changes nothing.
    let here = |c: &ColumnRef| block.tables.iter().any(|t| t.rel == c.rel);
    let sorts: Vec<_> = sorts
        .iter()
        .filter(|s| s.iter().any(|(c, _)| here(c)))
        .collect();
    if sorts.iter().any(|s| s.iter().any(|(c, _)| c.rel != rel)) {
        return vec![];
    }
    let mut found = vec![];
    for keys in sorts {
        let same = keys.iter().all(|(_, desc)| *desc == keys[0].1);
        // An index can be read backwards.
        for written in [false, true] {
            if !written && !same {
                continue;
            }
            let keys = keys.iter().map(|(c, desc)| (&c.name, *desc && written));
            let mut columns: Columns = vec![];
            for (name, desc) in fixed.iter().map(|n| (*n, false)).chain(keys) {
                if !columns.iter().any(|(c, _)| c == name) {
                    columns.push((name.clone(), desc));
                }
            }
            let inside = |c: &ColumnRef| c.rel == rel && columns.iter().any(|(n, _)| *n == c.name);
            if block.restricted.iter().all(inside) && columns.len() <= MAX_COLUMNS {
                found.push(columns);
            }
        }
    }
    found
}

/// The sorts and groupings of every query in a statement, by plain columns.
fn sorts(root: &Op) -> Vec<Vec<(ColumnRef, bool)>> {
    let mut found = vec![];
    root.walk_deep(&mut |op| {
        let keys: Option<Vec<_>> = match op {
            Op::Sort { keys, .. } => {
                let column = |k: &crate::plan::SortKey| Some((k.expr.as_column()?.clone(), k.desc));
                keys.iter().map(column).collect()
            }
            Op::Aggregate { keys, .. } => {
                let column = |k: &Expr| Some((k.as_column()?.clone(), false));
                keys.iter().map(column).collect()
            }
            _ => None,
        };
        found.extend(keys.filter(|k| !k.is_empty()));
    });
    found
}

fn usable(table: &Table, columns: &Columns) -> bool {
    let found: Option<Vec<&Column>> = columns.iter().map(|(c, _)| table.column(c)).collect();
    let Some(found) = found.filter(|f| !f.is_empty()) else {
        return false;
    };
    // Half of all rows are no fewer to speak of.
    let few_values = |c: &&Column| {
        let kinds = ["tinyint(1)", "bool", "bit", "enum"];
        kinds.iter().any(|k| c.data_type.starts_with(k))
    };
    let length: Option<usize> = found.iter().map(|c| length(&c.data_type)).sum();
    !found.iter().all(few_values)
        && length.is_some_and(|l| l <= MAX_LENGTH)
        && !table
            .indexes
            .iter()
            .any(|i| starts(i, columns) && i.seek.len() == columns.len())
}

/// Characters that a value takes in an index, or `None` if it cannot be in one.
fn length(data_type: &str) -> Option<usize> {
    let long = [
        "text",
        "blob",
        "clob",
        "json",
        "xml",
        "image",
        "(max)",
        "bytea",
        "geometry",
        "geography",
        "point",
        "vector",
        "long raw",
        "[]",
        "tsvector",
        "hstore",
    ];
    if long.iter().any(|t| data_type.contains(t)) {
        return None;
    }
    if !data_type.contains("char") && !data_type.contains("binary") {
        return Some(8);
    }
    let digits = data_type.split_once('(').map(|(_, rest)| rest);
    let digits = digits.and_then(|d| d.split(|c: char| !c.is_ascii_digit()).next());
    digits
        .and_then(|d| d.parse().ok())
        .or(data_type.starts_with("char").then_some(1))
}

/// Whether the parts of an index are the first of `columns`.
fn starts(index: &Index, columns: &Columns) -> bool {
    let same = |(part, (name, desc)): (&IndexPart, &(String, bool))| {
        part.column == *name && part.desc == *desc
    };
    index.method == Method::Ordered
        && index.complete
        && index.predicate.is_none()
        && index.parts.len() <= columns.len()
        && index.parts.iter().zip(columns).all(same)
}

fn label((name, desc): &(String, bool)) -> String {
    format!("{name}{}", if *desc { " desc" } else { "" })
}

fn describe(table: &str, own: &Table, columns: &Columns) -> Suggestion {
    let plain = |i: &&Index| !i.primary && !i.unique && !i.clustered && i.include.is_empty();
    let old = own
        .indexes
        .iter()
        .filter(plain)
        .filter(|i| starts(i, columns));
    Suggestion {
        table: table.to_string(),
        columns: columns.iter().map(label).collect(),
        replaces: old.map(|i| i.name.clone()).collect(),
    }
}

fn index(columns: &Columns, nulls_last: bool) -> Index {
    let part = |(name, desc): &(String, bool)| IndexPart {
        column: name.clone(),
        desc: *desc,
        nulls_first: *desc == nulls_last,
    };
    let seek = |column: &(String, bool)| SeekPart {
        key: column.0.clone(),
        label: label(column),
        pattern: false,
        like: None,
    };
    Index {
        name: "(suggested)".into(),
        primary: false,
        clustered: false,
        unique: false,
        parts: columns.iter().map(part).collect(),
        complete: true,
        method: Method::Ordered,
        predicate: None,
        nulls_distinct: true,
        include: vec![],
        seek: columns.iter().map(seek).collect(),
    }
}
