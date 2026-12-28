//! What must be true of the rows an operator produces: functional
//! dependencies, constants, and keys.
//!
//! Everything here is conservative. A missing fact costs a diagnostic; a wrong
//! one would tell someone to delete a GROUP BY they need.

use crate::catalog::{Catalog, Table, TypeClass};
use crate::plan::*;
use std::collections::{BTreeMap, BTreeSet};

pub type Columns = BTreeSet<ColumnRef>;

/// Functions whose result depends on nothing but their arguments.
const PURE: &[&str] = &[
    "+", "-", "*", "coalesce", "ifnull", "nullif", "case", "date", "lower", "upper",
];

pub struct Context<'a> {
    pub catalog: &'a Catalog,
    pub relations: &'a [Relation],
}

impl<'a> Context<'a> {
    pub fn table(&self, rel: RelId) -> Option<&'a Table> {
        self.catalog.table(self.relations[rel.0].table.as_deref()?)
    }

    pub fn class(&self, c: &ColumnRef) -> Option<&'a TypeClass> {
        if let Some(table) = self.table(c.rel) {
            return Some(&table.column(&c.name)?.class);
        }
        let derived = &self.relations[c.rel.0];
        let at = derived
            .columns
            .as_ref()?
            .iter()
            .position(|n| *n == c.name)?;
        self.class(derived.origins.get(at)?.as_ref()?)
    }

    pub fn is_shared(&self, op: &Op) -> bool {
        op.relations().iter().any(|r| self.relations[r.0].shared)
    }
}

/// An outer join whose NULL-extended rows are all discarded later.
pub struct Nullified {
    pub rel: RelId,
    pub predicate: String,
}

/// Turns outer joins into inner joins where a later predicate rejects the
/// NULL-extended rows anyway.
pub fn simplify_joins(op: &Op, cx: &Context) -> (Op, Vec<Nullified>) {
    let mut found = vec![];
    let op = simplify(op, &BTreeMap::new(), cx, &mut found);
    (op, found)
}

fn simplify(
    op: &Op,
    rejected: &BTreeMap<RelId, String>,
    cx: &Context,
    found: &mut Vec<Nullified>,
) -> Op {
    let with = |predicate: &Expr| {
        let mut all = rejected.clone();
        for part in predicate.conjuncts() {
            for rel in null_rejected(part) {
                all.entry(rel)
                    .or_insert_with(|| crate::print::expr(part, cx.relations));
            }
        }
        all
    };
    match op {
        Op::Filter { input, predicate } => Op::Filter {
            input: Box::new(simplify(input, &with(predicate), cx, found)),
            predicate: predicate.clone(),
        },
        Op::Join {
            kind,
            left,
            right,
            on,
        } => {
            let hit = right
                .relations()
                .into_iter()
                .find_map(|r| rejected.get_key_value(&r));
            let mut kind = *kind;
            if kind == JoinKind::Full {
                // Either side can lack a match, so nothing carries over.
                let none = BTreeMap::new();
                return Op::Join {
                    kind,
                    left: Box::new(simplify(left, &none, cx, found)),
                    right: Box::new(simplify(right, &none, cx, found)),
                    on: on.clone(),
                };
            }
            if let (JoinKind::Left, Some((rel, predicate))) = (kind, hit) {
                found.push(Nullified {
                    rel: *rel,
                    predicate: predicate.clone(),
                });
                kind = JoinKind::Inner;
            }
            let inner = on.as_ref().map(with).unwrap_or_else(|| rejected.clone());
            let left_facts = if kind == JoinKind::Inner {
                &inner
            } else {
                rejected
            };
            Op::Join {
                kind,
                left: Box::new(simplify(left, left_facts, cx, found)),
                right: Box::new(simplify(right, &inner, cx, found)),
                on: on.clone(),
            }
        }
        // A predicate above a projection or limit still filters the same rows,
        // but one above an aggregate filters groups.
        Op::Aggregate {
            input,
            keys,
            aggregates,
            distinct,
            grouping,
            always,
        } => Op::Aggregate {
            input: Box::new(simplify(input, &BTreeMap::new(), cx, found)),
            keys: keys.clone(),
            aggregates: aggregates.clone(),
            distinct: *distinct,
            grouping: *grouping,
            always: *always,
        },
        Op::Sort { input, keys } => Op::Sort {
            input: Box::new(simplify(input, rejected, cx, found)),
            keys: keys.clone(),
        },
        Op::Limit {
            input,
            count,
            offset,
        } => Op::Limit {
            input: Box::new(simplify(input, &BTreeMap::new(), cx, found)),
            count: count.clone(),
            offset: offset.clone(),
        },
        Op::Project { input, items } => Op::Project {
            input: Box::new(simplify(input, rejected, cx, found)),
            items: items.clone(),
        },
        Op::Scan { .. } | Op::Values { .. } | Op::Unknown { .. } | Op::Derived { .. } => op.clone(),
    }
}

