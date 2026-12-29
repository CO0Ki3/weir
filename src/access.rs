//! Which indexes can narrow the read of each table.

use crate::catalog::{Index, Method, SeekPart, Table, TypeClass};
use crate::facts::{Context, Facts, simplify_joins};
use crate::lower::ROW;
use crate::lower::{MATCH, MATCH_BOOLEAN};
use crate::plan::*;
use crate::print;
use crate::rules::Other;
use std::collections::BTreeSet;

/// A prefix of an index that the conditions of a query can seek on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Path {
    pub columns: Vec<String>,
    /// At most one row matches.
    pub point: bool,
    /// Tables that have to be read first to know what to look for.
    pub needs: BTreeSet<RelId>,
    /// Only skips blocks of rows, as BRIN does.
    pub coarse: bool,
}

impl Path {
    /// True if this path is at least as good as `other` wherever `other` works.
    pub fn covers(&self, other: &Path) -> bool {
        self.needs.is_subset(&other.needs)
            && (!self.coarse || other.coarse)
            && (self.point
                || (!other.point && other.columns.iter().all(|c| self.columns.contains(c))))
    }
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
    /// False for the one full read that a join without any filter starts with.
    pub avoidable: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Block {
    pub tables: Vec<Access>,
    pub scans: Vec<Scan>,
    /// Conditions that an index could serve, whether or not there is one.
    pub seeks: Vec<Seek>,
    /// What can remove rows, apart from equal columns of two tables.
    pub filters: Vec<Filter>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    One,
    /// Several exact values. The next index column stays usable.
    Many,
    /// The same, for values that a subquery finds.
    Found,
    /// IS NULL, which not every index can answer.
    Null,
    Range,
    /// All but a few values, such as `<>`, NOT IN and IS NOT NULL.
    Rest,
    /// LIKE with a fixed start.
    Prefix,
    /// LIKE with a start that is not known.
    Pattern,
    /// Something that a GIN or GiST index may answer.
    Search,
}

impl Kind {
    fn is_pattern(self) -> bool {
        matches!(self, Kind::Prefix | Kind::Pattern)
    }

    /// Leaves only a part of an index to read.
    pub fn narrows(self) -> bool {
        self.is_exact() || matches!(self, Kind::Range | Kind::Prefix)
    }

    /// Leaves the next index column usable.
    fn is_exact(self) -> bool {
        matches!(self, Kind::One | Kind::Many | Kind::Found | Kind::Null)
    }
}

/// A condition that could seek on `column` once `sources` have been read.
#[derive(Debug, Clone)]
pub struct Seek {
    /// A column, or an expression in the form of `print::key` as its name.
    pub column: ColumnRef,
    pub kind: Kind,
    pub sources: BTreeSet<RelId>,
}

/// A condition that rows have to meet.
#[derive(Debug, Clone)]
pub struct Filter {
    pub rels: BTreeSet<RelId>,
    /// How an index can serve it. Empty if none can.
    pub seeks: Vec<(ColumnRef, Kind)>,
}

/// Unlike `conditions_of` this has those on the optional side of a join, such as
/// `p.id IS NULL`, and none that only decide what is joined.
fn filters_of(source: &Op, own: &BTreeSet<RelId>, cx: &Context) -> Vec<Filter> {
    fn collect<'a>(op: &'a Op, out: &mut Vec<&'a Expr>) {
        match op {
            Op::Filter { input, predicate } => {
                out.extend(predicate.conjuncts());
                collect(input, out);
            }
            Op::Join {
                kind,
                left,
                right,
                on,
            } => match kind {
                JoinKind::Inner => {
                    out.extend(on.iter().flat_map(|e| e.conjuncts()));
                    collect(left, out);
                    collect(right, out);
                }
                JoinKind::Left => collect(left, out),
                JoinKind::Full => {}
            },
            _ => {}
        }
    }
    let mut conditions = vec![];
    collect(source, &mut conditions);
    let mut found = vec![];
    for expr in conditions {
        let rels = expr.columns().into_iter().map(|c| c.rel);
        let rels: BTreeSet<RelId> = rels.filter(|r| own.contains(r)).collect();
        let joins = matches!(expr, Expr::Compare { op: CompareOp::Eq, left, right }
            if left.as_column().is_some() && right.as_column().is_some());
        if rels.is_empty() || (joins && rels.len() == 2) {
            continue;
        }
        let mut seeks = vec![];
        seeks_of(expr, own, cx, &mut seeks);
        seeks.retain(|s| s.sources.is_empty());
        let seeks = seeks.into_iter().map(|s| (s.column, s.kind)).collect();
        found.push(Filter { rels, seeks });
    }
    found
}

