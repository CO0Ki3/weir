//! Compares what two versions of a schema mean for the same queries.

use crate::access::{self, Access, Block, Path, Scan};
use crate::analyze::{Diagnostic, REPEATED, Severity, analyze, full_scan};
use crate::catalog::{Catalog, Index, Table, View};
use crate::facts::Context;
use crate::ignore::Ignores;
use crate::plan::{RelId, Statement};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Debug, Clone, Serialize)]
pub struct Change {
    /// Problems that only the new schema has.
    pub worse: Vec<Diagnostic>,
    /// Problems that only the old schema had.
    pub better: Vec<Diagnostic>,
    /// Problems that would be in `worse` if they were not ignored.
    pub ignored: Vec<Diagnostic>,
    /// Schema changes to the tables this statement reads.
    pub schema: Vec<String>,
}

/// How often a query runs depends on the tests as well, so it alone fails nothing.
const REPEATS: &str = "repeated-query";

impl Change {
    /// Whether the query itself got worse, and does not only run more often.
    pub fn is_worse(&self) -> bool {
        self.worse.iter().any(|d| d.code != REPEATS)
    }

    fn new(
        worse: Vec<Diagnostic>,
        mut better: Vec<Diagnostic>,
        schema: Vec<String>,
        ignores: &Ignores,
        (before, after): (Side, Side),
    ) -> Change {
        let mut worse = worse;
        ignores.mark(after.0, &mut worse);
        ignores.mark(before.0, &mut better);
        better.retain(|d| d.ignored.is_none());
        let (ignored, worse) = worse.into_iter().partition(|d| d.ignored.is_some());
        Change {
            worse,
            better,
            ignored,
            schema,
        }
    }
}

/// What happened to one table, in words.
#[derive(Debug, Clone, Serialize)]
pub struct TableChange {
    pub table: String,
    pub changes: Vec<String>,
}

/// Every table that differs, whether or not a query reads it.
pub fn schema_changes(before: &Catalog, after: &Catalog) -> Vec<TableChange> {
    let names: BTreeSet<&String> = before
        .tables()
        .chain(after.tables())
        .map(|(n, _)| n)
        .collect();
    let changes = names.into_iter().map(|name| TableChange {
        table: name.clone(),
        changes: table_changes(name, before, after),
    });
    let views: BTreeSet<&String> = before.views.keys().chain(after.views.keys()).collect();
    let views = views.into_iter().map(|name| TableChange {
        table: name.clone(),
        changes: view_changes(name, before, after).into_iter().collect(),
    });
    let changes = changes.chain(views);
    changes.filter(|c| !c.changes.is_empty()).collect()
}

pub type Side<'a> = (&'a Statement, &'a Catalog);

/// Problems that a schema change can add without making the query slower.
const ADVICE: &[&str] = &["redundant-aggregate", "outer-join-nullified"];

fn view_changes(name: &str, before: &Catalog, after: &Catalog) -> Option<String> {
    let what = match (before.views.get(name), after.views.get(name)) {
        (Some(old), Some(new)) if old.stored != new.stored => return None,
        (Some(old), Some(new)) => {
            let columns = |v: &View| {
                v.columns
                    .iter()
                    .map(|c| c.value.clone())
                    .collect::<Vec<_>>()
            };
            let same = old.text == new.text
                && columns(old) == columns(new)
                && old.separate == new.separate;
            (!same).then_some("changed")?
        }
        // Stored ones are listed among the tables.
        (Some(v), None) => (!v.stored).then_some("dropped")?,
        (None, Some(v)) => (!v.stored).then_some("added")?,
        (None, None) => return None,
    };
    Some(format!("view {name} was {what}"))
}

