//! Indexes that would solve a problem. Each one is tried first: it is added to
//! the schema, and only suggested if the analysis then no longer finds the problem.

use crate::access::{self, Block, Kind};
use crate::analyze::{Diagnostic, Severity, analyze};
use crate::catalog::{Catalog, Column, Index, IndexPart, Method, SeekPart, Table};
use crate::facts::Context;
use crate::plan::{ColumnRef, Expr, Op, RelId, Statement};
use crate::rules::{Engine, Rules};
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

/// Each column with whether it descends.
pub type Columns = Vec<(String, bool)>;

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
        // An index for a sort often narrows the read as well, but not the other way round.
        let mut order: Vec<usize> = (0..found.len()).collect();
        order.sort_by_key(|i| found[*i].code != "limit-not-bounding");
        for i in order {
            // An index that was suggested for another problem can solve this one.
            if !open(&found[i]) || found[i].suggestion.is_some() || count(&now, &found[i]) == 0 {
                continue;
            }
            for (table, columns) in self.candidates(statement, &found[i]) {
                let Some(own) = self.trial.table(&table) else {
                    continue;
                };
                let before = own.indexes.clone();
                let suggestion = describe(&table, own, &columns, self.trial.rules);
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
        // Joined tables first: an index on the filters alone reads the same rows
        // again for every row of the other table.
        let mut found: [Vec<(String, Columns)>; 3] = Default::default();
        for block in access::of_statement(statement, &cx) {
            for rel in block.tables.iter().map(|t| t.rel) {
                let relation = &statement.relations[rel.0];
                let Some(name) = &relation.table else {
                    continue;
                };
                // A stored view may not take any index, and a hint rules out others.
                if !problem.tables.contains(name)
                    || self.trial.views.contains_key(name)
                    || !relation.index_hints.is_empty()
                {
                    continue;
                }
                let Some(table) = self.trial.table(name) else {
                    continue;
                };
                let lists = match problem.code {
                    "limit-not-bounding" => [ordering(&block, rel, &sorts), vec![], vec![]],
                    _ => narrowing(&block, rel, table, self.trial.rules),
                };
                for (place, list) in found.iter_mut().zip(lists) {
                    let list = list.into_iter();
                    let list = list.filter(|c| usable(table, c, self.trial.rules));
                    place.extend(list.map(|c| (name.clone(), c)));
                }
            }
        }
        found.concat()
    }
}

/// How often `problem` occurs in `found`.
fn count(found: &[Diagnostic], problem: &Diagnostic) -> usize {
    let same = |d: &&Diagnostic| {
        d.code == problem.code && d.message == problem.message && d.tables == problem.tables
    };
    found.iter().filter(same).count()
}

/// Tables of which one row is read at most.
fn single_rows(block: &Block) -> BTreeSet<RelId> {
    let mut found = BTreeSet::new();
    loop {
        let known = found.len();
        for table in &block.tables {
            let mut paths = table.paths.iter();
            if paths.any(|p| p.point && p.needs.is_subset(&found)) {
                found.insert(table.rel);
            }
        }
        if found.len() == known {
            return found;
        }
    }
}

/// Columns to look up: those with a fixed value, then one with a range. First
/// together with what a join compares, then alone, then with what a subquery finds.
fn narrowing(block: &Block, rel: RelId, table: &Table, rules: &Rules) -> [Vec<Columns>; 3] {
    let single = single_rows(block);
    let of = |kinds: &[Kind], joined: bool| -> Vec<String> {
        let seeks = block.seeks.iter().filter(|s| s.column.rel == rel);
        let seeks =
            seeks.filter(|s| kinds.contains(&s.kind) && s.sources.is_subset(&single) != joined);
        // What a join compares goes first.
        let mut seeks: Vec<_> = seeks.collect();
        seeks.sort_by_key(|s| s.sources.is_empty());
        let names = seeks.into_iter().map(|s| s.column.name.clone());
        // One that no index can hold does not rule out the others.
        let holds = |n: &String| {
            let column = table.column(n);
            column.is_some_and(|c| length(&c.data_type, rules).is_some())
        };
        names.filter(holds).collect()
    };
    let list = |parts: &[&Vec<String>]| -> Vec<Columns> {
        let mut columns: Columns = vec![];
        let mut left = max_length(table, rules);
        for name in parts.iter().copied().flatten() {
            let column = table.column(name).expect("just checked");
            let length = length(&column.data_type, rules).unwrap_or(left);
            let known = columns.iter().any(|(c, _)| c == name);
            if !known && length <= left && columns.len() < MAX_COLUMNS {
                left -= length;
                columns.push((name.clone(), false));
            }
        }
        vec![columns]
    };
    let fixed = [of(&[Kind::One], false), of(&[Kind::Many], false)].concat();
    let mut range = of(&[Kind::Range, Kind::Prefix], false);
    range.retain(|r| !fixed.contains(r));
    range.truncate(1);
    let joins = of(&[Kind::One, Kind::Many], true);
    let inside = [of(&[Kind::Found], false), of(&[Kind::Found], true)].concat();
    let with = |others: &Vec<String>| match others.is_empty() {
        true => vec![],
        false => list(&[others, &fixed, &range]),
    };
    [with(&joins), list(&[&fixed, &range]), with(&inside)]
}

