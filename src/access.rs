//! Which indexes can narrow the read of each table.

use crate::catalog::TypeClass;
use crate::facts::{Context, Facts, simplify_joins};
use crate::plan::*;
use std::collections::BTreeSet;

/// A prefix of an index that the conditions of a query can seek on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Path {
    pub columns: Vec<String>,
    /// At most one row matches.
    pub point: bool,
}

#[derive(Debug, Clone)]
pub struct Access {
    pub rel: RelId,
    pub paths: Vec<Path>,
}

/// In every join order, one of `rels` is read without an index to narrow it.
/// `columns` are what the query restricts or joins them by.
#[derive(Debug, Clone)]
pub struct Scan {
    pub rels: BTreeSet<RelId>,
    pub columns: BTreeSet<ColumnRef>,
}

#[derive(Debug, Clone, Default)]
pub struct Block {
    pub tables: Vec<Access>,
    pub scans: Vec<Scan>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    One,
    /// Several exact values. The next index column stays usable.
    Many,
    Range,
}

/// A condition that could seek on `column` once `sources` have been read.
struct Seek {
    column: ColumnRef,
    kind: Kind,
    sources: BTreeSet<RelId>,
}

/// Access to every table of a statement, subqueries included.
pub fn of_statement(statement: &Statement, cx: &Context) -> Vec<Block> {
    let mut found = vec![];
    collect(&statement.root, cx, &mut found);
    found
}

fn collect(root: &Op, cx: &Context, found: &mut Vec<Block>) {
    let (op, _) = simplify_joins(root, cx);
    found.push(of_block(&op, cx));
    op.walk(&mut |op| {
        for expr in op.exprs() {
            expr.walk(&mut |e| {
                if let Some(query) = e.subquery() {
                    collect(query, cx, found);
                }
            });
        }
    });
}

/// Access to the tables of one FROM clause. Expects simplified joins.
/// Empty if a condition is not understood, since it might use an index.
pub fn of_block(root: &Op, cx: &Context) -> Block {
    let source = root.source();
    let own = source.relations();
    let mut conditions = vec![];
    conditions_of(source, &own, &mut conditions);
    if conditions.iter().any(|(e, _)| e.has_unknown()) {
        return Block::default();
    }

    let mut seeks = vec![];
    let mut restricted = BTreeSet::new();
    let mut merged = BTreeSet::new();
    for (expr, targets) in &conditions {
        let mut part = vec![];
        seeks_of(expr, &own, cx, &mut part);
        part.retain(|s| targets.contains(&s.column.rel));
        seeks.extend(part);
        for rel in targets {
            if expr
                .columns()
                .iter()
                .filter(|c| own.contains(&c.rel))
                .all(|c| c.rel == *rel)
            {
                let columns = expr.columns().into_iter().filter(|c| c.rel == *rel);
                restricted.extend(columns);
                if let Expr::Or { args } = expr
                    && args.iter().all(|a| leads(a, *rel, &own, cx))
                {
                    merged.insert(*rel);
                }
            }
        }
    }

    // `b.x = a.x and a.x = 5` lets an index on b.x seek too.
    let facts = Facts::of(source, cx);
    let constant: Vec<Seek> = seeks
        .iter()
        .filter(|s| s.sources.is_empty())
        .flat_map(|s| {
            let others = facts
                .equivalents(&s.column)
                .into_iter()
                .filter(|c| *c != s.column);
            others.map(|column| Seek {
                column,
                kind: s.kind,
                sources: BTreeSet::new(),
            })
        })
        .collect();
    seeks.extend(constant);

    // Tables with unknown indexes are taken as reachable: no claim about them.
    let known: BTreeSet<RelId> = own
        .iter()
        .copied()
        .filter(|r| cx.table(*r).is_some())
        .collect();
    let mut reached: BTreeSet<RelId> = &(&own - &known) | &merged;
    grow(&mut reached, &known, &seeks, cx);
    let used: BTreeSet<&ColumnRef> = seeks.iter().map(|s| &s.column).chain(&restricted).collect();
    let mut scans = vec![];
    let mut started = !reached.is_empty();
    loop {
        // Read next whichever table opens up the most others. Ties are real
        // alternatives, and choosing between them takes row counts.
        let options: Vec<(RelId, BTreeSet<RelId>)> = (&known - &reached)
            .into_iter()
            .map(|rel| {
                let mut after = reached.clone();
                after.insert(rel);
                grow(&mut after, &known, &seeks, cx);
                (rel, after)
            })
            .collect();
        let Some(most) = options.iter().map(|(_, after)| after.len()).max() else {
            break;
        };
        let best = options.iter().filter(|(_, after)| after.len() == most);
        let rels: BTreeSet<RelId> = best.clone().map(|(rel, _)| *rel).collect();
        // A join without any filter has to start with one full read.
        if started || restricted.iter().any(|c| rels.contains(&c.rel)) {
            let columns: BTreeSet<ColumnRef> = used
                .iter()
                .filter(|c| rels.contains(&c.rel))
                .map(|c| (*c).clone())
                .collect();
            if !columns.is_empty() {
                scans.push(Scan { rels, columns });
            }
        }
        started = true;
        reached = best
            .max_by_key(|(rel, _)| std::cmp::Reverse(*rel))
            .expect("not empty")
            .1
            .clone();
    }

    let tables = known.iter().map(|rel| Access {
        rel: *rel,
        paths: paths(*rel, &seeks, cx),
    });
    Block {
        tables: tables.collect(),
        scans,
    }
}