/// `before` and `after` are the same query lowered against each schema. Lowering
/// numbers relations in the order of the text, so their ids match.
pub fn compare(before: Side, after: Side, ignores: &Ignores) -> Change {
    let views: BTreeSet<&String> = before.0.views.iter().chain(&after.0.views).collect();
    let views = views.into_iter();
    let views: Vec<String> = views
        .filter_map(|v| view_changes(v, before.1, after.1))
        .collect();
    // Another definition brings other relations.
    let tables = |s: &Statement| {
        let tables = s.relations.iter().map(|r| r.table.clone());
        tables.collect::<Vec<_>>()
    };
    if !views.is_empty() || tables(before.0) != tables(after.0) {
        return compare_by_table(before, after, views, ignores);
    }
    let old = marked(before, ignores);
    let new = marked(after, ignores);
    let (old_blocks, new_blocks) = (blocks(before), blocks(after));
    let mut worse = new_scans(
        (&new_blocks, after),
        (&old_blocks, before),
        ignores,
        &excuses,
    );
    let mut better = new_scans(
        (&old_blocks, before),
        (&new_blocks, after),
        ignores,
        &remains,
    );
    let plain = |d: &Diagnostic| d.message.clone();
    worse.extend(missing_from(&new, &old, &plain, &plain, &excuses));
    better.extend(missing_from(&old, &new, &plain, &plain, &remains));
    worse.extend(more_runs(&new, before.0, after.0));
    better.extend(no_more_runs(&old, after.0));
    worse.extend(lost_paths(&old_blocks, &new_blocks, before.0, &Some));

    let read = before.0.relations.iter().filter_map(|r| r.table.as_ref());
    let written = before.0.write.iter().flat_map(|w| &w.tables);
    let tables: BTreeSet<&String> = read.chain(written).collect();
    let schema = tables
        .into_iter()
        .flat_map(|t| table_changes(t, before.1, after.1))
        .chain(views)
        .collect();
    Change::new(worse, better, schema, ignores, (before, after))
}

/// Compares a query whose relations differ, because a view it reads changed.
/// They are told apart by their tables, as aliases and order say nothing.
fn compare_by_table(before: Side, after: Side, views: Vec<String>, ignores: &Ignores) -> Change {
    let table = |s: &Statement, rel: RelId| {
        let r = &s.relations[rel.0];
        r.table.clone().unwrap_or_else(|| r.name.clone())
    };
    let (old, new) = (marked(before, ignores), marked(after, ignores));
    let (old_blocks, new_blocks) = (blocks(before), blocks(after));
    let old_text = |d: &Diagnostic| with_tables(&d.message, before.0);
    let new_text = |d: &Diagnostic| with_tables(&d.message, after.0);

    let scans = |a: &[Block], b: &[Block], x: Side, y: Side| -> Vec<Diagnostic> {
        let names = |scan: &Scan, s: &Statement| -> BTreeSet<String> {
            scan.rels.iter().map(|r| table(s, *r)).collect()
        };
        let known = b.iter().flat_map(|b| &b.scans).filter(|s| s.avoidable);
        let known = known.map(|s| (names(s, y.0), marked_scan(s, y, ignores)));
        let mut known: Vec<_> = known.collect();
        let scans = a.iter().flat_map(|b| &b.scans).filter(|s| s.avoidable);
        let scans = scans.map(|s| (names(s, x.0), marked_scan(s, x, ignores)));
        let fresh = scans.filter(|(own, d)| {
            let same = known
                .iter()
                .position(|(k, o)| !k.is_disjoint(own) && excuses(o, d));
            same.map(|i| known.remove(i)).is_none()
        });
        fresh.map(|(_, d)| d).collect()
    };
    let mut worse = scans(&new_blocks, &old_blocks, after, before);
    let mut better = scans(&old_blocks, &new_blocks, before, after);
    worse.extend(missing_from(&new, &old, &new_text, &old_text, &excuses));
    better.extend(missing_from(&old, &new, &old_text, &new_text, &remains));

    // Each old relation goes with the new one that keeps most of its paths.
    let mut left: Vec<&Access> = new_blocks.iter().flat_map(|b| &b.tables).collect();
    let mut pairs = BTreeMap::new();
    for old in old_blocks.iter().flat_map(|b| &b.tables) {
        let lost = |now: &Access| {
            let missing = |a: &Access, b: &Access| {
                let covered = |p: &&Path| b.paths.iter().any(|n| n.covers(p));
                a.paths.iter().filter(|p| !covered(p)).count()
            };
            // Something gained tells two relations apart as well.
            (missing(old, now), missing(now, old))
        };
        let same = left.iter().enumerate();
        let same = same.filter(|(_, now)| table(after.0, now.rel) == table(before.0, old.rel));
        if let Some((i, _)) = same.min_by_key(|(_, now)| lost(now)) {
            pairs.insert(old.rel, left.remove(i).rel);
        }
    }
    let pair = |rel: RelId| pairs.get(&rel).copied();
    worse.extend(more_runs(&new, before.0, after.0));
    better.extend(no_more_runs(&old, after.0));
    worse.extend(lost_paths(&old_blocks, &new_blocks, before.0, &pair));

    let names = before.0.relations.iter().chain(&after.0.relations);
    let names: BTreeSet<&String> = names.filter_map(|r| r.table.as_ref()).collect();
    let tables = names.into_iter();
    let schema = tables.flat_map(|t| table_changes(t, before.1, after.1));
    let schema = schema.chain(views).collect();
    Change::new(worse, better, schema, ignores, (before, after))
}