/// Access to every table of a statement, subqueries included.
pub fn of_statement(statement: &Statement, cx: &Context) -> Vec<Block> {
    let mut found = vec![];
    collect(&statement.root, cx, &mut found);
    found
}

fn collect(root: &Op, cx: &Context, found: &mut Vec<Block>) {
    let (op, _) = simplify_joins(root, cx);
    let block = of_block(&op, cx);
    // `ORDER BY alias` repeats the expression, and with it any subquery inside.
    let first = block.tables.first().map(|t| t.rel);
    let mut seen = found.iter().flat_map(|b| &b.tables).map(|t| t.rel);
    if first.is_some_and(|rel| seen.any(|r| r == rel)) {
        return;
    }
    found.push(block);
    op.walk(&mut |op| {
        for query in op.derived() {
            collect(query, cx, found);
        }
        for expr in op.exprs() {
            expr.walk(&mut |e| {
                if let Some(query) = e.subquery() {
                    collect(query, cx, found);
                }
            });
        }
    });
}

/// A search that a full-text index answers. Whether there is one is known only
/// for MySQL, which rejects the query without it.
fn is_full_text(expr: &Expr) -> bool {
    let names = [MATCH, MATCH_BOOLEAN, "contains", "freetext"];
    let mut found = false;
    expr.walk(&mut |e| {
        found |= matches!(e, Expr::Call { name, .. } if names.contains(&name.as_str()));
    });
    found
}

/// A search in a JSON array that a multi-valued index of MySQL answers.
fn is_in_array(expr: &Expr, table: Option<&Table>) -> bool {
    let names = ["member_of", "json_contains", "json_overlaps"];
    let Expr::Call { name, .. } = expr else {
        return false;
    };
    let columns = expr.columns();
    let serves = |s: &SeekPart| {
        let label = s.label.to_lowercase();
        label.contains("array") && columns.iter().any(|c| label.contains(&c.name))
    };
    let mut parts = table
        .into_iter()
        .flat_map(|t| &t.indexes)
        .filter_map(|i| i.seek.first());
    names.contains(&name.as_str()) && parts.any(serves)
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
        searches_of(expr, &own, cx, &mut part);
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
                if is_full_text(expr) || is_in_array(expr, cx.table(*rel)) {
                    merged.insert(*rel);
                }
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
    let held = held(source);
    let mut reached: BTreeSet<RelId> = &(&own - &known) | &merged;
    grow(&mut reached, &known, &seeks, &held, cx);
    // Including conditions that no index could serve.
    let used: BTreeSet<ColumnRef> = conditions
        .iter()
        .flat_map(|(expr, targets)| {
            let columns = expr.columns().into_iter();
            columns.filter(|c| targets.contains(&c.rel))
        })
        .collect();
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
                grow(&mut after, &known, &seeks, &held, cx);
                (rel, after)
            })
            .collect();
        let Some(most) = options.iter().map(|(_, after)| after.len()).max() else {
            break;
        };
        let best = options.iter().filter(|(_, after)| after.len() == most);
        let rels: BTreeSet<RelId> = best.clone().map(|(rel, _)| *rel).collect();
        // A join without any filter has to start with one full read.
        let avoidable = started || restricted.iter().any(|c| rels.contains(&c.rel));
        let columns: BTreeSet<ColumnRef> = used
            .iter()
            .filter(|c| rels.contains(&c.rel))
            .cloned()
            .collect();
        scans.push(Scan {
            rels,
            avoidable: avoidable && !columns.is_empty(),
            columns,
        });
        started = true;
        reached = best
            .max_by_key(|(rel, _)| std::cmp::Reverse(*rel))
            .expect("not empty")
            .1
            .clone();
    }

    let tables = known.iter().map(|rel| Access {
        rel: *rel,
        paths: paths(*rel, &seeks, &held, cx),
    });
    Block {
        tables: tables.collect(),
        scans,
        seeks,
        filters: filters_of(source, &own, cx),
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
                JoinKind::Full => BTreeSet::new(),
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
    op.walk(&mut |op| match op {
        Op::Join {
            kind: JoinKind::Left,
            right,
            ..
        } => found.extend(right.relations()),
        Op::Join {
            kind: JoinKind::Full,
            ..
        } => found.extend(op.relations()),
        _ => {}
    });
    found
}

