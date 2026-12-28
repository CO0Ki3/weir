//! Compares what two versions of a schema mean for the same queries.

use crate::access::{self, Path};
use crate::analyze::{Diagnostic, Severity, analyze};
use crate::catalog::{Catalog, Index, Table};
use crate::facts::Context;
use crate::plan::Statement;
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Debug, Clone, Serialize)]
pub struct Change {
    /// Problems that only the new schema has.
    pub worse: Vec<Diagnostic>,
    /// Problems that only the old schema had.
    pub better: Vec<Diagnostic>,
    /// Schema changes to the tables this statement reads.
    pub schema: Vec<String>,
}

/// `before` and `after` are the same query lowered against each schema. Lowering
/// numbers relations in the order of the text, so their ids match.
pub fn compare(before: (&Statement, &Catalog), after: (&Statement, &Catalog)) -> Change {
    let old = analyze(before.0, before.1);
    let new = analyze(after.0, after.1);
    let mut worse = missing_from(&new, &old);
    let better = missing_from(&old, &new);
    worse.extend(lost_paths(before, after));

    let tables: BTreeSet<&String> = before
        .0
        .relations
        .iter()
        .filter_map(|r| r.table.as_ref())
        .collect();
    let schema = tables
        .into_iter()
        .flat_map(|t| table_changes(t, before.1, after.1))
        .collect();
    Change {
        worse,
        better,
        schema,
    }
}

/// Problems in `a` without a match in `b`. Notes are left out of the comparison:
/// they explain a problem, so different notes do not make a new one.
fn missing_from(a: &[Diagnostic], b: &[Diagnostic]) -> Vec<Diagnostic> {
    a.iter()
        .filter(|d| d.severity != Severity::Info)
        .filter(|d| {
            !b.iter()
                .any(|o| o.code == d.code && o.severity == d.severity && o.message == d.message)
        })
        .cloned()
        .collect()
}

/// Index seeks the old schema allowed and the new one does not. Row counts
/// would tell whether MySQL used them; without any, losing one is a risk.
fn lost_paths(before: (&Statement, &Catalog), after: (&Statement, &Catalog)) -> Vec<Diagnostic> {
    let access = |(statement, catalog): (&Statement, &Catalog)| {
        access::of_statement(
            statement,
            &Context {
                catalog,
                relations: &statement.relations,
            },
        )
    };
    let new = access(after);
    let mut found = vec![];
    for old in access(before).into_iter().flat_map(|b| b.tables) {
        // Nothing to compare with if the new plan was not understood, and a
        // full scan is reported on its own.
        let Some(block) = new
            .iter()
            .find(|b| b.tables.iter().any(|a| a.rel == old.rel))
        else {
            continue;
        };
        let Some(now) = block.tables.iter().find(|a| a.rel == old.rel) else {
            continue;
        };
        if block.scans.iter().any(|s| s.rels.contains(&old.rel))
            || now.paths.iter().any(|p| p.point)
        {
            continue;
        }
        let covered = |path: &Path| {
            now.paths.iter().any(|p| {
                path.columns.iter().all(|c| p.columns.contains(c)) && (p.point || !path.point)
            })
        };
        let mut lost: Vec<&Path> = old.paths.iter().filter(|p| !covered(p)).collect();
        let all = lost.clone();
        lost.retain(|p| {
            !all.iter()
                .any(|q| q.columns.len() > p.columns.len() && q.columns.starts_with(&p.columns))
        });
        for path in lost {
            let name = &before.0.relations[old.rel.0].name;
            let list = |p: &Path| format!("({})", p.columns.join(", "));
            let left: Vec<String> = now.paths.iter().map(list).collect();
            let note = if left.is_empty() {
                "no index narrows it now".to_string()
            } else {
                format!("what is left: {}", left.join(", "))
            };
            found.push(Diagnostic {
                severity: Severity::Warning,
                code: "index-lost",
                message: format!("`{name}` can no longer be narrowed by {}", list(path)),
                notes: vec![note],
            });
        }
    }
    found
}

fn table_changes(name: &str, before: &Catalog, after: &Catalog) -> Vec<String> {
    let (old, new) = match (before.table(name), after.table(name)) {
        (Some(old), Some(new)) => (old, new),
        (Some(_), None) => return vec![format!("table {name} was dropped")],
        (None, Some(_)) => return vec![format!("table {name} was added")],
        (None, None) => return vec![],
    };
    let mut changes = vec![];
    for c in &old.columns {
        match new.column(&c.name) {
            None => changes.push(format!("column {name}.{} was dropped", c.name)),
            Some(n) if n.class != c.class => changes.push(format!(
                "column {name}.{} changed type or collation",
                c.name
            )),
            Some(n) if n.nullable != c.nullable => {
                let now = if n.nullable { "nullable" } else { "NOT NULL" };
                changes.push(format!("column {name}.{} is now {now}", c.name))
            }
            Some(_) => {}
        }
    }
    let gone = |a: &Table, b: &Table, what: &str| -> Vec<String> {
        // Matched by content, so a renamed index is no change.
        a.indexes
            .iter()
            .filter(|i| !b.indexes.iter().any(|j| shape(i) == shape(j)))
            .map(|i| format!("index {name}.{} was {what}", describe(i)))
            .collect()
    };
    changes.extend(gone(old, new, "dropped"));
    changes.extend(gone(new, old, "added"));
    changes
}

fn shape(index: &Index) -> (bool, bool, Vec<(&str, bool)>) {
    let parts = index
        .parts
        .iter()
        .map(|p| (p.column.as_str(), p.desc))
        .collect();
    (index.unique, index.complete, parts)
}

fn describe(index: &Index) -> String {
    let parts: Vec<String> = index
        .parts
        .iter()
        .map(|p| format!("{}{}", p.column, if p.desc { " desc" } else { "" }))
        .collect();
    format!("{} ({})", index.name, parts.join(", "))
}
