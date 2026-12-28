//! Queries of the version in production that fail once the schema has changed.
//! That version keeps running while the new one is rolled out, so what it sends
//! has to work with both schemas.

use crate::analyze::{Diagnostic, Severity, analyze};
use crate::catalog::Catalog;
use crate::diff::Side;
use crate::ignore::Ignores;
use crate::lower::view_columns;
use crate::plan::{Expr, Statement};
use std::collections::BTreeSet;

pub const CODE: &str = "breaks-running-version";

/// Problems for which the database rejects a statement.
const REJECTED: &[&str] = &[
    "generated-column",
    "missing-index",
    "missing-value",
    "read-only-view",
    "type-mismatch",
];

/// Why a query that works with the old schema fails with the new one. `before`
/// and `after` are the same text, lowered against each of them.
pub fn breaks(before: Side, after: Side, ignores: &Ignores) -> Vec<Diagnostic> {
    let old = analyze(before.0, before.1);
    let fresh = analyze(after.0, after.1).into_iter().filter(|d| {
        let same = |o: &Diagnostic| o.code == d.code && o.message == d.message;
        !old.iter().any(same)
    });
    let (rejected, others): (Vec<_>, Vec<_>) = fresh.partition(|d| REJECTED.contains(&d.code));
    let unclear: Vec<_> = others
        .into_iter()
        .filter(|d| d.code == "not-understood")
        .collect();
    let mut found = vec![];
    if !unclear.is_empty() {
        found = gone(before.0, before.1, after.1);
        if found.is_empty() {
            found.extend(
                unclear
                    .iter()
                    .filter_map(|d| unresolved(d, before.0, after.1)),
            );
        }
    }
    found.extend(rejected.into_iter().map(|d| {
        let note = match d.code {
            "missing-value" => {
                "give the column a default, or allow NULL, until no running version leaves it out"
            }
            "generated-column" => {
                "stop writing the column first, and generate it in a later release"
            }
            _ => LATER,
        };
        problem(d.message, d.tables, note)
    }));
    ignores.mark(before.0, &mut found);
    found
}

const LATER: &str = "make this change in a later release, once no running version depends on it";

fn problem(message: String, tables: BTreeSet<String>, note: &str) -> Diagnostic {
    Diagnostic {
        severity: Severity::Warning,
        code: CODE,
        message,
        notes: vec![note.into()],
        tables,
        ignored: None,
        suggestion: None,
    }
}

/// Tables, views and columns that a statement names and that only `before` has.
fn gone(statement: &Statement, before: &Catalog, after: &Catalog) -> Vec<Diagnostic> {
    // `*` and views bring names that the text does not have.
    let text: BTreeSet<&str> = statement.fingerprint.split(' ').collect();
    let has = |catalog: &Catalog, name: &str| {
        catalog.table(name).is_some() || catalog.views.contains_key(name)
    };
    let relations = &statement.relations;
    let read = relations.iter().filter_map(|r| r.table.as_ref());
    let written = statement.write.iter().flat_map(|w| &w.tables);
    let tables: BTreeSet<&String> = read.chain(written).chain(&statement.views).collect();
    let lost = |t: &&&String| has(before, t) && !has(after, t) && text.contains(t.as_str());
    let mut found: Vec<Diagnostic> = tables
        .iter()
        .filter(lost)
        .map(|t| {
            let kind = match before.table(t) {
                Some(_) => "table",
                None => "view",
            };
            let message = format!("{kind} `{t}` is gone");
            problem(message, BTreeSet::from([t.to_string()]), LATER)
        })
        .collect();

    let mut columns = BTreeSet::new();
    let mut note = |e: &Expr| {
        if let Expr::Column(c) = e
            && let Some(table) = &relations[c.rel.0].table
        {
            columns.insert((table.clone(), c.name.clone()));
        }
    };
    statement.root.walk_deep(&mut |op| {
        op.exprs().into_iter().for_each(|e| e.walk(&mut note));
    });
    for column in statement.write.iter().flat_map(|w| &w.columns) {
        column.walk(&mut note);
    }
    for (table, name) in columns {
        let had = before.table(&table).and_then(|t| t.column(&name));
        let has = after.table(&table).map(|t| t.column(&name).is_some());
        if had.is_some() && has == Some(false) && text.contains(name.as_str()) {
            let message = format!("column `{table}.{name}` is gone");
            found.push(problem(message, BTreeSet::from([table]), LATER));
        }
    }
    found
}

/// A name that means nothing any more, such as a column of a view, or that has
/// become ambiguous because another table got a column of that name.
fn unresolved(found: &Diagnostic, statement: &Statement, after: &Catalog) -> Option<Diagnostic> {
    let (reason, name) = found.message.split_once(": ")?;
    let read = statement.relations.iter().filter_map(|r| r.table.as_ref());
    let written = statement.write.iter().flat_map(|w| &w.tables);
    let used: BTreeSet<&String> = read.chain(written).chain(&statement.views).collect();
    let views: Vec<&String> = used
        .into_iter()
        .filter(|t| after.views.contains_key(*t))
        .collect();
    let message = match reason {
        "ambiguous column" => format!("column {name} is ambiguous, since another table has it now"),
        "cannot resolve column" | "column is not in the schema" => {
            // A table can have become a view that offers the same columns. If one is
            // not understood, nothing is known about what it offers.
            let plain = name.trim_matches('`').rsplit('.').next()?.to_lowercase();
            let columns: Option<Vec<Vec<String>>> =
                views.iter().map(|v| view_columns(v, after)).collect();
            let columns = columns.filter(|c| !c.is_empty())?;
            if columns
                .iter()
                .flatten()
                .any(|c| *c == plain || c.is_empty())
            {
                return None;
            }
            format!("column {name} is gone")
        }
        _ => return None,
    };
    let tables = statement.tables().into_iter().flatten().collect();
    Some(problem(message, tables, LATER))
}