/// Conditions on a column with a GIN or GiST index. Which operators such an
/// index answers depends on its operator class, so any of them may.
fn searches_of(expr: &Expr, own: &BTreeSet<RelId>, cx: &Context, out: &mut Vec<Seek>) {
    // Plain comparisons need a B-tree, except through rare extensions.
    let operator = match expr {
        Expr::Like { .. } | Expr::Regexp { .. } | Expr::Call { .. } => true,
        Expr::Or { args } => args.iter().all(|a| !matches!(a, Expr::Compare { .. })),
        _ => false,
    };
    if !operator {
        return;
    }
    for column in expr.columns().into_iter().filter(|c| own.contains(&c.rel)) {
        let indexes = cx.table(column.rel).into_iter().flat_map(|t| &t.indexes);
        let search = indexes.filter(|i| i.method == Method::Search);
        for part in search.flat_map(|i| &i.seek) {
            // The index can be on an expression over the column.
            let mut words = part.key.split(|c: char| !c.is_alphanumeric() && c != '_');
            if words.any(|w| w == column.name) {
                out.push(Seek {
                    column: ColumnRef {
                        rel: column.rel,
                        name: part.key.clone(),
                    },
                    kind: Kind::Search,
                    sources: BTreeSet::new(),
                });
            }
        }
    }
}

/// Conditions on a single table that hold for all rows a query wants from it.
pub type Held<'a> = Vec<(RelId, &'a Expr)>;

pub fn held(source: &Op) -> Held<'_> {
    let mut conditions = vec![];
    conditions_of(source, &source.relations(), &mut conditions);
    let mut found = vec![];
    for (expr, targets) in conditions {
        // A join condition says something about each side, such as NOT NULL.
        for rel in expr
            .columns()
            .iter()
            .map(|c| c.rel)
            .collect::<BTreeSet<_>>()
        {
            if targets.contains(&rel) {
                found.push((rel, expr));
            }
        }
    }
    found
}

/// False for a partial index that may lack rows the query wants.
pub fn has_every_row(index: &Index, rel: RelId, held: &Held) -> bool {
    let mut parts = index.predicate.iter().flat_map(|p| p.conjuncts());
    parts.all(|part| implied(part, rel, held))
}

/// Whether reading the whole index finds every row the query wants.
pub fn holds_all(index: &Index, rel: RelId, held: &Held, cx: &Context) -> bool {
    let present = |column: &String| {
        let table = cx.table(rel).and_then(|t| t.column(column));
        table.is_some_and(|c| !c.nullable)
            || held
                .iter()
                .any(|(r, condition)| *r == rel && rejects_null(condition, rel, column))
    };
    has_every_row(index, rel, held)
        && (!cx.catalog.rules.null_keys_left_out
            || index.has_constant()
            || index.parts.iter().any(|p| present(&p.column)))
}

fn implied(part: &Expr, rel: RelId, held: &Held) -> bool {
    if let Expr::Or { args } = part
        && args
            .iter()
            .any(|a| a.conjuncts().iter().all(|p| implied(p, rel, held)))
    {
        return true;
    }
    held.iter()
        .any(|(r, condition)| *r == rel && implies(condition, part, rel))
}