/// Relations for which `predicate` cannot be true when all their columns are NULL.
fn null_rejected(predicate: &Expr) -> BTreeSet<RelId> {
    let of = |e: &Expr| {
        e.as_column()
            .map(|c| c.rel)
            .into_iter()
            .collect::<BTreeSet<_>>()
    };
    match predicate {
        Expr::Compare {
            op: CompareOp::NullSafeEq,
            ..
        } => BTreeSet::new(),
        Expr::Compare { left, right, .. } => &of(left) | &of(right),
        Expr::InList { arg, .. } | Expr::Like { arg, .. } | Expr::Regexp { arg, .. } => of(arg),
        Expr::Between { arg, .. } | Expr::InQuery { arg, .. } => of(arg),
        Expr::And { args } => args.iter().flat_map(null_rejected).collect(),
        Expr::Or { args } => args
            .iter()
            .map(null_rejected)
            .reduce(|a, b| &a & &b)
            .unwrap_or_default(),
        Expr::Not { arg } => match &**arg {
            Expr::IsNull { arg } => of(arg),
            // NOT keeps NULL as NULL, so these still reject. AND/OR do not
            // carry over, and `x NOT IN (empty subquery)` is true for NULL.
            Expr::Compare { .. } | Expr::InList { .. } | Expr::Like { .. } => null_rejected(arg),
            Expr::Regexp { .. } => null_rejected(arg),
            _ => BTreeSet::new(),
        },
        _ => BTreeSet::new(),
    }
}

#[derive(Default)]
pub struct Facts {
    dependencies: Vec<(Columns, Columns)>,
    /// Pairs that are equal on every row and sort the same way.
    equal: Vec<(ColumnRef, ColumnRef)>,
    /// Columns that cannot be NULL here even if the schema allows it.
    not_null: Columns,
    /// Relations whose rows may be NULL-extended.
    pub optional: BTreeSet<RelId>,
}

impl Facts {
    /// Facts about the rows of a FROM/WHERE tree. Expects simplified joins.
    pub fn of(op: &Op, cx: &Context) -> Facts {
        let mut facts = Facts::default();
        facts.collect(op, cx);
        // While a subquery runs, the row of the enclosing query does not change.
        facts
            .dependencies
            .push((Columns::new(), op.outer_columns()));
        // Last, because predicates decide which nullable unique keys count.
        for rel in op.relations() {
            for key in facts.keys(rel, cx) {
                let all = cx.table(rel).into_iter().flat_map(|t| &t.columns);
                let all = all
                    .map(|c| ColumnRef {
                        rel,
                        name: c.name.clone(),
                    })
                    .collect();
                facts.dependencies.push((key, all));
            }
        }
        facts
    }