/// Pairs each condition with the tables whose read it can narrow. The ON
/// clause of an outer join never removes rows of the outer table.
fn conditions_of<'a>(
    op: &'a Op,
    targets: &BTreeSet<RelId>,
    out: &mut Vec<(&'a Expr, BTreeSet<RelId>)>,
) {
    match op {
        Op::Filter { input, predicate } => {
            let targets = targets - &optional(input);
            out.extend(
                predicate
                    .conjuncts()
                    .into_iter()
                    .map(|e| (e, targets.clone())),
            );
            conditions_of(input, &input.relations(), out);
        }
        Op::Join {
            kind,
            left,
            right,
            on,
        } => {
            let targets = match kind {
                JoinKind::Inner => &op.relations() - &(&optional(left) | &optional(right)),
                JoinKind::Left => &right.relations() - &optional(right),
            };
            if let Some(on) = on {
                out.extend(on.conjuncts().into_iter().map(|e| (e, targets.clone())));
            }
            conditions_of(left, &left.relations(), out);
            conditions_of(right, &right.relations(), out);
        }
        _ => {}
    }
}

fn optional(op: &Op) -> BTreeSet<RelId> {
    let mut found = BTreeSet::new();
    op.walk(&mut |op| {
        if let Op::Join {
            kind: JoinKind::Left,
            right,
            ..
        } = op
        {
            found.extend(right.relations());
        }
    });
    found
}