/// A message with the tables in place of their aliases.
fn with_tables(message: &str, statement: &Statement) -> String {
    let part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '#');
    let named = |word: &str| {
        let mut same = statement.relations.iter().filter(|r| r.name == word);
        same.next().and_then(|r| r.table.clone())
    };
    let mut out = String::new();
    let mut word = String::new();
    for c in message.chars().chain(['\n']) {
        if part(c) {
            word.push(c);
            continue;
        }
        out.push_str(&named(&word).unwrap_or_else(|| word.clone()));
        word.clear();
        out.push(c);
    }
    out
}

/// Which old query each new query is compared with.
pub enum Match<'a> {
    /// The same query up to its values.
    Same(&'a Statement),
    /// Another query under the same name.
    Renewed(&'a Statement),
    Added,
}

/// The queries of the old side, to look up.
pub struct Queries<'a> {
    by_text: HashMap<&'a str, Vec<&'a Statement>>,
    by_name: HashMap<&'a str, &'a Statement>,
}

impl<'a> Queries<'a> {
    pub fn new(old: &'a [Statement]) -> Queries<'a> {
        let mut found = Queries {
            by_text: HashMap::new(),
            by_name: HashMap::new(),
        };
        for o in old {
            found.by_text.entry(&o.fingerprint).or_default().push(o);
            if let Some(name) = &o.name {
                found.by_name.entry(name).or_insert(o);
            }
        }
        found
    }

    pub fn find(&self, new: &Statement) -> Match<'a> {
        let same = self.by_text.get(new.fingerprint.as_str());
        // The same text can come with several types of parameters and names.
        let closeness = |o: &&&Statement| (o.params != new.params, o.name != new.name);
        if let Some(same) = same.and_then(|s| s.iter().min_by_key(closeness)) {
            return Match::Same(same);
        }
        let name = new.name.as_deref();
        let named = name.and_then(|n| self.by_name.get(n));
        named.map_or(Match::Added, |o| Match::Renewed(o))
    }
}

/// Problems of a rewritten query that its old version did not have. Tables and
/// aliases may differ, so only the kind of problem is compared.
pub fn compare_rewritten(before: Side, after: Side, ignores: &Ignores) -> Change {
    let (old, new) = (problems(before, ignores), problems(after, ignores));
    let without = |a: &[Diagnostic], b: &[Diagnostic], counts: Counts| -> Vec<Diagnostic> {
        a.iter()
            .filter(|d| !b.iter().any(|o| o.code == d.code && counts(o, d)))
            .cloned()
            .collect()
    };
    let (mut worse, mut better) = (without(&new, &old, &excuses), without(&old, &new, &remains));
    worse.retain(|d| d.code != REPEATS);
    better.retain(|d| d.code != REPEATS);
    worse.extend(more_runs(&new, before.0, after.0));
    better.extend(no_more_runs(&old, after.0));
    Change::new(worse, better, vec![], ignores, (before, after))
}

/// Whether the first problem, from one side, stands for the second from the other.
type Counts<'a> = &'a dyn Fn(&Diagnostic, &Diagnostic) -> bool;