    fn collect(&mut self, op: &Op, cx: &Context) {
        match op {
            Op::Filter { input, predicate } => {
                self.collect(input, cx);
                self.assume(predicate, cx);
            }
            Op::Join {
                kind: JoinKind::Inner,
                left,
                right,
                on,
            } => {
                self.collect(left, cx);
                self.collect(right, cx);
                if let Some(on) = on {
                    self.assume(on, cx);
                }
            }
            Op::Join {
                kind: JoinKind::Full,
                ..
            } => self.optional.extend(op.relations()),
            Op::Join {
                kind: JoinKind::Left,
                left,
                right,
                on,
            } => {
                self.collect(left, cx);
                self.optional.extend(right.relations());
                // A merged derived table can bring its own conditions.
                let mut conditions: Vec<&Expr> = on.iter().collect();
                let mut inner = &**right;
                while let Op::Filter { input, predicate } = inner {
                    conditions.push(predicate);
                    inner = input;
                }
                if let Op::Scan { rel } = inner {
                    self.at_most_one_match(*rel, &conditions, cx);
                }
            }
            _ => {}
        }
    }

    /// If the ON clause pins a unique key of `rel`, each left row has at most
    /// one match, decided by the left columns that the clause reads.
    fn at_most_one_match(&mut self, rel: RelId, on: &[&Expr], cx: &Context) {
        if !on.iter().all(|e| is_pure(e)) {
            return;
        }
        let mut local = Facts::default();
        on.iter().for_each(|e| local.assume(e, cx));
        let read = on.iter().flat_map(|e| e.columns());
        let from: Columns = read.filter(|c| c.rel != rel).collect();
        let pinned = local.closure(&from);
        // Inside a match the ON clause holds, so its NOT NULL facts apply.
        if let Some(key) = local
            .keys(rel, cx)
            .into_iter()
            .find(|k| k.is_subset(&pinned))
        {
            // An unmatched row has NULL in every column, which is just as determined.
            self.dependencies.push((from, key));
        }
    }

    fn assume(&mut self, predicate: &Expr, cx: &Context) {
        for part in predicate.conjuncts() {
            match part {
                Expr::Compare {
                    op: CompareOp::Eq,
                    left,
                    right,
                } => {
                    self.assume_equal(left, right, cx);
                    self.assume_equal(right, left, cx);
                }
                Expr::Compare {
                    op: CompareOp::NullSafeEq,
                    ..
                } => {}
                Expr::Compare { left, right, .. } => {
                    self.not_null.extend(left.as_column().cloned());
                    self.not_null.extend(right.as_column().cloned());
                }
                Expr::IsNull { arg } if cx.catalog.rules.null_is_constant => {
                    let always = arg.as_column().cloned().into_iter().collect();
                    self.dependencies.push((Columns::new(), always));
                }
                Expr::Not { arg } => {
                    if let Expr::IsNull { arg } = &**arg {
                        self.not_null.extend(arg.as_column().cloned());
                    }
                }
                Expr::InList { arg, .. } | Expr::Between { arg, .. } => {
                    self.not_null.extend(arg.as_column().cloned());
                }
                _ => {}
            }
        }
    }

    /// Records that `source` fixes the value of `target`. MySQL converts types
    /// when it compares, so `'1'` and `'01'` both equal 1 and an equality only
    /// counts when it can hold for a single target value.
    fn assume_equal(&mut self, target: &Expr, source: &Expr, cx: &Context) {
        let Some(target) = target.as_column() else {
            return;
        };
        self.not_null.insert(target.clone());
        let Some(class) = cx.class(target) else {
            return;
        };
        if *class == TypeClass::Other {
            return;
        }
        let determined = match source {
            Expr::Column(c) => {
                let same = cx.class(c) == Some(class);
                if same {
                    self.equal.push((target.clone(), c.clone()));
                }
                same
            }
            Expr::Literal {
                kind: LiteralKind::String | LiteralKind::WideString,
                ..
            } => true,
            Expr::Literal {
                kind: LiteralKind::Number | LiteralKind::Boolean,
                ..
            } => {
                matches!(class, TypeClass::Integer | TypeClass::Decimal)
            }
            // MySQL would match many strings with a number bound here.
            Expr::Param { class: given, .. } => match (given, class) {
                (Some(TypeClass::String(_)), TypeClass::String(_)) => true,
                (Some(given), _) => given == class,
                (None, TypeClass::String(_)) => {
                    cx.catalog.rules.is_postgres() || cx.catalog.rules.is_sqlite()
                }
                (None, _) => true,
            },
            Expr::Scalar { query } => is_pure(source) && scalar_class(query, cx) == Some(class),
            _ => false,
        };
        if determined {
            let to = BTreeSet::from([target.clone()]);
            self.dependencies.push((source.columns(), to));
        }
    }