/// Columns that give the order of a sort. None if a condition would then be
/// checked row by row: an index can take long to find enough rows that way.
fn ordering(block: &Block, rel: RelId, sorts: &[Vec<(ColumnRef, bool)>]) -> Vec<Columns> {
    let single = single_rows(block);
    let fixed = |kind: Kind| {
        let seeks = block.seeks.iter();
        let seeks = seeks.filter(move |s| s.column.rel == rel && s.kind == kind);
        let seeks = seeks.filter(|s| s.sources.is_subset(&single));
        seeks.map(|s| &s.column.name)
    };
    let fixed: Vec<&String> = fixed(Kind::One).chain(fixed(Kind::Null)).collect();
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
        let first = keys.iter().find(|(c, _)| !fixed.contains(&&c.name));
        let served = |(column, kind): &(ColumnRef, Kind)| match kind {
            Kind::One | Kind::Null => fixed.contains(&&column.name),
            _ => first.is_some_and(|(c, _)| c == column),
        };
        let mut filters = block.filters.iter();
        let all = filters.all(|f| {
            f.rels.is_subset(&single)
                || (f.rels.iter().all(|r| *r == rel)
                    && !f.seeks.is_empty()
                    && f.seeks.iter().all(served))
        });
        if !all {
            continue;
        }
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
            if columns.len() <= MAX_COLUMNS {
                found.push(columns);
            }
        }
    }
    found
}

/// The sorts and groupings of every query in a statement, by plain columns.
pub fn sorts(root: &Op) -> Vec<Vec<(ColumnRef, bool)>> {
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

fn usable(table: &Table, columns: &Columns, rules: &Rules) -> bool {
    let found: Option<Vec<&Column>> = columns.iter().map(|(c, _)| table.column(c)).collect();
    let Some(found) = found.filter(|f| !f.is_empty()) else {
        return false;
    };
    // Half of all rows are no fewer to speak of.
    let few_values = |c: &&Column| {
        let kinds = ["tinyint(1)", "bool", "bit", "enum"];
        kinds.iter().any(|k| c.data_type.starts_with(k))
    };
    let lengths = found.iter().map(|c| length(&c.data_type, rules));
    let length: Option<usize> = lengths.sum();
    let known = |i: &Index| starts(i, columns, rules) && i.seek.len() == columns.len();
    !found.iter().all(few_values)
        && length.is_some_and(|l| l <= max_length(table, rules))
        && !table.indexes.iter().any(known)
}

/// How many characters fit into the key of an index.
fn max_length(table: &Table, rules: &Rules) -> usize {
    match rules.engine {
        // 1000 and 3072 bytes, at four a character.
        Engine::MySql | Engine::MariaDb if table.myisam => 250,
        Engine::MySql | Engine::MariaDb => 768,
        // 1700 bytes, at two.
        Engine::SqlServer => 850,
        Engine::PostgreSql | Engine::Sqlite | Engine::Oracle => 1500,
    }
}

/// Characters that a value takes in an index, or `None` if it cannot be in one.
fn length(data_type: &str, rules: &Rules) -> Option<usize> {
    // `enum('text')` is no text.
    let (kind, rest) = data_type.split_once('(').unwrap_or((data_type, ""));
    let kind = kind.trim();
    let has = |names: &[&str]| names.iter().any(|n| kind.contains(n));
    let free = rules.is_postgres() || rules.is_sqlite();
    let special = [
        "json",
        "xml",
        "image",
        "geometry",
        "geography",
        "point",
        "polygon",
        "linestring",
        "vector",
        "hstore",
        "blob",
        "clob",
        "bytea",
        "long",
    ];
    let array = kind.ends_with("[]") || data_type.ends_with("[]");
    if array || has(&special) || (kind.contains("text") && !free) || rest.starts_with("max") {
        return None;
    }
    if !has(&["char", "binary", "text", "raw"]) {
        return Some(8);
    }
    let digits = rest.split(|c: char| !c.is_ascii_digit()).next();
    let given = digits.and_then(|d| d.parse().ok());
    // Without a length it is one character, or as many as there are.
    given.or(Some(if free { 50 } else { 1 }))
}

/// Whether the parts of an index are the first of `columns`.
fn starts(index: &Index, columns: &Columns, rules: &Rules) -> bool {
    let same = |(part, (name, desc)): (&IndexPart, &(String, bool))| {
        part.column == *name
            && part.desc == *desc
            && part.nulls_first == nulls_first(*desc, rules.nulls_last)
    };
    index.method == Method::Ordered
        && index.complete
        && index.predicate.is_none()
        && index.parts.len() <= columns.len()
        && index.parts.iter().zip(columns).all(same)
}

/// Where NULL goes if an index does not say.
fn nulls_first(desc: bool, nulls_last: bool) -> bool {
    desc == nulls_last
}

fn label((name, desc): &(String, bool)) -> String {
    format!("{name}{}", if *desc { " desc" } else { "" })
}

fn describe(table: &str, own: &Table, columns: &Columns, rules: &Rules) -> Suggestion {
    let plain = |i: &&Index| !i.primary && !i.unique && !i.clustered && i.include.is_empty();
    let old = own
        .indexes
        .iter()
        .filter(plain)
        .filter(|i| starts(i, columns, rules));
    Suggestion {
        table: table.to_string(),
        columns: columns.iter().map(label).collect(),
        replaces: old.map(|i| i.name.clone()).collect(),
    }
}

pub fn index(columns: &Columns, nulls_last: bool) -> Index {
    let part = |(name, desc): &(String, bool)| IndexPart {
        column: name.clone(),
        desc: *desc,
        nulls_first: nulls_first(*desc, nulls_last),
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