/// A problem that did not matter says nothing about one that does.
fn excuses(known: &Diagnostic, problem: &Diagnostic) -> bool {
    known.ignored.is_none() || problem.ignored.is_some()
}

/// Ignoring a problem does not fix it.
fn remains(now: &Diagnostic, problem: &Diagnostic) -> bool {
    excuses(now, problem) || now.tables == problem.tables
}

fn marked_scan(scan: &Scan, (statement, catalog): Side, ignores: &Ignores) -> Diagnostic {
    let mut found = [full_scan(scan, statement, catalog.rules)];
    ignores.mark(statement, &mut found);
    let [found] = found;
    found
}

fn marked((statement, catalog): Side, ignores: &Ignores) -> Vec<Diagnostic> {
    let mut found = analyze(statement, catalog);
    ignores.mark(statement, &mut found);
    found
}

/// What a query without an old version is reported for, ignored or not.
pub fn problems(side: Side, ignores: &Ignores) -> Vec<Diagnostic> {
    let mut found = marked(side, ignores);
    found.retain(|d| d.severity != Severity::Info && !ADVICE.contains(&d.code));
    found
}

fn blocks((statement, catalog): Side) -> Vec<Block> {
    let relations = &statement.relations;
    access::of_statement(statement, &Context { catalog, relations })
}

/// Problems that occur more often in `a` than in `b`. Notes are left out of the
/// comparison: they explain a problem, so different notes do not make a new one.
///
/// `text_a` and `text_b` give the messages in a form that can be compared.
fn missing_from(
    a: &[Diagnostic],
    b: &[Diagnostic],
    text_a: &dyn Fn(&Diagnostic) -> String,
    text_b: &dyn Fn(&Diagnostic) -> String,
    counts: Counts,
) -> Vec<Diagnostic> {
    let key = |d: &Diagnostic, text: &dyn Fn(&Diagnostic) -> String| (d.code, d.severity, text(d));
    a.iter()
        .enumerate()
        .filter(|(_, d)| d.severity != Severity::Info)
        .filter(|(_, d)| !["full-scan", REPEATS].contains(&d.code))
        .filter(|(_, d)| !ADVICE.contains(&d.code))
        .filter(|(i, d)| {
            let own = key(d, text_a);
            let earlier = a[..*i].iter().filter(|o| counts(o, d));
            let earlier = earlier.filter(|o| key(o, text_a) == own).count();
            let known = b.iter().filter(|o| counts(o, d));
            earlier >= known.filter(|o| key(o, text_b) == own).count()
        })
        .map(|(_, d)| d.clone())
        .collect()
}

/// Full scans in `a` of tables that `b` does not have to scan. More tables to
/// choose from is not a new scan, so any overlap counts as the same one.
fn new_scans(
    (a, own): (&[Block], Side),
    (b, other): (&[Block], Side),
    ignores: &Ignores,
    counts: Counts,
) -> Vec<Diagnostic> {
    let old = b.iter().flat_map(|block| &block.scans);
    let old: Vec<_> = old.map(|s| (s, marked_scan(s, other, ignores))).collect();
    let scans = a.iter().flat_map(|block| &block.scans);
    scans
        .filter(|s| s.avoidable)
        .map(|s| (s, marked_scan(s, own, ignores)))
        .filter(|(s, d)| {
            let mut same = old.iter().filter(|(o, _)| !o.rels.is_disjoint(&s.rels));
            !same.any(|(_, o)| counts(o, d))
        })
        .map(|(_, d)| d)
        .collect()
}

/// The repetition in `found` if there is clearly more of it than in `before`. How
/// often a query runs can vary a little with the order of tests.
fn more_runs(found: &[Diagnostic], before: &Statement, after: &Statement) -> Vec<Diagnostic> {
    let count = |s: &Statement| s.runs.map_or(1, |r| r.count);
    let (old, new) = (count(before), count(after));
    let mut found: Vec<Diagnostic> = found.to_vec();
    found.retain(|d| d.code == REPEATS && d.severity != Severity::Info && new >= 2 * old);
    for d in &mut found {
        d.notes.push(format!("it was {old} before"));
    }
    found
}

