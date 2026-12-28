//! The structure of one database: tables, keys, indexes and relations.

use crate::catalog::{Catalog, Method, Table};
use crate::diff::TableChange;
use crate::facts::Context;
use crate::plan::*;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

#[derive(Debug, Clone, Serialize)]
pub struct Map {
    pub tables: BTreeMap<String, TableMap>,
    pub relations: Vec<Relationship>,
    /// Definitions of views.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub views: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TableMap {
    pub columns: Vec<ColumnMap>,
    pub primary_key: Vec<String>,
    pub indexes: Vec<IndexMap>,
    pub partitioned: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ColumnMap {
    pub name: String,
    #[serde(rename = "type")]
    pub data_type: String,
    pub nullable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collation: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexMap {
    pub name: String,
    pub parts: Vec<String>,
    pub unique: bool,
    pub visible: bool,
    /// Condition of a partial index.
    #[serde(rename = "where", skip_serializing_if = "Option::is_none")]
    pub predicate: Option<String>,
    #[serde(skip_serializing_if = "Method::is_ordered")]
    pub method: Method,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Relationship {
    pub from: String,
    pub columns: Vec<String>,
    pub to: String,
    pub references: Vec<String>,
    /// Seen in a join only. The schema does not declare it.
    pub inferred: bool,
}

impl Map {
    /// `statements` add the relations that joins suggest.
    pub fn new(catalog: &Catalog, statements: &[Statement]) -> Map {
        let tables = catalog
            .tables()
            .map(|(name, table)| (name.clone(), table_map(table)));
        let mut relations: BTreeSet<Relationship> = BTreeSet::new();
        for (name, table) in catalog.tables() {
            relations.extend(table.foreign_keys.iter().map(|k| Relationship {
                from: name.clone(),
                columns: k.columns.clone(),
                to: k.table.clone(),
                references: k.references.clone(),
                inferred: false,
            }));
        }
        for statement in statements {
            for (a, b) in joins(statement, catalog) {
                let covers = |r: &Relationship, x: &(String, String), y: &(String, String)| {
                    let mut pairs = r.columns.iter().zip(&r.references);
                    r.from == x.0 && r.to == y.0 && pairs.any(|(c, d)| *c == x.1 && *d == y.1)
                };
                if !relations
                    .iter()
                    .any(|r| covers(r, &a, &b) || covers(r, &b, &a))
                {
                    relations.insert(Relationship {
                        from: a.0,
                        columns: vec![a.1],
                        to: b.0,
                        references: vec![b.1],
                        inferred: true,
                    });
                }
            }
        }
        Map {
            tables: tables.collect(),
            views: catalog
                .views
                .iter()
                .map(|(name, view)| (name.clone(), view.text.clone()))
                .collect(),
            relations: relations.into_iter().collect(),
        }
    }

    /// A Mermaid diagram of the whole database.
    pub fn mermaid(&self) -> String {
        let all = self.tables.keys().cloned().collect();
        self.draw(&all, &BTreeMap::new())
    }

    /// `notes` are shown next to a column, keyed by table and column.
    fn draw(&self, shown: &BTreeSet<String>, notes: &BTreeMap<(String, String), &str>) -> String {
        let mut out = String::from("erDiagram\n");
        for (name, table) in self.tables.iter().filter(|(name, _)| shown.contains(*name)) {
            let _ = writeln!(out, "  \"{}\" {{", quoted(name));
            for c in &table.columns {
                let mut keys = vec![];
                if table.primary_key.contains(&c.name) {
                    keys.push("PK");
                }
                let outgoing = |r: &&Relationship| r.from == *name && r.columns.contains(&c.name);
                if self
                    .relations
                    .iter()
                    .filter(|r| !r.inferred)
                    .any(|r| outgoing(&r))
                {
                    keys.push("FK");
                }
                let note = notes.get(&(name.clone(), c.name.clone()));
                let note = note.map(|n| format!(" \"{n}\"")).unwrap_or_default();
                let keys = if keys.is_empty() {
                    String::new()
                } else {
                    format!(" {}", keys.join(", "))
                };
                let _ = writeln!(
                    out,
                    "    {} {}{keys}{note}",
                    word(&c.data_type),
                    word(&c.name)
                );
            }
            out.push_str("  }\n");
        }
        for r in &self.relations {
            if shown.contains(&r.from) && shown.contains(&r.to) {
                let line = if r.inferred { "}o..||" } else { "}o--||" };
                let label = quoted(&r.columns.join(", "));
                let _ = writeln!(
                    out,
                    "  \"{}\" {line} \"{}\" : \"{label}\"",
                    quoted(&r.from),
                    quoted(&r.to)
                );
            }
        }
        out
    }
}

/// A Mermaid diagram of the changed tables and the tables related to them.
/// Empty if nothing changed.
pub fn mermaid_changes(before: &Map, after: &Map, changes: &[TableChange]) -> String {
    let changed: BTreeSet<&String> = changes.iter().map(|c| &c.table).collect();
    if changed.is_empty() {
        return String::new();
    }
    // Draw both sides together, so that what was dropped stays visible.
    let mut merged = after.clone();
    let mut notes = BTreeMap::new();
    for (name, old) in &before.tables {
        let Some(new) = merged.tables.get_mut(name) else {
            for c in &old.columns {
                notes.insert((name.clone(), c.name.clone()), "dropped");
            }
            merged.tables.insert(name.clone(), old.clone());
            continue;
        };
        for c in &old.columns {
            match new.columns.iter().find(|n| n.name == c.name) {
                None => {
                    notes.insert((name.clone(), c.name.clone()), "dropped");
                    new.columns.push(c.clone());
                }
                Some(n)
                    if (&n.data_type, n.nullable, &n.collation)
                        != (&c.data_type, c.nullable, &c.collation) =>
                {
                    notes.insert((name.clone(), c.name.clone()), "changed");
                }
                Some(_) => {}
            }
        }
    }
    for (name, new) in &after.tables {
        let old = before.tables.get(name);
        for c in &new.columns {
            if old.is_none_or(|t| t.columns.iter().all(|o| o.name != c.name)) {
                notes.insert((name.clone(), c.name.clone()), "added");
            }
        }
    }
    let gone = before
        .relations
        .iter()
        .filter(|r| !after.relations.contains(r))
        .cloned();
    merged.relations.extend(gone);

    let mut shown: BTreeSet<String> = changed.iter().map(|c| c.to_string()).collect();
    for r in &merged.relations {
        if changed.contains(&r.from) || changed.contains(&r.to) {
            shown.extend([r.from.clone(), r.to.clone()]);
        }
    }
    merged.draw(&shown, &notes)
}

fn table_map(table: &Table) -> TableMap {
    let index = |i: &crate::catalog::Index, visible| IndexMap {
        name: i.name.clone(),
        parts: i.seek.iter().map(|p| p.label.clone()).collect(),
        unique: i.unique,
        visible,
        predicate: i.predicate.as_ref().map(crate::print::key),
        method: i.method,
    };
    let secondary = table.indexes.iter().filter(|i| !i.primary);
    TableMap {
        columns: table
            .columns
            .iter()
            .map(|c| ColumnMap {
                name: c.name.clone(),
                data_type: c.data_type.clone(),
                nullable: c.nullable,
                collation: c.collation().map(String::from),
            })
            .collect(),
        primary_key: table
            .primary()
            .map(|p| p.seek.iter().map(|s| s.label.clone()).collect())
            .unwrap_or_default(),
        indexes: secondary
            .map(|i| index(i, true))
            .chain(table.invisible.iter().map(|i| index(i, false)))
            .collect(),
        partitioned: table.partitioned,
    }
}

/// Column pairs that a statement joins on, pointing at the side that is a
/// unique key. Each end is a table and a column.
fn joins(statement: &Statement, catalog: &Catalog) -> Vec<((String, String), (String, String))> {
    let cx = Context {
        catalog,
        relations: &statement.relations,
    };
    let is_key = |c: &ColumnRef| {
        let indexes = cx.table(c.rel).into_iter().flat_map(|t| &t.indexes);
        let mut unique = indexes.filter(|i| i.unique && i.complete);
        unique.any(|i| i.parts.len() == 1 && i.parts[0].column == c.name)
    };
    let end = |c: &ColumnRef| {
        cx.table(c.rel)?;
        Some((statement.relations[c.rel.0].table.clone()?, c.name.clone()))
    };
    let mut found = vec![];
    let mut blocks = vec![&statement.root];
    while let Some(block) = blocks.pop() {
        block.walk(&mut |op| {
            blocks.extend(op.derived());
            for expr in op.exprs() {
                expr.walk_deep(&mut |e| {
                    let Expr::Compare {
                        op: CompareOp::Eq,
                        left,
                        right,
                    } = e
                    else {
                        return;
                    };
                    let (Some(l), Some(r)) = (left.as_column(), right.as_column()) else {
                        return;
                    };
                    if l.rel == r.rel || is_key(l) == is_key(r) {
                        return;
                    }
                    let (from, to) = if is_key(r) { (l, r) } else { (r, l) };
                    found.extend(end(from).zip(end(to)));
                });
            }
        });
    }
    found
}

/// Mermaid accepts few characters in types and column names.
fn word(text: &str) -> String {
    let word: String = text
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || "()[]_-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    if word.starts_with(|c: char| c.is_alphabetic()) {
        word
    } else {
        format!("c_{word}")
    }
}

fn quoted(text: &str) -> String {
    text.replace('"', "'")
}