/// Whether every row that meets `condition` meets `wanted`. `wanted` belongs to
/// an index, so its columns have no table.
fn implies(condition: &Expr, wanted: &Expr, rel: RelId) -> bool {
    let own = condition.columns().iter().all(|c| c.rel == rel);
    if own && print::key(condition) == print::key(wanted) {
        return true;
    }
    if let Expr::Or { args } = condition {
        return args
            .iter()
            .all(|a| a.conjuncts().iter().any(|c| implies(c, wanted, rel)));
    }
    let named = |e: &Expr, name: &str| {
        e.as_column()
            .is_some_and(|c| c.rel == rel && c.name == name)
    };
    // Values that `condition` leaves for the column.
    let values = |name: &str| -> Option<Vec<&Expr>> {
        match condition {
            Expr::Compare {
                op: CompareOp::Eq,
                left,
                right,
            } if named(left, name) => Some(vec![&**right]),
            Expr::InList { arg, list } if named(arg, name) => Some(list.iter().collect()),
            _ => None,
        }
    };
    match wanted {
        Expr::Not { arg } => match &**arg {
            Expr::IsNull { arg } => arg
                .as_column()
                .is_some_and(|c| rejects_null(condition, rel, &c.name)),
            _ => false,
        },
        Expr::InList { arg, list } => {
            let allowed: BTreeSet<String> = list.iter().map(print::key).collect();
            let constant =
                |e: &&Expr| matches!(e, Expr::Literal { .. }) && allowed.contains(&print::key(e));
            let found = arg.as_column().and_then(|c| values(&c.name));
            found.is_some_and(|v| v.iter().all(constant))
        }
        Expr::Compare { op, left, right } => {
            let (Some(c), Some(bound)) = (left.as_column(), number(right)) else {
                return false;
            };
            if let Some(values) = values(&c.name) {
                return values
                    .iter()
                    .all(|v| number(v).is_some_and(|v| holds(v, *op, bound)));
            }
            match condition {
                Expr::Compare {
                    op: given,
                    left,
                    right,
                } if named(left, &c.name) => {
                    number(right).is_some_and(|limit| narrower(*given, limit, *op, bound))
                }
                _ => false,
            }
        }
        _ => false,
    }
}

fn number(expr: &Expr) -> Option<f64> {
    match expr {
        Expr::Literal {
            kind: LiteralKind::Number,
            value,
        } => value.parse().ok(),
        _ => None,
    }
}

fn holds(value: f64, op: CompareOp, bound: f64) -> bool {
    match op {
        CompareOp::Eq | CompareOp::NullSafeEq => value == bound,
        CompareOp::Ne => value != bound,
        CompareOp::Lt => value < bound,
        CompareOp::Le => value <= bound,
        CompareOp::Gt => value > bound,
        CompareOp::Ge => value >= bound,
    }
}

/// Whether `x given limit` leaves nothing outside `x wanted bound`.
fn narrower(given: CompareOp, limit: f64, wanted: CompareOp, bound: f64) -> bool {
    use CompareOp::{Ge, Gt, Le, Lt};
    match (given, wanted) {
        (Gt, Gt) | (Ge, Ge) | (Gt, Ge) => limit >= bound,
        (Ge, Gt) => limit > bound,
        (Lt, Lt) | (Le, Le) | (Lt, Le) => limit <= bound,
        (Le, Lt) => limit < bound,
        _ => false,
    }
}

/// Whether `condition` is never true when the column is NULL.
fn rejects_null(condition: &Expr, rel: RelId, name: &str) -> bool {
    let is = |e: &Expr| {
        e.as_column()
            .is_some_and(|c| c.rel == rel && c.name == name)
    };
    match condition {
        Expr::Compare { op, left, right } => {
            *op != CompareOp::NullSafeEq && (is(left) || is(right))
        }
        Expr::InList { arg, .. }
        | Expr::InQuery { arg, .. }
        | Expr::Between { arg, .. }
        | Expr::Like { arg, .. }
        | Expr::Regexp { arg, .. } => is(arg),
        Expr::Column(_) => is(condition),
        Expr::Not { arg } => match &**arg {
            Expr::IsNull { arg } => is(arg),
            Expr::Column(_) => is(arg),
            _ => false,
        },
        _ => false,
    }
}