/// The repetition in `found` if there is none any more.
fn no_more_runs(found: &[Diagnostic], after: &Statement) -> Vec<Diagnostic> {
    let few = after.runs.is_none_or(|r| r.count < REPEATED);
    let found = found.iter().filter(|d| d.code == REPEATS && few);
    let found = found.filter(|d| d.severity != Severity::Info);
    found.cloned().collect()
}

/// Index seeks the old schema allowed and the new one does not. Row counts
/// would tell whether MySQL used them; without any, losing one is a risk.
///
/// `pair` gives the new relation that an old one became.
fn lost_paths(
    before: &[Block],
    after: &[Block],
    statement: &Statement,
    pair: &dyn Fn(RelId) -> Option<RelId>,
) -> Vec<Diagnostic> {
    let scanned = |blocks: &[Block], rel: RelId| {
        let mut scans = blocks.iter().flat_map(|b| &b.scans);
        scans.any(|s| s.rels == BTreeSet::from([rel]))
    };
    let mut found = vec![];
    for old in before.iter().flat_map(|b| &b.tables) {
        // Without a counterpart the new query was not understood, and that is
        // reported. A new full scan is reported as well.
        let mut tables = after.iter().flat_map(|b| &b.tables);
        let Some(now) = tables.find(|a| Some(a.rel) == pair(old.rel)) else {
            continue;
        };
        if scanned(after, now.rel) && !scanned(before, old.rel) {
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
                tables: statement.relations[old.rel.0]
                    .table
                    .iter()
                    .cloned()
                    .collect(),
                ignored: None,
                suggestion: None,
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
            Some(n) if n.data_type != c.data_type => changes.push(format!(
                "column {name}.{} changed from {} to {}",
                c.name, c.data_type, n.data_type
            )),
            Some(n) if n.class != c.class => changes.push(format!(
                "column {name}.{} changed collation from {} to {}",
                c.name,
                c.collation().unwrap_or("none"),
                n.collation().unwrap_or("none")
            )),
            Some(n) if n.generated != c.generated => {
                let now = if n.generated { "now" } else { "no longer" };
                changes.push(format!("column {name}.{} is {now} generated", c.name))
            }
            Some(n) if n.nullable != c.nullable => {
                let now = if n.nullable { "nullable" } else { "NOT NULL" };
                changes.push(format!("column {name}.{} is now {now}", c.name))
            }
            Some(n) if n.has_default != c.has_default => {
                let now = if n.has_default {
                    "now has a"
                } else {
                    "lost its"
                };
                changes.push(format!("column {name}.{} {now} default", c.name))
            }
            Some(_) => {}
        }
    }
    for c in new.columns.iter().filter(|c| old.column(&c.name).is_none()) {
        changes.push(format!("column {name}.{} was added", c.name));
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
    let hidden = |a: &Table, b: &Table, what: &str| -> Vec<String> {
        a.invisible
            .iter()
            .filter(|i| !b.invisible.iter().any(|j| shape(i) == shape(j)))
            .map(|i| format!("invisible index {name}.{} was {what}", describe(i)))
            .collect()
    };
    changes.extend(hidden(old, new, "dropped"));
    changes.extend(hidden(new, old, "added"));
    let keys = |a: &Table, b: &Table, what: &str| -> Vec<String> {
        a.foreign_keys
            .iter()
            .filter(|k| !b.foreign_keys.contains(k))
            .map(|k| {
                let (from, to) = (k.columns.join(", "), k.references.join(", "));
                format!(
                    "foreign key {name} ({from}) to {} ({to}) was {what}",
                    k.table
                )
            })
            .collect()
    };
    changes.extend(keys(old, new, "dropped"));
    changes.extend(keys(new, old, "added"));
    if old.partitioned != new.partitioned {
        let now = if new.partitioned { "now" } else { "no longer" };
        changes.push(format!("table {name} is {now} partitioned"));
    }
    changes
}

fn shape(index: &Index) -> (bool, bool, String) {
    (index.unique, index.nulls_distinct, index.describe())
}

fn describe(index: &Index) -> String {
    format!("{} {}", index.name, index.describe())
}
