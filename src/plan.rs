//! Logical query plan. It says what a query computes, never how the engine reads it:
//! index choices belong to the analysis, not here.

use crate::catalog::TypeClass;
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct RelId(pub usize);

/// One occurrence of a table in a statement. A self-join has two.
#[derive(Debug, Clone, Serialize)]
pub struct Relation {
    /// Name shown to people, unique within the statement.
    pub name: String,
    /// `None` when the source is something the plan does not model, such as a derived table.
    pub table: Option<String>,
    /// Output columns of a derived table or union, where known.
    pub columns: Option<Vec<String>>,
    /// The columns that `columns` pass on unchanged, where they do.
    pub origins: Vec<Option<ColumnRef>>,
    /// Inside a view, or a CTE that is used more than once. What holds for one use need
    /// not hold for the text they share.
    pub shared: bool,
    /// Indexes named in `USE`, `FORCE` or `IGNORE INDEX`.
    pub index_hints: Vec<String>,
    /// As written in front of a table without an alias.
    pub schema: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct ColumnRef {
    pub rel: RelId,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Loc {
    pub file: String,
    pub line: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Statement {
    pub loc: Loc,
    /// From a `-- name: ...` comment.
    pub name: Option<String>,
    /// Equal for queries that differ only in values and formatting.
    pub fingerprint: String,
    /// Declared types of its parameters, as text.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub params: String,
    pub sql: String,
    /// Places in the code that send this query, where a comment says so.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub origins: Vec<String>,
    /// How often it ran in a row on one connection, if a log said so.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runs: Option<Runs>,
    /// Indexed by `RelId`; covers nested queries too.
    pub relations: Vec<Relation>,
    /// Views that the statement reads, in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub views: Vec<String>,
    /// For a write, the rows it reads. The assigned values are its projection.
    pub root: Op,
    pub write: Option<Write>,
    /// Clauses that were read but are not represented, such as locks and hints.
    pub ignored: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Runs {
    pub count: usize,
    /// With the same values each time.
    pub same: bool,
}

impl Statement {
    /// The tables behind each relation, also those that a derived table reads.
    pub fn tables(&self) -> Vec<BTreeSet<String>> {
        let own = |r: &Relation| r.table.iter().cloned().collect();
        let mut found: Vec<BTreeSet<String>> = self.relations.iter().map(own).collect();
        // A recursion reads itself, so what is found can lead to more.
        loop {
            let before = found.clone();
            fill_tables(&self.root, &mut found);
            for column in self.write.iter().flat_map(|w| &w.columns) {
                column.walk(&mut |e| {
                    if let Some(query) = e.subquery() {
                        fill_tables(query, &mut found);
                    }
                });
            }
            if found == before {
                return found;
            }
        }
    }

    pub fn has_unknown(&self) -> bool {
        let columns = self.write.iter().flat_map(|w| &w.columns);
        self.root.has_unknown() || columns.into_iter().any(Expr::has_unknown)
    }
}

/// Stands for a table that is not known. No table has this name.
const UNKNOWN: &str = "?";

fn fill_tables(op: &Op, found: &mut [BTreeSet<String>]) {
    op.walk(&mut |op| {
        for query in op.derived() {
            fill_tables(query, found);
        }
        match op {
            Op::Derived { rel, queries, .. } => {
                let inner = queries.iter().flat_map(Op::all_relations);
                let inner: BTreeSet<String> = inner.flat_map(|r| found[r.0].clone()).collect();
                let rounds = queries.iter().flat_map(Op::previous_rounds);
                for round in rounds.chain([*rel]) {
                    found[round.0].extend(inner.iter().cloned());
                }
            }
            Op::Unknown { rel: Some(rel), .. } => {
                found[rel.0].insert(UNKNOWN.into());
            }
            _ => {}
        }
        for expr in op.exprs() {
            expr.walk(&mut |e| {
                if let Some(query) = e.subquery() {
                    fill_tables(query, found);
                }
            });
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum WriteKind {
    Insert,
    Replace,
    Update,
    Delete,
}

impl WriteKind {
    pub fn name(self) -> &'static str {
        match self {
            WriteKind::Insert => "INSERT",
            WriteKind::Replace => "REPLACE",
            WriteKind::Update => "UPDATE",
            WriteKind::Delete => "DELETE",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Conflict {
    /// The columns, and the condition of a partial index if one is meant.
    Columns(Vec<String>, Option<Expr>),
    Constraint(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct Write {
    pub kind: WriteKind,
    /// Changed tables, by name in the schema.
    pub tables: Vec<String>,
    /// Columns that are written. Empty for an INSERT that names none.
    pub columns: Vec<Expr>,
    /// Values per row of an INSERT, if that is known.
    pub width: Option<usize>,
    /// What ON CONFLICT refers to. It needs a unique index.
    pub conflict: Option<Conflict>,
    /// Columns that are given nothing but DEFAULT.
    pub defaulted: Vec<usize>,
    /// `INSERT IGNORE` fills in missing values.
    pub ignore: bool,
    /// Columns that a view gives a default.
    pub supplied: Vec<String>,
    /// The target, if it is a view that the database does not write to.
    pub refused: Option<String>,
    /// OVERRIDING lets an INSERT set an identity column.
    pub overriding: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinKind {
    Inner,
    Left,
    /// Keeps the unmatched rows of both sides.
    Full,
}

/// The groups that the keys of an aggregate make.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Grouping {
    Plain,
    /// Also totals over fewer and fewer keys, from the last one on. They can be
    /// computed while the rows pass.
    Rollup,
    /// CUBE or GROUPING SETS, which need several orders.
    Sets,
    /// PIVOT, which also turns rows into columns.
    Pivot,
}

impl Grouping {
    pub fn is_plain(&self) -> bool {
        *self == Grouping::Plain
    }

    pub fn has_totals(&self) -> bool {
        matches!(self, Grouping::Rollup | Grouping::Sets)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    Scan {
        rel: RelId,
    },
    Filter {
        input: Box<Op>,
        predicate: Expr,
    },
    Join {
        kind: JoinKind,
        left: Box<Op>,
        right: Box<Op>,
        on: Option<Expr>,
    },
    /// `distinct` marks an aggregate that came from `SELECT DISTINCT`.
    Aggregate {
        input: Box<Op>,
        keys: Vec<Expr>,
        aggregates: Vec<Expr>,
        distinct: bool,
        #[serde(skip_serializing_if = "Grouping::is_plain")]
        grouping: Grouping,
        /// How many of the first keys are part of every group. The others are
        /// left out of some totals.
        #[serde(skip)]
        always: usize,
    },
    Sort {
        input: Box<Op>,
        keys: Vec<SortKey>,
    },
    Limit {
        input: Box<Op>,
        count: Expr,
        offset: Option<Expr>,
    },
    Project {
        input: Box<Op>,
        items: Vec<Item>,
    },
    /// The result of other queries: a derived table, a CTE, or a union. Each
    /// query is a block of its own. Derived tables that MySQL merges into the
    /// outer query do not appear here, since lowering merges them too.
    Derived {
        rel: RelId,
        queries: Vec<Op>,
        /// Duplicates are removed across the queries.
        distinct: bool,
        /// Built in full before the first row is used.
        materialized: bool,
        /// Conditions from outside do not get in.
        fence: bool,
        /// Its last queries read what the round before gave. Without any query,
        /// it is that round.
        recursive: bool,
    },
    /// Rows written out in the statement. Nothing is read.
    Values {
        values: Vec<Expr>,
    },
    /// Something the frontend could not lower. Never dropped silently.
    Unknown {
        reason: String,
        sql: String,
        rel: Option<RelId>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct SortKey {
    pub expr: Expr,
    pub desc: bool,
    pub nulls_first: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub expr: Expr,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiteralKind {
    Number,
    /// A number in MySQL, a type of its own in PostgreSQL.
    Boolean,
    String,
    /// `N'...'` of SQL Server and Oracle.
    WideString,
    /// `TIMESTAMP '...'` of Oracle.
    Timestamp,
    Null,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum CompareOp {
    #[serde(rename = "=")]
    Eq,
    #[serde(rename = "<>")]
    Ne,
    #[serde(rename = "<")]
    Lt,
    #[serde(rename = "<=")]
    Le,
    #[serde(rename = ">")]
    Gt,
    #[serde(rename = ">=")]
    Ge,
    /// `<=>`, the only comparison that accepts NULL.
    #[serde(rename = "<=>")]
    NullSafeEq,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "expr", rename_all = "snake_case")]
pub enum Expr {
    Column(ColumnRef),
    Literal {
        kind: LiteralKind,
        value: String,
    },
    Param {
        name: String,
        /// Declared by the driver, where the log tells.
        #[serde(skip)]
        class: Option<TypeClass>,
    },
    Compare {
        op: CompareOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    And {
        args: Vec<Expr>,
    },
    Or {
        args: Vec<Expr>,
    },
    Not {
        arg: Box<Expr>,
    },
    IsNull {
        arg: Box<Expr>,
    },
    InList {
        arg: Box<Expr>,
        list: Vec<Expr>,
    },
    Between {
        arg: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
    },
    Like {
        arg: Box<Expr>,
        pattern: Box<Expr>,
    },
    /// A pattern match that no B-tree serves. `op` is how the query wrote it.
    Regexp {
        op: String,
        arg: Box<Expr>,
        pattern: Box<Expr>,
    },
    /// Any scalar function or operator without its own node.
    Call {
        name: String,
        args: Vec<Expr>,
    },
    Aggregate {
        func: String,
        args: Vec<Expr>,
        distinct: bool,
    },
    /// A function with OVER. It keeps every row, and sees the rows around it.
    Window {
        func: String,
        args: Vec<Expr>,
        partition: Vec<Expr>,
        order: Vec<SortKey>,
        /// The first row of a partition already needs its last one.
        whole: bool,
    },
    Scalar {
        query: Box<Op>,
    },
    Exists {
        query: Box<Op>,
    },
    InQuery {
        arg: Box<Expr>,
        query: Box<Op>,
    },
    Unknown {
        reason: String,
        sql: String,
    },
}

/// A literal without its quotes, and the `N` or `E` in front.
fn content(literal: &str) -> &str {
    let quotes = ['\'', '"'];
    let bare = literal.trim_start_matches(['N', 'n', 'E', 'e']);
    let bare = if bare.starts_with(quotes) {
        bare
    } else {
        literal
    };
    bare.trim_matches(quotes)
}

/// The first of several joined texts that is not empty.
fn first_part(args: &[Expr]) -> Option<&Expr> {
    let empty = |e: &&Expr| matches!(e, Expr::Literal { value, .. } if content(value).is_empty());
    args.iter().find(|e| !empty(e))
}

fn joins_text(function: &str) -> bool {
    ["concat", "||", "+"].contains(&function.to_lowercase().as_str())
}

impl Expr {
    pub fn as_column(&self) -> Option<&ColumnRef> {
        match self {
            Expr::Column(c) => Some(c),
            _ => None,
        }
    }

    /// True for a LIKE pattern such as `'%kim'` or `concat('%', ?)`.
    pub fn starts_with_wildcard(&self) -> bool {
        match self {
            Expr::Literal { value, .. } => content(value).starts_with(['%', '_']),
            Expr::Call { name, args } if joins_text(name) => {
                first_part(args).is_some_and(Expr::starts_with_wildcard)
            }
            _ => false,
        }
    }

    /// True if a LIKE pattern is only known when the query runs.
    pub fn starts_unknown(&self) -> bool {
        match self {
            Expr::Literal { .. } => false,
            Expr::Call { name, args } if joins_text(name) => {
                first_part(args).is_none_or(Expr::starts_unknown)
            }
            _ => true,
        }
    }

    /// Splits nested ANDs into a flat list.
    pub fn conjuncts(&self) -> Vec<&Expr> {
        match self {
            Expr::And { args } => args.iter().flat_map(Expr::conjuncts).collect(),
            other => vec![other],
        }
    }

    pub fn children(&self) -> Vec<&Expr> {
        match self {
            Expr::Column(_) | Expr::Literal { .. } | Expr::Param { .. } => vec![],
            Expr::Scalar { .. } | Expr::Exists { .. } | Expr::Unknown { .. } => vec![],
            Expr::Compare { left, right, .. } => vec![left, right],
            Expr::And { args } | Expr::Or { args } => args.iter().collect(),
            Expr::Call { args, .. } | Expr::Aggregate { args, .. } => args.iter().collect(),
            Expr::Window {
                args,
                partition,
                order,
                ..
            } => {
                let order = order.iter().map(|k| &k.expr);
                args.iter().chain(partition).chain(order).collect()
            }
            Expr::Not { arg } | Expr::IsNull { arg } | Expr::InQuery { arg, .. } => vec![arg],
            Expr::InList { arg, list } => std::iter::once(&**arg).chain(list).collect(),
            Expr::Between { arg, low, high } => vec![arg, low, high],
            Expr::Like { arg, pattern } | Expr::Regexp { arg, pattern, .. } => vec![arg, pattern],
        }
    }

    fn children_mut(&mut self) -> Vec<&mut Expr> {
        match self {
            Expr::Column(_) | Expr::Literal { .. } | Expr::Param { .. } => vec![],
            Expr::Scalar { .. } | Expr::Exists { .. } | Expr::Unknown { .. } => vec![],
            Expr::Compare { left, right, .. } => vec![left, right],
            Expr::And { args } | Expr::Or { args } => args.iter_mut().collect(),
            Expr::Call { args, .. } | Expr::Aggregate { args, .. } => args.iter_mut().collect(),
            Expr::Window {
                args,
                partition,
                order,
                ..
            } => {
                let order = order.iter_mut().map(|k| &mut k.expr);
                args.iter_mut().chain(partition).chain(order).collect()
            }
            Expr::Not { arg } | Expr::IsNull { arg } | Expr::InQuery { arg, .. } => vec![arg],
            Expr::InList { arg, list } => std::iter::once(&mut **arg).chain(list).collect(),
            Expr::Between { arg, low, high } => vec![arg, low, high],
            Expr::Like { arg, pattern } | Expr::Regexp { arg, pattern, .. } => vec![arg, pattern],
        }
    }

    /// Replaces every column, outside subqueries, for which `with` has a value.
    pub fn replace_columns(&mut self, with: &dyn Fn(&ColumnRef) -> Option<Expr>) {
        if let Expr::Column(c) = self {
            if let Some(new) = with(c) {
                *self = new;
            }
            return;
        }
        for child in self.children_mut() {
            child.replace_columns(with);
        }
    }

    /// The window functions in this expression.
    pub fn windows(&self) -> Vec<&Expr> {
        let mut found = vec![];
        self.walk(&mut |e| {
            if matches!(e, Expr::Window { .. }) {
                found.push(e);
            }
        });
        found
    }

    pub fn subquery(&self) -> Option<&Op> {
        match self {
            Expr::Scalar { query } | Expr::Exists { query } | Expr::InQuery { query, .. } => {
                Some(query)
            }
            _ => None,
        }
    }

    /// Visits this expression and its children, without entering subqueries.
    pub fn walk<'a>(&'a self, visit: &mut dyn FnMut(&'a Expr)) {
        visit(self);
        for child in self.children() {
            child.walk(visit);
        }
    }

    /// Visits this expression, its children, and everything inside its subqueries.
    pub fn walk_deep<'a>(&'a self, visit: &mut dyn FnMut(&'a Expr)) {
        self.walk(&mut |e| {
            visit(e);
            if let Some(query) = e.subquery() {
                query.walk(&mut |op| op.exprs().into_iter().for_each(|e| e.walk_deep(visit)));
            }
        });
    }

    /// Columns this expression reads from its surroundings. Columns that a
    /// subquery reads from its own tables are not included.
    pub fn columns(&self) -> BTreeSet<ColumnRef> {
        let mut found = BTreeSet::new();
        self.walk(&mut |e| {
            if let Expr::Column(c) = e {
                found.insert(c.clone());
            }
            if let Some(query) = e.subquery() {
                found.extend(query.outer_columns());
            }
        });
        found
    }

    pub fn has_unknown(&self) -> bool {
        let mut found = false;
        self.walk(&mut |e| {
            found |= matches!(e, Expr::Unknown { .. }) || e.subquery().is_some_and(Op::has_unknown);
        });
        found
    }
}

impl Op {
    pub fn inputs(&self) -> Vec<&Op> {
        match self {
            Op::Scan { .. } | Op::Values { .. } | Op::Unknown { .. } | Op::Derived { .. } => vec![],
            Op::Join { left, right, .. } => vec![left, right],
            Op::Filter { input, .. }
            | Op::Aggregate { input, .. }
            | Op::Sort { input, .. }
            | Op::Limit { input, .. }
            | Op::Project { input, .. } => vec![input],
        }
    }

    pub fn exprs(&self) -> Vec<&Expr> {
        match self {
            Op::Scan { .. } | Op::Unknown { .. } | Op::Derived { .. } => vec![],
            Op::Values { values } => values.iter().collect(),
            Op::Filter { predicate, .. } => vec![predicate],
            Op::Join { on, .. } => on.iter().collect(),
            Op::Aggregate {
                keys, aggregates, ..
            } => keys.iter().chain(aggregates).collect(),
            Op::Sort { keys, .. } => keys.iter().map(|k| &k.expr).collect(),
            Op::Limit { count, offset, .. } => std::iter::once(count).chain(offset).collect(),
            Op::Project { items, .. } => items.iter().map(|i| &i.expr).collect(),
        }
    }

    /// Visits this operator and its inputs, without entering subqueries.
    pub fn walk<'a>(&'a self, visit: &mut dyn FnMut(&'a Op)) {
        visit(self);
        for input in self.inputs() {
            input.walk(visit);
        }
    }

    /// The queries behind a derived table. `walk` does not enter them.
    pub fn derived(&self) -> &[Op] {
        match self {
            Op::Derived { queries, .. } => queries,
            _ => &[],
        }
    }

    /// The FROM/WHERE part of a query, below grouping, sorting and limiting.
    pub fn source(&self) -> &Op {
        match self {
            Op::Project { input, .. }
            | Op::Limit { input, .. }
            | Op::Sort { input, .. }
            | Op::Aggregate { input, .. } => input.source(),
            // HAVING
            Op::Filter { input, .. } if input.is_grouped() => input.source(),
            other => other,
        }
    }

    pub fn source_mut(&mut self) -> &mut Op {
        let deeper = match self {
            Op::Filter { input, .. } => input.is_grouped(),
            Op::Project { .. } | Op::Limit { .. } | Op::Sort { .. } | Op::Aggregate { .. } => true,
            _ => false,
        };
        if !deeper {
            return self;
        }
        match self {
            Op::Project { input, .. }
            | Op::Limit { input, .. }
            | Op::Sort { input, .. }
            | Op::Aggregate { input, .. }
            | Op::Filter { input, .. } => input.source_mut(),
            _ => unreachable!("only the operators above lie on top of a source"),
        }
    }

    fn is_grouped(&self) -> bool {
        match self {
            Op::Aggregate { .. } => true,
            Op::Filter { input, .. } => input.is_grouped(),
            _ => false,
        }
    }

    /// Relations produced by this operator's own FROM clause.
    pub fn relations(&self) -> BTreeSet<RelId> {
        let mut found = BTreeSet::new();
        self.walk(&mut |op| match op {
            Op::Scan { rel } | Op::Derived { rel, .. } | Op::Unknown { rel: Some(rel), .. } => {
                found.insert(*rel);
            }
            _ => {}
        });
        found
    }

    /// Visits this operator and all others, also in subqueries and derived tables.
    pub fn walk_deep<'a>(&'a self, visit: &mut dyn FnMut(&'a Op)) {
        self.walk(&mut |op| {
            visit(op);
            op.derived().iter().for_each(|q| q.walk_deep(visit));
            for expr in op.exprs() {
                expr.walk(&mut |e| {
                    if let Some(query) = e.subquery() {
                        query.walk_deep(visit);
                    }
                });
            }
        });
    }

    /// Everything this operator reads, also in subqueries and derived tables.
    pub fn all_relations(&self) -> BTreeSet<RelId> {
        let mut found = BTreeSet::new();
        self.walk_deep(&mut |op| found.extend(op.relations()));
        found
    }

    /// Where a recursion reads its own rows.
    fn previous_rounds(&self) -> BTreeSet<RelId> {
        let mut found = BTreeSet::new();
        self.walk_deep(&mut |op| {
            if let Op::Derived { rel, queries, .. } = op
                && queries.is_empty()
            {
                found.insert(*rel);
            }
        });
        found
    }

    /// Columns read from an enclosing query. Non-empty means correlated.
    pub fn outer_columns(&self) -> BTreeSet<ColumnRef> {
        let own = self.relations();
        let mut found = BTreeSet::new();
        self.walk(&mut |op| {
            for query in op.derived() {
                let outer = query.outer_columns();
                found.extend(outer.into_iter().filter(|c| !own.contains(&c.rel)));
            }
            for expr in op.exprs() {
                found.extend(expr.columns().into_iter().filter(|c| !own.contains(&c.rel)));
            }
        });
        found
    }

    pub fn has_unknown(&self) -> bool {
        let mut found = false;
        self.walk(&mut |op| {
            found |= matches!(op, Op::Unknown { .. })
                || op.exprs().iter().any(|e| e.has_unknown())
                || op.derived().iter().any(Op::has_unknown);
        });
        found
    }
}