fn seeks_of(expr: &Expr, own: &BTreeSet<RelId>, cx: &Context, out: &mut Vec<Seek>) {
    let postgres = cx.catalog.rules.is_postgres();
    let mut add = |arg: &Expr, kind, others: &[&Expr]| {
        let column = match arg {
            Expr::Column(c) => c.clone(),
            Expr::Call { name, args }
                if cx.catalog.rules.seeking_functions.contains(&name.as_str())
                    && args.first().is_some_and(|a| a.as_column().is_some()) =>
            {
                // `year(c) = 2026` is a range on `c`.
                let column = args[0].as_column().expect("just checked").clone();
                let constant = others.iter().all(|e| e.columns().is_empty());
                if constant && own.contains(&column.rel) {
                    out.push(Seek {
                        column,
                        kind: Kind::Range,
                        sources: BTreeSet::new(),
                    });
                }
                return;
            }
            // An index on the same expression can serve this.
            Expr::Call { .. } => {
                let rels: BTreeSet<RelId> = arg.columns().iter().map(|c| c.rel).collect();
                let Some(rel) = rels.first().filter(|_| rels.len() == 1) else {
                    return;
                };
                ColumnRef {
                    rel: *rel,
                    name: print::key(arg),
                }
            }
            _ => return,
        };
        let read: BTreeSet<ColumnRef> = others.iter().flat_map(|e| e.columns()).collect();
        let sources: BTreeSet<RelId> = read
            .iter()
            .map(|c| c.rel)
            .filter(|r| own.contains(r))
            .collect();
        let usable = own.contains(&column.rel)
            && !sources.contains(&column.rel)
            && others.iter().all(|e| keeps_index(&column, e, cx));
        if usable {
            out.push(Seek {
                column,
                kind,
                sources,
            });
        }
    };
    let row = |e: &Expr| matches!(e, Expr::Call { name, .. } if name == ROW);
    match expr {
        // `(a, b) > (1, 2)` seeks on `a`, `(a, b) = (1, 2)` on both, and
        // `(a, b) IN (...)` as well.
        Expr::Compare { op, left, right } if row(left) && row(right) => {
            let (left, right) = (left.children(), right.children());
            match op {
                CompareOp::Eq => left.iter().zip(&right).for_each(|(l, r)| {
                    add(l, Kind::One, &[r]);
                    add(r, Kind::One, &[l]);
                }),
                CompareOp::Ne | CompareOp::NullSafeEq => {}
                _ => {
                    if let (Some(l), Some(r)) = (left.first(), right.first()) {
                        add(l, Kind::Range, &[r]);
                    }
                }
            }
        }
        Expr::InList { arg, .. } | Expr::InQuery { arg, .. } if row(arg) => {
            arg.children()
                .into_iter()
                .for_each(|a| add(a, Kind::Many, &[]));
        }
        Expr::Compare { op, left, right } => {
            let kind = match op {
                // PostgreSQL has no index lookup for IS NOT DISTINCT FROM.
                CompareOp::NullSafeEq if postgres => return,
                CompareOp::Ne if postgres || cx.catalog.rules.is_sqlite() => return,
                CompareOp::Eq | CompareOp::NullSafeEq => Kind::One,
                CompareOp::Ne => Kind::Rest,
                _ => Kind::Range,
            };
            add(left, kind, &[right]);
            add(right, kind, &[left]);
        }
        Expr::IsNull { arg } => add(arg, Kind::Null, &[]),
        Expr::InList { arg, list } => add(arg, Kind::Many, &list.iter().collect::<Vec<_>>()),
        Expr::InQuery { arg, query } => {
            let first = first_output(query);
            add(arg, Kind::Found, &first.into_iter().collect::<Vec<_>>())
        }
        // Turned into a join, which can start inside: the rows found there say
        // what to look up here. NOT EXISTS has to look at every row.
        Expr::Exists { query } if cx.catalog.rules.exists_joins => {
            let source = query.source();
            let mut inside = vec![];
            conditions_of(source, &source.relations(), &mut inside);
            for (condition, _) in inside {
                if let Expr::Compare {
                    op: CompareOp::Eq,
                    left,
                    right,
                } = condition
                {
                    add(left, Kind::Found, &[right]);
                    add(right, Kind::Found, &[left]);
                }
            }
        }
        // GLOB 'a*' of SQLite minds the case, so any index on the column serves it.
        Expr::Call { name, args } if name.eq_ignore_ascii_case("glob") => {
            if let [arg, pattern] = args.as_slice()
                && !matches!(pattern, Expr::Literal { value, .. } if ["'*", "'?", "'["].iter().any(|p| value.starts_with(p)))
            {
                add(arg, Kind::Range, &[pattern]);
            }
        }
        Expr::Between { arg, low, high } => add(arg, Kind::Range, &[low, high]),
        Expr::Like { arg, pattern } if !pattern.starts_with_wildcard() => {
            // A number or date is converted to text first.
            let text = |c| matches!(cx.class(c), None | Some(TypeClass::String(_)));
            if arg.as_column().is_none_or(text) {
                let kind = match pattern.starts_unknown() {
                    true => Kind::Pattern,
                    false => Kind::Prefix,
                };
                add(arg, kind, &[pattern])
            }
        }
        // A boolean column on its own.
        Expr::Column(_) if postgres => add(expr, Kind::One, &[]),
        Expr::Not { arg } if postgres => match &**arg {
            Expr::Column(_) => add(arg, Kind::One, &[]),
            Expr::IsNull { arg } => add(arg, Kind::Rest, &[]),
            _ => {}
        },
        Expr::Not { arg } => {
            // Rarely selective, but MySQL can turn these into ranges.
            if let Expr::IsNull { arg } | Expr::InList { arg, .. } = &**arg {
                add(arg, Kind::Rest, &[]);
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

/// False if the column has to be converted before it can be compared, which
/// keeps an index on it from being used.
fn keeps_index(column: &ColumnRef, other: &Expr, cx: &Context) -> bool {
    let (Some(own), Some(other)) = (cx.class(column), type_of(other, cx)) else {
        return true;
    };
    (cx.catalog.rules.index_serves)(own, other)
}

/// What a subquery compares with.
pub fn first_output(query: &Op) -> Option<&Expr> {
    match query {
        Op::Project { items, .. } => items.first().map(|i| &i.expr),
        _ => None,
    }
}

/// The type of a column or constant, where it is known.
pub fn type_of<'a>(expr: &'a Expr, cx: &Context<'a>) -> Option<Other<'a>> {
    let oracle = cx.catalog.rules.is_oracle();
    match expr {
        Expr::Scalar { query } => match first_output(query)? {
            Expr::Column(c) => cx.class(c).map(Other::Column),
            _ => None,
        },
        Expr::Call { name, args } if oracle => match name.as_str() {
            "systimestamp" | "current_timestamp" | "to_timestamp_tz" => Some(Other::ZonedTimestamp),
            "to_timestamp" | "localtimestamp" => Some(Other::Timestamp),
            // A time with an interval added is still one.
            "+" | "-" => match type_of(args.first()?, cx)? {
                time @ (Other::Timestamp | Other::ZonedTimestamp) => Some(time),
                _ => None,
            },
            _ => None,
        },
        Expr::Column(c) => cx.class(c).map(Other::Column),
        Expr::Literal { kind, value } => match kind {
            LiteralKind::Number => Some(Other::Number(value)),
            LiteralKind::Boolean => Some(Other::Boolean),
            LiteralKind::String => Some(Other::Text),
            LiteralKind::WideString => Some(Other::WideText),
            LiteralKind::Timestamp => Some(Other::Timestamp),
            LiteralKind::Null | LiteralKind::Other => None,
        },
        Expr::Param { class, .. } => class.as_ref().map(Other::Column),
        _ => None,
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
    searches_of(branch, own, cx, &mut seeks);
    // A partial index is left out here, which only costs a mention.
    !paths(rel, &seeks, &vec![], cx).is_empty()
}

/// Adds every table that an index can reach from those already read.
fn grow(
    reached: &mut BTreeSet<RelId>,
    known: &BTreeSet<RelId>,
    seeks: &[Seek],
    held: &Held,
    cx: &Context,
) {
    loop {
        let next = (known - reached).into_iter().find(|rel| {
            let usable: Vec<&Seek> = seeks
                .iter()
                .filter(|s| s.column.rel == *rel && s.sources.is_subset(reached))
                .collect();
            !paths_from(*rel, &usable, held, cx).is_empty()
        });
        match next {
            Some(rel) => reached.insert(rel),
            None => return,
        };
    }
}

/// Every way into `rel`: from constants alone, from each table that a condition
/// refers to, and from all of them together.
fn paths(rel: RelId, seeks: &[Seek], held: &Held, cx: &Context) -> Vec<Path> {
    let seeks: Vec<&Seek> = seeks.iter().filter(|s| s.column.rel == rel).collect();
    let mut starts: Vec<BTreeSet<RelId>> = vec![BTreeSet::new()];
    starts.extend(seeks.iter().map(|s| s.sources.clone()));
    starts.push(seeks.iter().flat_map(|s| s.sources.clone()).collect());
    let mut found: Vec<Path> = vec![];
    for start in starts {
        let usable: Vec<&Seek> = seeks
            .iter()
            .copied()
            .filter(|s| s.sources.is_subset(&start))
            .collect();
        for path in paths_from(rel, &usable, held, cx) {
            if !found.contains(&path) {
                found.push(path);
            }
        }
    }
    found
}

fn paths_from(rel: RelId, seeks: &[&Seek], held: &Held, cx: &Context) -> Vec<Path> {
    let Some(table) = cx.table(rel) else {
        return vec![];
    };
    let primary: Vec<&str> = table
        .ordering()
        .into_iter()
        .flat_map(|p| p.seek.iter().map(|s| s.key.as_str()))
        .collect();
    let mut paths = vec![];
    let any_index = cx.catalog.rules.like_uses_any_index;
    for index in table.indexes.iter().filter(|i| has_every_row(i, rel, held)) {
        // Whether this part of the index can serve that condition.
        let serves = |at: usize, seek: &Seek| match (index.method, seek.kind) {
            (Method::Search, kind) => kind == Kind::Search,
            (_, Kind::Search) => false,
            (Method::Hash, kind) => kind == Kind::One,
            (Method::Block, kind) => !kind.is_pattern(),
            (Method::Ordered, Kind::Prefix | Kind::Pattern) => {
                let fitting = cx.catalog.rules.like_collations;
                let c_collation = cx.class(&seek.column).is_some_and(
                    |c| matches!(c, TypeClass::String(c) if fitting.contains(&c.as_str())),
                );
                any_index
                    || c_collation
                    || index
                        .seek
                        .get(at)
                        .is_some_and(|s| s.pattern || s.like.is_some())
            }
            // Something else in the key has to keep the row in the index.
            (Method::Ordered, Kind::Null) if cx.catalog.rules.null_keys_left_out => {
                index.has_constant()
                    || index.parts.iter().any(|p| {
                        let other = |s: &&&Seek| s.column.name == p.column && s.kind != Kind::Null;
                        p.column != seek.column.name
                            && (table.column(&p.column).is_some_and(|c| !c.nullable)
                                || seeks.iter().find(other).is_some())
                    })
            }
            (Method::Ordered, Kind::Range | Kind::Rest) => {
                index.seek.get(at).is_none_or(|s| !s.pattern)
            }
            (Method::Ordered, _) => true,
        };
        let declared: Vec<&str> = index.seek.iter().map(|s| s.key.as_str()).collect();
        let implied = cx.catalog.rules.implied_key;
        let hidden = primary.iter().filter(|k| implied && !declared.contains(k));
        let mut path = Path {
            columns: vec![],
            point: false,
            needs: BTreeSet::new(),
            coarse: index.method == Method::Block,
        };
        let mut exact = index.unique && index.complete;
        for (i, key) in declared.iter().chain(hidden).enumerate() {
            let like = index.seek.get(i).and_then(|s| s.like.as_ref());
            let hits = seeks.iter().filter(|s| {
                s.column.name == **key || (s.kind.is_pattern() && Some(&s.column.name) == like)
            });
            let hits: Vec<&&Seek> = hits.filter(|s| serves(i, s)).collect();
            // Prefer the condition that depends on the fewest tables.
            let Some(best) = hits
                .iter()
                .min_by_key(|s| (!s.kind.is_exact(), s.sources.len()))
            else {
                break;
            };
            path.columns.push(key.to_string());
            path.needs.extend(best.sources.iter().copied());
            exact &= best.kind == Kind::One;
            path.point |= exact && i + 1 == declared.len();
            if !best.kind.is_exact() {
                break;
            }
        }
        if !path.columns.is_empty() {
            paths.push(path);
        }
    }
    paths
}