fn seeks_of(expr: &Expr, own: &BTreeSet<RelId>, cx: &Context, out: &mut Vec<Seek>) {
    let mut add = |arg: &Expr, kind, others: &[&Expr]| {
        let Some(column) = arg.as_column() else {
            return;
        };
        let read: BTreeSet<ColumnRef> = others.iter().flat_map(|e| e.columns()).collect();
        let sources: BTreeSet<RelId> = read
            .iter()
            .map(|c| c.rel)
            .filter(|r| own.contains(r))
            .collect();
        let usable = own.contains(&column.rel)
            && !sources.contains(&column.rel)
            && others.iter().all(|e| keeps_index(column, e, cx));
        if usable {
            out.push(Seek {
                column: column.clone(),
                kind,
                sources,
            });
        }
    };
    match expr {
        Expr::Compare { op, left, right } => {
            let kind = match op {
                CompareOp::Eq | CompareOp::NullSafeEq => Kind::One,
                _ => Kind::Range,
            };
            add(left, kind, &[right]);
            add(right, kind, &[left]);
        }
        Expr::IsNull { arg } => add(arg, Kind::Many, &[]),
        Expr::InList { arg, list } => add(arg, Kind::Many, &list.iter().collect::<Vec<_>>()),
        Expr::InQuery { arg, .. } => add(arg, Kind::Many, &[]),
        Expr::Between { arg, low, high } => add(arg, Kind::Range, &[low, high]),
        Expr::Like { arg, pattern } if !pattern.starts_with_wildcard() => {
            add(arg, Kind::Range, &[pattern])
        }
        Expr::Not { arg } => {
            // Rarely selective, but MySQL can turn these into ranges.
            if let Expr::IsNull { arg } | Expr::InList { arg, .. } = &**arg {
                add(arg, Kind::Range, &[]);
            }
        }
        Expr::Or { args } => {
            // A column that every branch restricts gives a union of ranges.
            let branches: Vec<Vec<Seek>> = args
                .iter()
                .map(|a| {
                    let mut seeks = vec![];
                    a.conjuncts()
                        .into_iter()
                        .for_each(|e| seeks_of(e, own, cx, &mut seeks));
                    seeks
                })
                .collect();
            let Some((first, rest)) = branches.split_first() else {
                return;
            };
            for seek in first {
                let same: Option<Vec<&Seek>> = rest
                    .iter()
                    .map(|b| b.iter().find(|s| s.column == seek.column))
                    .collect();
                if let Some(same) = same {
                    let all = same.iter().flat_map(|s| &s.sources).chain(&seek.sources);
                    let sources = all.copied().collect();
                    out.push(Seek {
                        column: seek.column.clone(),
                        kind: Kind::Range,
                        sources,
                    });
                }
            }
        }
        _ => {}
    }
}

/// Comparing a string column with a number converts every row, so no index helps.
fn keeps_index(column: &ColumnRef, other: &Expr, cx: &Context) -> bool {
    if !matches!(cx.class(column), Some(TypeClass::String(_))) {
        return true;
    }
    match other {
        Expr::Literal { kind, .. } => *kind != LiteralKind::Number,
        Expr::Column(c) => !matches!(
            cx.class(c),
            Some(TypeClass::Integer | TypeClass::Decimal | TypeClass::Temporal(_))
        ),
        _ => true,
    }
}

/// True if `branch` of an OR can seek into some index of `rel` by itself.
fn leads(branch: &Expr, rel: RelId, own: &BTreeSet<RelId>, cx: &Context) -> bool {
    let mut seeks = vec![];
    branch
        .conjuncts()
        .into_iter()
        .for_each(|e| seeks_of(e, own, cx, &mut seeks));
    seeks.retain(|s| s.column.rel == rel && s.sources.is_empty());
    !paths(rel, &seeks, cx).is_empty()
}

/// Adds every table that an index can reach from those already read.
fn grow(reached: &mut BTreeSet<RelId>, known: &BTreeSet<RelId>, seeks: &[Seek], cx: &Context) {
    loop {
        let next = (known - reached).into_iter().find(|rel| {
            let indexes = cx.table(*rel).into_iter().flat_map(|t| &t.indexes);
            indexes.filter_map(|i| i.parts.first()).any(|part| {
                seeks.iter().any(|s| {
                    s.column.rel == *rel
                        && s.column.name == part.column
                        && s.sources.is_subset(reached)
                })
            })
        });
        match next {
            Some(rel) => reached.insert(rel),
            None => return,
        };
    }
}

fn paths(rel: RelId, seeks: &[Seek], cx: &Context) -> Vec<Path> {
    let Some(table) = cx.table(rel) else {
        return vec![];
    };
    let mut paths: Vec<Path> = vec![];
    for index in &table.indexes {
        let mut path = Path {
            columns: vec![],
            point: index.unique && index.complete,
        };
        for part in &index.parts {
            let kinds: Vec<Kind> = seeks
                .iter()
                .filter(|s| s.column.rel == rel && s.column.name == part.column)
                .map(|s| s.kind)
                .collect();
            if kinds.is_empty() {
                path.point = false;
                break;
            }
            path.columns.push(part.column.clone());
            path.point &= kinds.contains(&Kind::One);
            if kinds.iter().all(|k| *k == Kind::Range) {
                break;
            }
        }
        if !path.columns.is_empty() && !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}
