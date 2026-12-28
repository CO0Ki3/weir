//! Compares what two versions of a schema mean for the same queries.

use crate::access::{self, Block, Path};
use crate::analyze::{Diagnostic, Severity, analyze, full_scan};
use crate::catalog::{Catalog, Index, SeekPart, Table};
use crate::facts::Context;
use crate::plan::{RelId, Statement};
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

type Side<'a> = (&'a Statement, &'a Catalog);

/// Problems that a schema change can add without making the query slower.
const ADVICE: &[&str] = &["redundant-aggregate", "outer-join-nullified"];

/// `before` and `after` are the same query lowered against each schema. Lowering
/// numbers relations in the order of the text, so their ids match.
pub fn compare(before: Side, after: Side) -> Change {
    let old = analyze(before.0, before.1);
    let new = analyze(after.0, after.1);
    let (old_blocks, new_blocks) = (blocks(before), blocks(after));
    let mut worse = new_scans(&new_blocks, &old_blocks, after.0);
    let mut better = new_scans(&old_blocks, &new_blocks, before.0);
    worse.extend(missing_from(&new, &old));
    better.extend(missing_from(&old, &new));
    worse.extend(lost_paths(&old_blocks, &new_blocks, before.0));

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

fn blocks((statement, catalog): Side) -> Vec<Block> {
    let relations = &statement.relations;
    access::of_statement(statement, &Context { catalog, relations })
}

/// Problems that occur more often in `a` than in `b`. Notes are left out of the
/// comparison: they explain a problem, so different notes do not make a new one.
fn missing_from(a: &[Diagnostic], b: &[Diagnostic]) -> Vec<Diagnostic> {
    let same = |x: &Diagnostic, y: &Diagnostic| {
        x.code == y.code && x.severity == y.severity && x.message == y.message
    };
    a.iter()
        .enumerate()
        .filter(|(_, d)| d.severity != Severity::Info && d.code != "full-scan")
        .filter(|(_, d)| !ADVICE.contains(&d.code))
        .filter(|(i, d)| {
            let earlier = a[..*i].iter().filter(|o| same(o, d)).count();
            earlier >= b.iter().filter(|o| same(o, d)).count()
        })
        .map(|(_, d)| d.clone())
        .collect()
}

/// Full scans in `a` of tables that `b` does not have to scan. More tables to
/// choose from is not a new scan, so any overlap counts as the same one.
fn new_scans(a: &[Block], b: &[Block], statement: &Statement) -> Vec<Diagnostic> {
    a.iter()
        .flat_map(|block| &block.scans)
        .filter(|scan| {
            let old = b.iter().flat_map(|block| &block.scans);
            scan.avoidable && old.into_iter().all(|o| o.rels.is_disjoint(&scan.rels))
        })
        .map(|scan| full_scan(scan, &statement.relations))
        .collect()
}

/// Index seeks the old schema allowed and the new one does not. Row counts
/// would tell whether MySQL used them; without any, losing one is a risk.
fn lost_paths(before: &[Block], after: &[Block], statement: &Statement) -> Vec<Diagnostic> {
    let scanned = |blocks: &[Block], rel: RelId| {
        let mut scans = blocks.iter().flat_map(|b| &b.scans);
        scans.any(|s| s.rels == BTreeSet::from([rel]))
    };
    let mut found = vec![];
    for old in before.iter().flat_map(|b| &b.tables) {
        // Without a counterpart the new query was not understood, and that is
        // reported. A new full scan is reported as well.
        let mut tables = after.iter().flat_map(|b| &b.tables);
        let Some(now) = tables.find(|a| a.rel == old.rel) else {
            continue;
        };
        if scanned(after, old.rel) && !scanned(before, old.rel) {
            continue;
        }
        let lost: Vec<&Path> = old
            .paths
            .iter()
            .filter(|p| !now.paths.iter().any(|n| n.covers(p)))
            .collect();
        let name = &statement.relations[old.rel.0].name;
        let list = |p: &Path| format!("({})", p.columns.join(", "));
        let mut shown: Vec<&Path> = vec![];
        for path in &lost {
            // One dropped index can take several paths with it. Show the longest.
            let longer = lost.iter().any(|q| {
                q.columns.len() > path.columns.len() && q.columns.starts_with(&path.columns)
            });
            if longer || shown.iter().any(|s| s.columns == path.columns) {
                continue;
            }
            shown.push(path);
            let mut left: Vec<String> = now.paths.iter().map(list).collect();
            left.sort();
            left.dedup();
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

fn shape(index: &Index) -> (bool, &[SeekPart]) {
    (index.unique, &index.seek)
}

fn describe(index: &Index) -> String {
    let parts: Vec<&str> = index.seek.iter().map(|p| p.label.as_str()).collect();
    format!("{} ({})", index.name, parts.join(", "))
}