    /// Unique keys of `rel` that hold no NULL. A unique index allows many NULLs.
    fn keys(&self, rel: RelId, cx: &Context) -> Vec<Columns> {
        let Some(table) = cx.table(rel) else {
            return vec![];
        };
        // The rows of child tables can repeat what the keys rule out.
        if table.inherited {
            return vec![];
        }
        let mut keys = vec![];
        let indexes = table.indexes.iter().chain(&table.invisible);
        // A partial index leaves the other rows out.
        for index in indexes.filter(|i| i.unique && i.complete && i.predicate.is_none()) {
            let key: Columns = index
                .parts
                .iter()
                .map(|p| ColumnRef {
                    rel,
                    name: p.column.clone(),
                })
                .collect();
            // The missing side of an outer join is NULL as well, so there one
            // NULL per index does not help.
            let single_null = !index.nulls_distinct && !self.optional.contains(&rel);
            let solid = key.iter().all(|c| {
                single_null
                    || table.column(&c.name).is_some_and(|c| !c.nullable)
                    || self.not_null.contains(c)
            });
            if solid {
                keys.push(key);
            }
        }
        keys
    }

    /// Every column whose value is fixed once `from` is fixed.
    pub fn closure(&self, from: &Columns) -> Columns {
        let mut known = from.clone();
        loop {
            let before = known.len();
            for (given, implied) in &self.dependencies {
                if given.is_subset(&known) {
                    known.extend(implied.iter().cloned());
                }
            }
            if known.len() == before {
                return known;
            }
        }
    }

    /// True if no two rows of `op` can agree on `columns`.
    pub fn is_unique(&self, columns: &Columns, op: &Op, cx: &Context) -> bool {
        let known = self.closure(columns);
        op.relations()
            .into_iter()
            .all(|rel| self.keys(rel, cx).iter().any(|key| key.is_subset(&known)))
    }

    /// `column` and everything equal to it.
    pub fn equivalents(&self, column: &ColumnRef) -> Columns {
        let mut known = BTreeSet::from([column.clone()]);
        loop {
            let before = known.len();
            for (a, b) in &self.equal {
                if known.contains(a) {
                    known.insert(b.clone());
                }
            }
            if known.len() == before {
                return known;
            }
        }
    }
}

/// True if the expression gives the same answer whenever its outer columns are the same.
fn is_pure(expr: &Expr) -> bool {
    let mut pure = true;
    expr.walk_deep(&mut |e| {
        pure &= match e {
            Expr::Unknown { .. } => false,
            Expr::Call { name, .. } => PURE.contains(&name.as_str()) || name.starts_with("cast_"),
            _ => true,
        };
        if let Some(query) = e.subquery() {
            query.walk(&mut |op| {
                // LIMIT may pick any of several tied rows.
                pure &= !matches!(
                    op,
                    Op::Limit { .. } | Op::Unknown { .. } | Op::Derived { .. }
                );
            });
        }
    });
    pure
}

/// Type of a scalar subquery that returns a column or its min/max.
fn scalar_class<'a>(query: &Op, cx: &Context<'a>) -> Option<&'a TypeClass> {
    let Op::Project { items, .. } = query else {
        return None;
    };
    let [item] = items.as_slice() else {
        return None;
    };
    match &item.expr {
        Expr::Column(c) => cx.class(c),
        Expr::Aggregate { func, args, .. } if func == "min" || func == "max" => {
            cx.class(args.first()?.as_column()?)
        }
        _ => None,
    }
}
