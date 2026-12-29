//! Diagnostics over the logical plan and the schema. No row counts are involved:
//! everything reported here follows from the shape of the query.

use crate::access;
use crate::catalog::{Catalog, Column, Index, Method, Table, TypeClass};
use crate::facts::{Columns, Context, Facts, simplify_joins};
use crate::lower::{MATCH, MATCH_BOOLEAN, ROW};
use crate::plan::*;
use crate::print;
use crate::rules::{Engine, Other, Rules, WIDE};
use crate::suggest::Suggestion;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Warning,
    Info,
    /// The analysis could not decide. Not the same as "fine".
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct Diagnostic {
    pub severity: Severity,
    pub code: &'static str,
    pub message: String,
    pub notes: Vec<String>,
    /// The tables it is about.
    pub tables: BTreeSet<String>,
    /// Why it does not matter, if someone said so.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignored: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<Suggestion>,
}

/// Test data is small, so a few runs are already telling.
pub const REPEATED: usize = 3;

/// Every kind of problem.
pub const CODES: &[&str] = &[
    "arbitrary-value",
    "blocks-table",
    "blocks-writes",
    "breaks-running-version",
    "converted-column",
    "correlated-subquery",
    "every-partition",
    "fails-on-rows",
    "full-scan",
    "generated-column",
    "index-lost",
    "limit-not-bounding",
    "missing-index",
    "missing-value",
    "not-modelled",
    "not-understood",
    "or-across-columns",
    "outer-join-nullified",
    "read-only-view",
    "rebuilds-table",
    "redundant-aggregate",
    "repeated-query",
    "type-mismatch",
    "unclear-script",
    "unindexable-pattern",
    "waits-for-lock",
    "wrapped-column",
    "writes-every-row",
];

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let severity = match self.severity {
            Severity::Warning => "warning",
            Severity::Info => "info",
            Severity::Unknown => "unknown",
        };
        if let Some(reason) = &self.ignored {
            writeln!(f, "ignored[{}]: {}", self.code, self.message)?;
            return writeln!(f, "  - {reason}");
        }
        writeln!(f, "{severity}[{}]: {}", self.code, self.message)?;
        for note in &self.notes {
            writeln!(f, "  - {note}")?;
        }
        if let Some(suggestion) = &self.suggestion {
            writeln!(f, "  - {suggestion}")?;
        }
        Ok(())
    }
}

pub fn full_scan(scan: &access::Scan, statement: &Statement, rules: &Rules) -> Diagnostic {
    let relations = &statement.relations;
    let tables = statement.tables();
    let names: Vec<_> = scan
        .rels
        .iter()
        .map(|r| format!("`{}`", relations[r.0].name))
        .collect();
    let message = match names.as_slice() {
        [name] => format!("no index can narrow the read of {name}"),
        _ => format!("one of {} has to be read in full", names.join(", ")),
    };
    let columns: Vec<_> = scan
        .columns
        .iter()
        .map(|c| print::column(c, relations))
        .collect();
    let mut notes = vec![format!(
        "no index narrows the first read by: {}",
        columns.join(", ")
    )];
    if let (Some(write), Some(locks)) = (&statement.write, rules.scan_locks) {
        notes.push(format!("{} {locks}", write.kind.name()));
    }
    Diagnostic {
        severity: Severity::Warning,
        code: "full-scan",
        message,
        notes,
        tables: scan
            .rels
            .iter()
            .flat_map(|r| &tables[r.0])
            .cloned()
            .collect(),
        ignored: None,
        suggestion: None,
    }
}

pub fn analyze(statement: &Statement, catalog: &Catalog) -> Vec<Diagnostic> {
    let cx = Context {
        catalog,
        relations: &statement.relations,
    };
    let mut out = Reporter {
        cx,
        statement,
        found: vec![],
        tables: statement.tables(),
        visited: vec![],
        scanned: BTreeSet::new(),
    };
    out.query(&statement.root);
    if let Some(write) = &statement.write {
        out.write(write);
    }
    out.repeated();
    for text in &statement.ignored {
        let message = format!("`{text}` was read but has no effect on this analysis");
        out.add(
            Severity::Info,
            "not-modelled",
            BTreeSet::new(),
            message,
            vec![],
        );
    }
    out.found
}

struct Reporter<'a> {
    cx: Context<'a>,
    statement: &'a Statement,
    found: Vec<Diagnostic>,
    /// Those behind each relation.
    tables: Vec<BTreeSet<String>>,
    visited: Vec<BTreeSet<RelId>>,
    /// Tables of the current query that no condition narrows by an index.
    scanned: BTreeSet<RelId>,
}

struct Arrival<'a> {
    order: Order,
    sort: &'a [SortKey],
    aggregates: Vec<(&'a Vec<Expr>, bool)>,
    windows: Vec<Expr>,
    source: &'a Op,
    facts: Facts,
}

/// Whether rows can arrive in the needed order without sorting them all first.
enum Order {
    Index {
        rel: RelId,
        index: String,
    },
    /// Nothing to order by.
    Free,
    Blocked(String),
    Undecided(String),
}

impl Reporter<'_> {
    /// `about` are the tables that would have to be small for this not to matter.
    fn add(
        &mut self,
        severity: Severity,
        code: &'static str,
        about: BTreeSet<String>,
        message: String,
        notes: Vec<String>,
    ) {
        // Two subqueries can each have an unbounded LIMIT, and `diff` counts them.
        let same = |d: &Diagnostic| d.code == code && d.message == message && d.tables == about;
        if code == "limit-not-bounding" || !self.found.iter().any(same) {
            self.found.push(Diagnostic {
                severity,
                code,
                message,
                notes,
                tables: about,
                ignored: None,
                suggestion: None,
            });
        }
    }

    /// Once for each row of another query, as a rule.
    fn repeated(&mut self) {
        let Some(runs) = self.statement.runs.filter(|r| r.count >= REPEATED) else {
            return;
        };
        let message = format!("runs {} times in a row", runs.count);
        // The same page can have several tests.
        let (severity, note) = if runs.same {
            let note = "the values are the same each time, so the first result can be kept";
            (Severity::Info, note)
        } else {
            let note = "each time with other values; if these are the rows of another query, a join or \
                        IN (...) can read all of them at once";
            (Severity::Warning, note)
        };
        let tables = self.tables.iter().flatten().cloned().collect();
        self.add(
            severity,
            "repeated-query",
            tables,
            message,
            vec![note.into()],
        );
    }

    fn behind(&self, rels: impl IntoIterator<Item = RelId>) -> BTreeSet<String> {
        let tables = rels.into_iter().flat_map(|r| &self.tables[r.0]);
        tables.cloned().collect()
    }

    /// The tables whose columns an expression reads.
    fn read_by(&self, expr: &Expr) -> BTreeSet<String> {
        self.behind(expr.columns().into_iter().map(|c| c.rel))
    }

    fn database(&self) -> &'static str {
        self.cx.catalog.rules.name
    }

    fn show(&self, expr: &Expr) -> String {
        print::expr(expr, self.cx.relations)
    }

    fn name(&self, rel: RelId) -> &str {
        &self.cx.relations[rel.0].name
    }

    /// What ON CONFLICT asks for and the table does not have.
    fn conflict(&self, write: &Write, table: &Table) -> Option<String> {
        match write.conflict.as_ref()? {
            Conflict::Constraint(name) => {
                let known = |i: &Index| i.unique && i.name.eq_ignore_ascii_case(name);
                // Exclusion constraints are not read, so their names are not known.
                (!table.indexes.iter().any(known) && !table.constraints.contains(name))
                    .then(|| format!("ON CONFLICT names constraint `{name}`, which does not exist"))
            }
            Conflict::Columns(columns, condition) => {
                let wanted: BTreeSet<String> = columns.iter().cloned().collect();
                let rowid = ["rowid", "oid", "_rowid_"];
                if self.cx.catalog.rules.is_sqlite()
                    && matches!(columns.as_slice(), [c] if rowid.contains(&c.as_str()))
                {
                    return None;
                }
                let fits = |i: &Index| {
                    // `UNIQUE (k COLLATE NOCASE)` answers to `k`.
                    let bare = |key: &str| match key.strip_prefix("collate_") {
                        Some(rest)
                            if self.cx.catalog.rules.is_sqlite()
                                || self.cx.catalog.rules.is_postgres() =>
                        {
                            let inner = rest.split_once('(').map_or(rest, |(_, r)| r);
                            inner.trim_end_matches(')').to_string()
                        }
                        _ => key.to_string(),
                    };
                    let keys: BTreeSet<_> = i.seek.iter().map(|s| bare(&s.key)).collect();
                    let covered = match (&i.predicate, condition) {
                        (None, _) => true,
                        (Some(own), Some(given)) => print::key(own) == print::key(given),
                        (Some(_), None) => false,
                    };
                    i.unique && keys == wanted && covered
                };
                let missing = !table.indexes.iter().any(fits);
                missing.then(|| {
                    format!(
                        "ON CONFLICT needs a unique index on ({})",
                        columns.join(", ")
                    )
                })
            }
        }
    }

    fn write(&mut self, write: &Write) {
        for column in &write.columns {
            self.expr(column, false);
        }
        let kind = write.kind.name();
        if let Some(view) = &write.refused {
            let message = format!("{kind} cannot write through view `{view}`");
            let notes = vec![format!("{} rejects this statement", self.database())];
            self.add(
                Severity::Warning,
                "read-only-view",
                BTreeSet::from([view.clone()]),
                message,
                notes,
            );
            return;
        }
        let written: BTreeSet<String> = write.tables.iter().cloned().collect();
        let every: Vec<&str> = match (write.kind, write.tables.as_slice()) {
            (WriteKind::Insert | WriteKind::Replace, [table]) if write.columns.is_empty() => {
                let table = self.cx.catalog.table(table);
                let columns = table.into_iter().flat_map(|t| &t.columns);
                let skips = self.cx.catalog.rules.skips_generated;
                // A rowversion is counted, unlike other generated columns.
                let listed = |c: &&Column| {
                    !skips || c.data_type == "timestamp" || !(c.generated || c.identity)
                };
                columns.filter(listed).map(|c| c.name.as_str()).collect()
            }
            _ => vec![],
        };
        let named = write
            .columns
            .iter()
            .map(|c| c.as_column().map(|c| c.name.as_str()));
        // `INSERT INTO t () VALUES ()` gives nothing at all.
        let count = write.width.unwrap_or(every.len());
        let implied = every.iter().map(|c| Some(*c)).take(count);
        let given: Vec<Option<&str>> = named.chain(implied).collect();
        for (i, name) in given.iter().enumerate() {
            let Some(name) = name else { continue };
            let mut tables = write.tables.iter().filter_map(|t| self.cx.catalog.table(t));
            let generated = tables.any(|t| t.column(name).is_some_and(|c| c.generated));
            // MariaDB only warns about it then.
            let lenient = write.ignore && self.cx.catalog.rules.engine == Engine::MariaDb;
            if generated && !lenient && !write.overriding && !write.defaulted.contains(&i) {
                let message = format!("{kind} sets the generated column `{name}`");
                let notes = vec![format!("{} rejects any value but DEFAULT", self.database())];
                self.add(
                    Severity::Warning,
                    "generated-column",
                    written.clone(),
                    message,
                    notes,
                );
            }
        }
        if !matches!(write.kind, WriteKind::Insert | WriteKind::Replace) {
            return;
        }
        let catalog = self.cx.catalog;
        let Some((name, table)) = write
            .tables
            .first()
            .and_then(|name| Some((name, catalog.table(name)?)))
        else {
            let name = write.tables.first().map_or("?", |n| n.as_str());
            let message = if catalog.views.contains_key(name) {
                format!("what a write to view `{name}` does is not known")
            } else {
                format!("table `{name}` is not in the schema")
            };
            self.add(
                Severity::Unknown,
                "not-understood",
                written,
                message,
                vec![],
            );
            return;
        };
        let expected = match write.columns.len() {
            0 => every.len(),
            named => named,
        };
        // Without a column list the rest gets its default.
        let short = self.cx.catalog.rules.short_insert && write.columns.is_empty();
        let fits = |w: usize| w == expected || (short && w < expected);
        if let Some(width) = write.width.filter(|w| !fits(*w) && *w > 0) {
            let message = format!("{kind} gives {width} values for {expected} columns");
            let notes = vec![format!("{} rejects this statement", self.database())];
            self.add(
                Severity::Warning,
                "missing-value",
                written.clone(),
                message,
                notes,
            );
        }
        if let Some(problem) = self.conflict(write, table) {
            let notes = vec![format!("{} rejects this statement", self.database())];
            self.add(
                Severity::Warning,
                "missing-index",
                written.clone(),
                problem,
                notes,
            );
        }
        let short = short && write.width.is_some_and(|w| w < expected);
        let complete = write.columns.is_empty() && write.width != Some(0) && !short;
        if write.ignore || complete || table.filled_by_trigger {
            return;
        }
        for c in table.columns.iter().filter(|c| c.is_required()) {
            if !given.contains(&Some(c.name.as_str())) && !write.supplied.contains(&c.name) {
                let message = format!("{kind} gives no value for `{name}.{}`", c.name);
                let notes = vec![self.cx.catalog.rules.required_column.into()];
                self.add(
                    Severity::Warning,
                    "missing-value",
                    written.clone(),
                    message,
                    notes,
                );
            }
        }
    }

    fn query(&mut self, root: &Op) {
        // `ORDER BY alias` repeats the expression, and with it any subquery inside.
        let rels = root.relations();
        if !rels.is_empty() && self.visited.contains(&rels) {
            return;
        }
        self.visited.push(rels);
        let (op, nullified) = simplify_joins(root, &self.cx);
        self.limit(&op);
        self.numbered(&op);
        self.aggregate(&op);
        let scanned = self.full_scans(&op);
        let around = std::mem::replace(&mut self.scanned, scanned);
        // Another use of the same CTE may need what looks redundant in this one.
        let shared = self.cx.is_shared(&op);
        for n in nullified.into_iter().filter(|_| !shared) {
            let message = format!(
                "LEFT JOIN on `{}` behaves as an INNER JOIN",
                self.name(n.rel)
            );
            let notes = vec![
                format!("`{}` is never true for a row without a match", n.predicate),
                "if unmatched rows should be kept, move that condition into ON".into(),
            ];
            self.add(
                Severity::Warning,
                "outer-join-nullified",
                self.behind([n.rel]),
                message,
                notes,
            );
        }
        op.walk(&mut |op| {
            for query in op.derived() {
                self.query(query);
            }
            if let Op::Unknown { reason, .. } = op {
                self.add(
                    Severity::Unknown,
                    "not-understood",
                    BTreeSet::new(),
                    reason.clone(),
                    vec![],
                );
            }
            if let Op::Scan { rel } = op
                && self.cx.table(*rel).is_none()
            {
                let table = self.cx.relations[rel.0].table.as_deref().unwrap_or("?");
                let message = format!("table `{table}` is not in the schema");
                self.add(
                    Severity::Unknown,
                    "not-understood",
                    self.behind([*rel]),
                    message,
                    vec![],
                );
            }
            if let Op::Scan { rel } = op
                && let Some(table) = self.cx.table(*rel)
            {
                for hint in &self.cx.relations[rel.0].index_hints {
                    let known = |i: &Index| i.name.eq_ignore_ascii_case(hint);
                    if !table.indexes.iter().any(known) {
                        let message = format!("index hint names `{hint}`, which does not exist");
                        let notes = vec![format!("{} rejects this query", self.database())];
                        self.add(
                            Severity::Warning,
                            "missing-index",
                            self.behind([*rel]),
                            message,
                            notes,
                        );
                    }
                }
            }
            let filters = matches!(op, Op::Filter { .. } | Op::Join { .. });
            for expr in op.exprs() {
                expr.walk(&mut |e| self.expr(e, filters));
            }
        });
        self.scanned = around;
    }

    /// How much it matters that no index serves this condition: little if
    /// another one narrows the table already.
    fn urgency(&self, condition: &Expr) -> Severity {
        let mut rels = condition.columns().into_iter().map(|c| c.rel);
        match rels.any(|r| self.scanned.contains(&r)) {
            true => Severity::Warning,
            false => Severity::Info,
        }
    }

    /// PostgreSQL has no operator between unrelated types.
    fn types(&mut self, left: &Expr, right: &Expr) {
        let (l, r) = (
            access::type_of(left, &self.cx),
            access::type_of(right, &self.cx),
        );
        let fits = match (l, r) {
            (Some(Other::Column(own)), Some(other)) | (Some(other), Some(Other::Column(own))) => {
                (self.cx.catalog.rules.compares)(own, other)
            }
            _ => true,
        };
        if !fits {
            let (l, r) = (self.show(left), self.show(right));
            let message = format!("`{l}` and `{r}` have types that do not compare");
            let notes = vec![format!("{} rejects this query", self.database())];
            let about = &self.read_by(left) | &self.read_by(right);
            self.add(Severity::Warning, "type-mismatch", about, message, notes);
        }
    }

    /// A column that has to be converted to be compared, which rules out its
    /// index. PostgreSQL rejects most of these instead.
    fn conversion(&mut self, column: &Expr, other: &Expr) {
        let Some(c) = column.as_column() else { return };
        let (Some(own), Some(with)) = (self.cx.class(c), access::type_of(other, &self.cx)) else {
            return;
        };
        let rules = self.cx.catalog.rules;
        if (rules.index_serves)(own, with) || !(rules.compares)(own, with) {
            return;
        }
        let what = match with {
            Other::Number(_) | Other::Boolean => "a number",
            Other::WideText => "nvarchar",
            Other::Timestamp | Other::ZonedTimestamp => "a timestamp",
            Other::Column(TypeClass::Named(n)) if n.starts_with("timestamp") => "a timestamp",
            Other::Column(TypeClass::Integer | TypeClass::Decimal) => "a number",
            Other::Column(TypeClass::String(c)) if c.starts_with(WIDE) => "nvarchar",
            // Whether two collations compare at all depends on more than this.
            Other::Column(TypeClass::String(_)) => return,
            _ => "another type",
        };
        let message = format!(
            "`{}` is converted to {what} before it is compared",
            self.show(column)
        );
        let notes = vec![
            format!("an index on it cannot look up `{}`", self.show(other)),
            "compare it with a value of its own type".into(),
        ];
        self.add(
            Severity::Warning,
            "converted-column",
            self.read_by(column),
            message,
            notes,
        );
    }

    fn expr(&mut self, expr: &Expr, filters: bool) {
        if filters && !self.cx.catalog.rules.is_postgres() {
            match expr {
                Expr::Compare { left, right, .. } => {
                    self.conversion(left, right);
                    self.conversion(right, left);
                }
                Expr::InList { arg, list } => list.iter().for_each(|e| self.conversion(arg, e)),
                Expr::InQuery { arg, query } => {
                    if let Some(first) = access::first_output(query) {
                        self.conversion(arg, first);
                    }
                }
                _ => {}
            }
        }
        if !self.cx.catalog.rules.is_mysql() {
            match expr {
                Expr::Compare { left, right, .. } => self.types(left, right),
                Expr::InList { arg, list } => list.iter().for_each(|e| self.types(arg, e)),
                Expr::Between { arg, low, high } => {
                    self.types(arg, low);
                    self.types(arg, high);
                }
                _ => {}
            }
        }
        match expr {
            Expr::Unknown { reason, sql } => {
                let message = format!("{reason}: `{sql}`");
                self.add(
                    Severity::Unknown,
                    "not-understood",
                    BTreeSet::new(),
                    message,
                    vec![],
                );
            }
            Expr::Call { name, args } if name == MATCH => self.full_text(args, false),
            Expr::Call { name, args } if name == MATCH_BOOLEAN => self.full_text(args, true),
            Expr::Scalar { query } => self.correlated(query),
            Expr::Or { args } if filters => self.or(expr, args),
            Expr::Like { arg, pattern } if filters && arg.as_column().is_some() => {
                if pattern.starts_with_wildcard() {
                    self.pattern(expr, arg, "a pattern that starts with a wildcard");
                }
            }
            Expr::Regexp { arg, .. } if filters && arg.as_column().is_some() => {
                self.pattern(expr, arg, "a regular expression");
            }
            Expr::Compare { left, right, .. } if filters => {
                for (side, other) in [(left, right), (right, left)] {
                    let seeks =
                        |name: &str| self.cx.catalog.rules.seeking_functions.contains(&name);
                    let searches = |name: &str| [MATCH, MATCH_BOOLEAN].contains(&name);
                    let wrapped = matches!(&**side, Expr::Call { name, .. } if name != ROW && !searches(name) && !seeks(name))
                        && !self.has_expression_index(side);
                    if wrapped && !side.columns().is_empty() && other.columns().is_empty() {
                        let message = format!("`{}` cannot use a plain index", self.show(expr));
                        let notes = vec![
                            "the column is wrapped in an expression; compare the bare column \
                             with a computed range instead"
                                .into(),
                        ];
                        // An index further on in the same lookup counts as well.
                        let indexed = side.columns().iter().any(|c| {
                            let indexes = self.cx.table(c.rel).into_iter().flat_map(|t| &t.indexes);
                            indexes.flat_map(|i| &i.seek).any(|s| s.key == c.name)
                        });
                        let urgency = if indexed {
                            Severity::Warning
                        } else {
                            self.urgency(expr)
                        };
                        self.add(
                            urgency,
                            "wrapped-column",
                            self.read_by(side),
                            message,
                            notes,
                        );
                    }
                }
            }
            _ => {}
        }
        if let Some(query) = expr.subquery() {
            self.query(query);
        }
    }

    /// MATCH (a, b) AGAINST needs an index on exactly these columns.
    fn full_text(&mut self, columns: &[Expr], boolean: bool) {
        let columns: Option<Vec<&ColumnRef>> = columns.iter().map(Expr::as_column).collect();
        let Some(columns) = columns else { return };
        let Some(table) = columns.first().and_then(|c| self.cx.table(c.rel)) else {
            return;
        };
        // MyISAM searches in boolean mode without one.
        if boolean && table.myisam {
            return;
        }
        let wanted: BTreeSet<&String> = columns.iter().map(|c| &c.name).collect();
        let mut indexes = table.fulltext.iter();
        if !indexes.any(|i| i.iter().collect::<BTreeSet<_>>() == wanted) {
            let names: Vec<&str> = wanted.iter().map(|n| n.as_str()).collect();
            let message = format!("no FULLTEXT index is on exactly ({})", names.join(", "));
            let notes = vec![format!("{} rejects this query", self.database())];
            let about = self.behind(columns.iter().map(|c| c.rel));
            self.add(Severity::Warning, "missing-index", about, message, notes);
        }
    }

    /// `ORDER BY place <-> point` can come from a GiST index on `place`.
    fn has_search_index(&self, expr: &Expr) -> bool {
        expr.columns().iter().any(|c| {
            let indexes = self.cx.table(c.rel).into_iter().flat_map(|t| &t.indexes);
            let mut search = indexes.filter(|i| i.method == Method::Search);
            search.any(|i| i.seek.iter().any(|s| s.key == c.name))
        })
    }

    fn has_expression_index(&self, expr: &Expr) -> bool {
        let key = print::key(expr);
        expr.columns().iter().any(|c| {
            let indexes = self.cx.table(c.rel).into_iter().flat_map(|t| &t.indexes);
            indexes.flat_map(|i| &i.seek).any(|s| s.key == key)
        })
    }

    fn pattern(&mut self, expr: &Expr, arg: &Expr, what: &str) {
        let mut notes = vec![format!(
            "{what} cannot narrow a B-tree range, so it is evaluated on every row the other \
             conditions leave"
        )];
        if matches!(expr, Expr::Regexp { .. }) {
            notes.push("each evaluation is also far costlier than a comparison".into());
        }
        if let Some(c) = arg.as_column()
            && let Some(table) = self.cx.table(c.rel)
            && table.fulltext.iter().any(|f| *f == [c.name.clone()])
        {
            notes.push(format!(
                "`{}` has a FULLTEXT index; consider MATCH ... AGAINST",
                c.name
            ));
        }
        let message = format!("`{}` cannot use a plain index", self.show(expr));
        self.add(
            self.urgency(expr),
            "unindexable-pattern",
            self.read_by(arg),
            message,
            notes,
        );
    }

    fn or(&mut self, expr: &Expr, args: &[Expr]) {
        let branches: Vec<Columns> = args.iter().map(indexable_columns).collect();
        let shared = branches
            .iter()
            .cloned()
            .reduce(|a, b| &a & &b)
            .unwrap_or_default();
        if !shared.is_empty() {
            return;
        }
        let leads = |c: &ColumnRef| {
            let indexes = self.cx.table(c.rel).into_iter().flat_map(|t| &t.indexes);
            indexes
                .filter_map(|i| i.seek.first())
                .any(|p| p.key == c.name)
        };
        let rels: BTreeSet<RelId> = expr.columns().iter().map(|c| c.rel).collect();
        let mergeable = rels.len() == 1 && branches.iter().all(|b| b.iter().any(leads));
        let (severity, note) = if mergeable {
            let note = "each branch has its own index, so index_merge is the best available plan";
            (Severity::Info, note)
        } else {
            let note =
                "not every branch has an index, so this only filters rows after they are read";
            (self.urgency(expr), note)
        };
        let columns: Vec<String> = branches
            .iter()
            .map(|b| {
                let names: Vec<_> = b
                    .iter()
                    .map(|c| print::column(c, self.cx.relations))
                    .collect();
                if names.is_empty() {
                    "(none)".into()
                } else {
                    names.join(", ")
                }
            })
            .collect();
        let message = format!("OR over different columns: {}", columns.join(" | "));
        self.add(
            severity,
            "or-across-columns",
            self.behind(rels),
            message,
            vec![note.into()],
        );
    }

    fn correlated(&mut self, query: &Op) {
        let outer = query.outer_columns();
        if outer.is_empty() {
            return;
        }
        let (query, _) = simplify_joins(query, &self.cx);
        let source = query.source();
        let facts = Facts::of(source, &self.cx);
        let fixed = facts.closure(&outer);
        let index = source.relations().into_iter().find_map(|rel| {
            let index = self.cx.table(rel)?.indexes.iter().find(|i| {
                let first = i.seek.first().map(|p| ColumnRef {
                    rel,
                    name: p.key.clone(),
                });
                first.is_some_and(|c| fixed.contains(&c))
            })?;
            Some((rel, index.name.clone()))
        });
        let names: Vec<_> = outer
            .iter()
            .map(|c| print::column(c, self.cx.relations))
            .collect();
        let message = format!("subquery runs again for each `{}`", names.join("`, `"));
        let (severity, note) = match index {
            Some((rel, index)) => (
                Severity::Info,
                format!("each run can look up `{}` by {index}", self.name(rel)),
            ),
            None => (
                Severity::Warning,
                "no index starts with the correlated column".into(),
            ),
        };
        self.add(
            severity,
            "correlated-subquery",
            self.behind(source.all_relations()),
            message,
            vec![note],
        );
    }

    fn aggregate(&mut self, op: &Op) {
        let mut found = None;
        op.walk(&mut |op| {
            if let Op::Aggregate {
                input,
                keys,
                distinct,
                grouping,
                always,
                ..
            } = op
            {
                found = Some((input, keys, *distinct, *grouping, *always));
            }
        });
        // `walk` goes top down, so this is the innermost one, whose input is plain rows.
        let Some((input, keys, distinct, grouping, always)) = found else {
            return;
        };
        let facts = Facts::of(input, &self.cx);
        let columns: Columns = keys.iter().filter_map(|k| k.as_column().cloned()).collect();
        let clause = if distinct { "DISTINCT" } else { "GROUP BY" };

        let rules = self.cx.catalog.rules;
        // Which queries the database accepts, instead of which make sense.
        let strict = rules.is_postgres() || rules.is_sqlserver() || rules.is_oracle();
        // `unnest` and its like repeat a row for each element.
        let mut multiplied = keys.iter().any(|k| self.cx.catalog.may_multiply(k));
        op.walk(&mut |op| {
            if let Op::Project { .. } = op {
                multiplied |= op.exprs().iter().any(|e| self.cx.catalog.may_multiply(e));
            }
        });
        let redundant = !multiplied
            && grouping.is_plain()
            && !keys.is_empty()
            && facts.is_unique(&columns, input, &self.cx);
        if redundant && !self.cx.is_shared(input) {
            let message = format!("{clause} does nothing: every group has exactly one row");
            let mut notes = vec!["proved from the unique keys and the join conditions".into()];
            if !distinct {
                notes.push("without it, max(x), min(x) and sum(x) are just x".into());
            }
            self.add(
                Severity::Warning,
                "redundant-aggregate",
                self.behind(input.relations()),
                message,
                notes,
            );
        }
        // PostgreSQL wants every column grouped even then.
        if distinct || (redundant && !strict) {
            return;
        }
        // Next to a single min or max, SQLite takes the other columns from the
        // row that has it.
        let mut extremes = vec![];
        op.walk(&mut |op| {
            if let Op::Aggregate { aggregates, .. } = op {
                extremes.extend(aggregates.iter().map(
                    |a| matches!(a, Expr::Aggregate { func, .. } if func == "min" || func == "max"),
                ));
            }
        });
        if rules.is_sqlite() && extremes.iter().filter(|e| **e).count() == 1 {
            return;
        }
        let fixed = if !rules.group_by_key {
            columns.clone()
        } else if strict {
            // A key that some totals leave out fixes nothing there.
            let whole = keys
                .iter()
                .take(always)
                .filter_map(|k| k.as_column().cloned());
            &self.fixed_by_primary_keys(&whole.collect(), input) | &columns
        } else if grouping.has_totals() {
            let whole = keys
                .iter()
                .take(always)
                .filter_map(|k| k.as_column().cloned());
            &facts.closure(&whole.collect()) | &columns
        } else {
            facts.closure(&columns)
        };
        let mut loose = BTreeSet::new();
        // Oracle leaves out of ORDER BY what WHERE compares with a value.
        let fixes = |column: &Expr, value: &Expr| match value.columns().is_empty() {
            true => column.as_column().cloned(),
            false => None,
        };
        let direct = |e: &&Expr| match e {
            Expr::Compare {
                op: CompareOp::Eq,
                left,
                right,
            } => fixes(left, right).or_else(|| fixes(right, left)),
            Expr::InList { arg, list } if list.len() == 1 => fixes(arg, &list[0]),
            _ => None,
        };
        let settled = match rules.is_oracle() && !grouping.has_totals() {
            true => {
                let own = match &**input {
                    Op::Filter { predicate, .. } => predicate.conjuncts(),
                    _ => vec![],
                };
                &fixed | &own.iter().filter_map(direct).collect()
            }
            false => fixed.clone(),
        };
        op.walk(&mut |op| {
            if let Op::Project { .. } | Op::Sort { .. } = op {
                let fixed = match op {
                    Op::Sort { .. } => &settled,
                    _ => &fixed,
                };
                for expr in op.exprs() {
                    ungrouped(expr, keys, fixed, &self.cx, &mut loose);
                }
            }
        });
        // Columns of an enclosing query are constant here.
        let own = input.relations();
        for c in loose.into_iter().filter(|c| own.contains(&c.rel)) {
            let name = print::column(&c, self.cx.relations);
            let message = if !rules.group_by_key {
                format!("`{name}` is not in {clause}")
            } else if strict {
                format!("`{name}` is neither grouped nor fixed by a grouped primary key")
            } else {
                format!("`{name}` is not determined by {clause}, so its value is arbitrary")
            };
            let notes = vec![self.cx.catalog.rules.ungrouped.into()];
            self.add(
                Severity::Warning,
                "arbitrary-value",
                self.behind([c.rel]),
                message,
                notes,
            );
        }
    }

    /// Lookups that nothing keeps from going through all partitions.
    fn every_partition(&mut self, op: &Op, block: &access::Block, scanned: &BTreeSet<RelId>) {
        for rel in block.tables.iter().map(|t| t.rel) {
            let Some(table) = self.cx.table(rel) else {
                continue;
            };
            if table.partitions < 2 || table.partition_by.is_empty() || scanned.contains(&rel) {
                continue;
            }
            // Any condition may tell some partitions apart, even one that no index serves.
            let mut told = false;
            op.walk(&mut |op| {
                let condition = match op {
                    Op::Filter { predicate, .. } => Some(predicate),
                    Op::Join { on, .. } => on.as_ref(),
                    _ => None,
                };
                let columns = condition.map(|c| c.columns()).unwrap_or_default();
                told |= columns
                    .iter()
                    .any(|c| c.rel == rel && table.partition_by.contains(&c.name));
            });
            let starts = |s: &&access::Seek| {
                let first = |i: &Index| i.seek.first().is_some_and(|p| p.key == s.column.name);
                s.column.rel == rel && s.kind.narrows() && table.indexes.iter().any(first)
            };
            let seeks: Vec<_> = block.seeks.iter().filter(starts).collect();
            if told || seeks.is_empty() {
                continue;
            }
            let name = &self.cx.relations[rel.0].name;
            let message = format!(
                "`{name}` is looked up in each of its {} partitions",
                table.partitions
            );
            let mut notes = vec![format!(
                "no condition on {}, which decides about the partition",
                table
                    .partition_by
                    .iter()
                    .map(|c| format!("`{c}`"))
                    .collect::<Vec<_>>()
                    .join(" or ")
            )];
            if seeks.iter().all(|s| !s.sources.is_empty()) {
                notes.push("this repeats for every row that it is joined to".into());
            }
            self.add(
                Severity::Warning,
                "every-partition",
                self.behind([rel]),
                message,
                notes,
            );
        }
    }

    /// Reports them and returns their tables.
    fn full_scans(&mut self, op: &Op) -> BTreeSet<RelId> {
        let block = access::of_block(op, &self.cx);
        let every = block.scans.iter().flat_map(|s| s.rels.clone()).collect();
        self.every_partition(op, &block, &every);
        let scans = block.scans;
        let found = scans.iter().filter(|s| s.avoidable);
        let found = found.flat_map(|s| s.rels.clone()).collect();
        for scan in scans {
            if scan.avoidable {
                let d = full_scan(&scan, self.statement, self.cx.catalog.rules);
                self.add(d.severity, d.code, d.tables, d.message, d.notes);
            }
        }
        found
    }

    /// PostgreSQL looks at primary keys only, one table at a time.
    fn fixed_by_primary_keys(&self, grouped: &Columns, input: &Op) -> Columns {
        let mut fixed = grouped.clone();
        for rel in input.relations() {
            let Some(table) = self.cx.table(rel) else {
                continue;
            };
            let has = |name: &str| {
                grouped.contains(&ColumnRef {
                    rel,
                    name: name.to_string(),
                })
            };
            if table
                .primary()
                .is_some_and(|p| p.parts.iter().all(|c| has(&c.column)))
            {
                fixed.extend(table.columns.iter().map(|c| ColumnRef {
                    rel,
                    name: c.name.clone(),
                }));
            }
        }
        fixed
    }

    fn limit(&mut self, op: &Op) {
        let (outputs, op) = outputs(op);
        let Op::Limit { input, count, .. } = op else {
            return;
        };
        let limit = format!("LIMIT {}", self.show(count));
        let Arrival {
            order,
            sort,
            aggregates,
            windows,
            source,
            facts,
        } = self.arrival(input, &outputs);
        let reason = match order {
            Order::Free | Order::Index { .. } => return,
            Order::Undecided(reason) => {
                let message = format!("cannot tell whether {limit} bounds the rows read");
                self.add(
                    Severity::Unknown,
                    "limit-not-bounding",
                    self.behind(op.all_relations()),
                    message,
                    vec![reason],
                );
                return;
            }
            Order::Blocked(reason) => reason,
        };
        let mut notes = vec![reason];
        if let [(keys, distinct)] = aggregates.as_slice() {
            let columns: Columns = keys.iter().filter_map(|k| k.as_column().cloned()).collect();
            let multiplied = keys.iter().any(|k| self.cx.catalog.may_multiply(k));
            let plain = !matches!(&**input, Op::Sort { input, .. } if has_totals(input))
                && !has_totals(input);
            let removable = plain && !keys.is_empty() && !multiplied && !self.cx.is_shared(source);
            if removable && facts.is_unique(&columns, source, &self.cx) {
                let clause = if *distinct { "DISTINCT" } else { "GROUP BY" };
                let sort: Vec<SortKey> = sort.iter().map(ungroup).collect();
                let windows: Vec<&Expr> = windows.iter().collect();
                let left = match windows.as_slice() {
                    [] => self.order(source, &facts, &sort, None),
                    windows => self.windowed(source, &facts, &sort, windows, &[]),
                };
                notes.push(match left {
                    Order::Index { rel, index } => format!(
                        "{clause} is redundant; without it, reading `{}` first through {index} \
                         gives this order and can stop early (check EXPLAIN: the optimizer may \
                         need a join-order hint)",
                        self.name(rel)
                    ),
                    Order::Free => format!("{clause} is redundant; without it, rows can stream"),
                    Order::Blocked(why) | Order::Undecided(why) => {
                        format!("{clause} is redundant, but removing it is not enough: {why}")
                    }
                });
            }
        }
        let message = format!("{limit} does not bound the rows read");
        self.add(
            Severity::Warning,
            "limit-not-bounding",
            self.behind(op.all_relations()),
            message,
            notes,
        );
    }

    /// How the rows of a query without its LIMIT come in.
    /// `outputs` are the expressions on top of it.
    fn arrival<'b>(&self, input: &'b Op, outputs: &[&Expr]) -> Arrival<'b> {
        let (sort, below): (&[SortKey], &Op) = match input {
            Op::Sort { input, keys } => (keys, input),
            other => (&[], other),
        };
        let mut source = below;
        let mut aggregates = vec![];
        let mut plain_group = false;
        let mut grouping: Option<(Grouping, &Vec<Expr>)> = None;
        loop {
            match source {
                Op::Aggregate {
                    input,
                    keys,
                    distinct,
                    aggregates: computed,
                    grouping: how,
                    ..
                } => {
                    if how.has_totals() {
                        grouping = Some((*how, keys));
                    }
                    aggregates.push((keys, *distinct));
                    plain_group = !keys.is_empty() && computed.is_empty();
                    source = input;
                }
                // HAVING, or a WHERE below everything else.
                Op::Filter { input, .. } if has_aggregate(input) => source = input,
                _ => break,
            }
        }
        let facts = Facts::of(source, &self.cx);

        let computed = sort.iter().map(|k| &k.expr).chain(outputs.iter().copied());
        let windows: Vec<&Expr> = computed.flat_map(Expr::windows).collect();
        let order = match aggregates.as_slice() {
            _ if grouping.is_some() => {
                let (how, keys) = grouping.expect("just checked");
                self.with_totals(
                    source,
                    &facts,
                    how,
                    keys,
                    sort.is_empty() && windows.is_empty(),
                )
            }
            _ if !windows.is_empty() => self.windowed(source, &facts, sort, &windows, &aggregates),
            [] => match self.through(source, sort) {
                Some(order) => order,
                None => self.order(source, &facts, sort, None),
            },
            // Rows keep their order while duplicates are removed.
            [(_, distinct)]
                if (*distinct && self.cx.catalog.rules.distinct_stops_early)
                    || (plain_group && self.cx.catalog.rules.group_stops_early) =>
            {
                self.order(source, &facts, sort, None)
            }
            // Sorted by the distinct columns first, duplicates are neighbors.
            [(keys, true)] if starts_with_all(sort, keys) => self.order(source, &facts, sort, None),
            // One row comes out, so the LIMIT asks for nothing.
            [(keys, _)] if keys.is_empty() => Order::Free,
            // The first match is the only distinct row.
            [(keys, true)] if is_single_group(keys, &facts) => Order::Free,
            [(keys, _)] if is_single_group(keys, &facts) => {
                Order::Blocked("there is only one group, and it takes every matching row".into())
            }
            [(keys, _)] => self.order(source, &facts, sort, Some(keys)),
            _ => Order::Blocked("GROUP BY and DISTINCT both have to finish first".into()),
        };
        let order = match (order, self.built_in_full(source)) {
            (Order::Free | Order::Index { .. }, Some(reason)) => Order::Blocked(reason),
            (order, _) => order,
        };
        Arrival {
            order,
            sort,
            aggregates,
            windows: windows.into_iter().cloned().collect(),
            source,
            facts,
        }
    }

    /// How groups come in that have totals between them. `alone` if nothing
    /// sorts them afterwards.
    fn with_totals(
        &self,
        source: &Op,
        facts: &Facts,
        how: Grouping,
        keys: &[Expr],
        alone: bool,
    ) -> Order {
        let clause = if how == Grouping::Rollup {
            "ROLLUP"
        } else {
            "GROUPING SETS"
        };
        if !alone {
            return Order::Blocked(format!("the totals of {clause} are sorted in at the end"));
        }
        // PostgreSQL hashes all rows for the grand total.
        if how == Grouping::Sets || self.cx.catalog.rules.is_postgres() {
            return Order::Blocked(format!("{clause} groups every matching row several times"));
        }
        let keys = keys.iter().map(|k| SortKey {
            expr: k.clone(),
            desc: false,
            nulls_first: !self.cx.catalog.rules.nulls_last,
        });
        self.order(source, facts, &keys.collect::<Vec<_>>(), None)
    }

    /// The order of a subquery with window functions, asked for from outside.
    fn through(&self, source: &Op, sort: &[SortKey]) -> Option<Order> {
        let rules = self.cx.catalog.rules;
        if sort.is_empty() || !(rules.is_postgres() || rules.is_sqlserver() || rules.is_oracle()) {
            return None;
        }
        let mut op = source;
        while let Op::Filter { input, .. } = op {
            op = input;
        }
        let Op::Derived {
            rel,
            queries,
            fence: false,
            ..
        } = op
        else {
            return None;
        };
        let [query] = queries.as_slice() else {
            return None;
        };
        let (outputs, inner) = outputs(query);
        let windowed = outputs.iter().any(|e| !e.windows().is_empty());
        if !windowed || matches!(inner, Op::Limit { .. } | Op::Sort { .. }) {
            return None;
        }
        let names = self.cx.relations[rel.0].columns.as_ref()?;
        let keys = sort.iter().map(|key| {
            let column = key.expr.as_column().filter(|c| c.rel == *rel)?;
            let at = names.iter().position(|n| *n == column.name)?;
            Some(SortKey {
                expr: (*outputs.get(at)?).clone(),
                ..key.clone()
            })
        });
        let sorted = Op::Sort {
            input: Box::new(inner.clone()),
            keys: keys.collect::<Option<_>>()?,
        };
        Some(self.arrival(&sorted, &outputs).order)
    }

    /// How rows come out of window functions, which sort them by partition and
    /// order first unless an index does.
    fn windowed(
        &self,
        source: &Op,
        facts: &Facts,
        sort: &[SortKey],
        windows: &[&Expr],
        aggregates: &[(&Vec<Expr>, bool)],
    ) -> Order {
        let rules = self.cx.catalog.rules;
        let constants = facts.closure(&Columns::new());
        if aggregates.is_empty() && facts.is_unique(&Columns::new(), source, &self.cx) {
            return Order::Free;
        }
        let mut sort = sort.to_vec();
        // SQL Server knows that these count upwards.
        if rules.is_sqlserver()
            && let [key] = sort.as_slice()
            && let Expr::Window {
                func,
                partition,
                order,
                ..
            } = &key.expr
            && ["row_number", "rank", "dense_rank"].contains(&func.as_str())
            && partition.is_empty()
            && !key.desc
        {
            sort = order.clone();
        }
        if let Some(key) = sort.iter().find(|k| !k.expr.windows().is_empty()) {
            let text = self.show(&key.expr);
            return Order::Blocked(format!("every row is needed to sort by `{text}`"));
        }
        let mut orders: Vec<(Vec<SortKey>, usize)> = vec![];
        for window in windows {
            let Expr::Window {
                partition,
                order,
                whole,
                ..
            } = window
            else {
                continue;
            };
            let text = self.show(window);
            let bare = partition.is_empty() && order.is_empty();
            if !rules.windows_use_indexes && !(bare && rules.bare_window_streams) {
                return Order::Blocked(format!(
                    "{} sorts every matching row for `{text}`, whatever the indexes are",
                    rules.name
                ));
            }
            // Oracle keeps all partitions, not only the first.
            let all = partition.iter().all(|p| p.columns().is_subset(&constants));
            if *whole && (all || rules.is_oracle()) {
                return Order::Blocked(format!("`{text}` needs every matching row first"));
            }
            let keys = partition.iter().map(|p| SortKey {
                expr: p.clone(),
                desc: false,
                nulls_first: !rules.nulls_last,
            });
            orders.push((keys.chain(order.iter().cloned()).collect(), partition.len()));
        }
        if rules.is_sqlite() {
            let text = |keys: &[SortKey]| {
                let keys = keys.iter().map(|k| (self.show(&k.expr), k.desc));
                keys.collect::<Vec<_>>()
            };
            let first = text(&orders[0].0);
            let settled = |k: &SortKey| k.expr.columns().is_subset(&constants);
            let asked: Vec<SortKey> = sort.iter().filter(|k| !settled(k)).cloned().collect();
            if orders.iter().any(|(keys, _)| text(keys) != first) {
                return Order::Blocked("SQLite reads all rows for each further window".into());
            }
            if !first.starts_with(&text(&asked)) {
                return Order::Blocked("all rows are sorted again after the window".into());
            }
        }
        orders.push((sort.clone(), 0));
        // One sort serves them all if each is the start of the longest.
        for (keys, _) in &mut orders {
            let mut seen = Columns::new();
            keys.retain(|k| match k.expr.as_column() {
                Some(c) => {
                    let known = facts.closure(&seen).contains(c);
                    seen.insert(c.clone());
                    !known
                }
                None => true,
            });
        }
        orders.sort_by_key(|(keys, _)| std::cmp::Reverse(keys.len()));
        let (longest, fixed) = orders[0].clone();
        // SQL Server takes the columns of a partition in any order.
        if rules.is_sqlserver() {
            for (keys, partition) in &mut orders[1..] {
                let end = (*partition).min(keys.len());
                keys[..end].sort_by_key(|k| {
                    let text = self.show(&k.expr);
                    longest.iter().position(|l| self.show(&l.expr) == text)
                });
            }
        }
        let same = |a: &SortKey, b: &SortKey, turned: bool| {
            self.show(&a.expr) == self.show(&b.expr) && (a.desc != b.desc) == turned
        };
        let mut turned = false;
        for (keys, partition) in &orders[1..] {
            let starts = |turned: bool| {
                let mut pairs = keys.iter().zip(&longest);
                pairs.all(|(a, b)| same(a, b, turned))
            };
            // SQL Server reads a partition in either direction.
            let flexible =
                rules.is_sqlserver() && keys.len() <= fixed.max(*partition) && starts(true);
            // SQLite does all of it again for a second window or a longer sort.
            let batches = rules.is_postgres()
                && keys
                    .first()
                    .zip(longest.first())
                    .is_some_and(|(a, b)| same(a, b, false));
            if !starts(false) && !flexible && !batches {
                let list = |keys: &[SortKey]| {
                    let names = keys.iter().map(|k| self.show(&k.expr));
                    names.collect::<Vec<_>>().join(", ")
                };
                return Order::Blocked(format!(
                    "all matching rows are sorted by `{}` and again by `{}`",
                    list(&longest),
                    list(keys)
                ));
            }
            turned |= flexible && !starts(false);
        }
        let partition = if rules.is_sqlserver() {
            fixed.min(longest.len())
        } else {
            0
        };
        let mut first = None;
        for start in 0..partition.max(1) {
            let mut keys = longest.clone();
            keys[..partition].rotate_left(start);
            for turn in [false, true] {
                if turn && !turned {
                    continue;
                }
                keys[..partition].iter_mut().for_each(|k| {
                    k.desc ^= turn;
                    k.nulls_first ^= turn;
                });
                let order = match aggregates {
                    // PostgreSQL finds duplicates by sorting or hashing all
                    // columns, which takes every row unless the first is in order.
                    [(distinct, true)]
                        if !rules.distinct_stops_early
                            && distinct.first().map(|d| self.show(d))
                                != keys.first().map(|k| self.show(&k.expr)) =>
                    {
                        Order::Blocked("DISTINCT compares every matching row".into())
                    }
                    [] | [(_, true)] => self.order(source, facts, &keys, None),
                    [(group, false)] => self.order(source, facts, &keys, Some(group)),
                    _ => Order::Blocked("GROUP BY and DISTINCT both have to finish first".into()),
                };
                if !matches!(order, Order::Blocked(_)) {
                    return order;
                }
                first.get_or_insert(order);
            }
        }
        first.expect("tried at least once")
    }

    /// `WHERE n <= 10` over a subquery that numbers its rows, the way to page
    /// before OFFSET existed.
    fn numbered(&mut self, op: &Op) {
        let mut queries: BTreeMap<RelId, (&Op, bool)> = BTreeMap::new();
        op.walk(&mut |op| {
            if let Op::Derived {
                rel,
                queries: q,
                fence,
                ..
            } = op
                && let [query] = q.as_slice()
            {
                queries.insert(*rel, (query, *fence));
            }
        });
        let mut found = vec![];
        op.walk(&mut |op| {
            let (predicate, bounded) = match op {
                Op::Filter { predicate, input } => (predicate, input.relations()),
                Op::Join {
                    kind: JoinKind::Inner,
                    on: Some(on),
                    ..
                } => (on, op.relations()),
                // Rows of the left side stay whatever ON says.
                Op::Join {
                    kind: JoinKind::Left,
                    on: Some(on),
                    right,
                    ..
                } => (on, right.relations()),
                _ => return,
            };
            for part in predicate.conjuncts() {
                let (column, bound) = match part {
                    Expr::Compare { op, left, right } => match op {
                        CompareOp::Lt | CompareOp::Le | CompareOp::Eq => (left, right),
                        CompareOp::Gt | CompareOp::Ge => (right, left),
                        _ => continue,
                    },
                    Expr::Between { arg, high, .. } => (arg, high),
                    _ => continue,
                };
                if let Some(c) = column.as_column()
                    && bound.columns().is_empty()
                    && bounded.contains(&c.rel)
                    && let Some((query, fence)) = queries.get(&c.rel)
                {
                    found.push((part, c, *query, *fence));
                }
            }
        });
        // `n > 10 AND n <= 20` has one upper end, but be safe.
        let mut done = BTreeSet::new();
        for (part, column, query, fence) in found {
            let (outputs, inner) = outputs(query);
            let names = self.cx.relations[column.rel.0].columns.as_ref();
            let at = names.and_then(|n| n.iter().position(|n| *n == column.name));
            let Some(Expr::Window {
                func,
                partition,
                whole,
                ..
            }) = at.and_then(|i| outputs.get(i))
            else {
                continue;
            };
            let bounded = matches!(inner, Op::Limit { .. });
            // PostgreSQL knows of every function that only grows.
            let grows = ["rank", "dense_rank", "count"].contains(&func.as_str());
            let ranks = ["rank", "dense_rank"].contains(&func.as_str())
                && self.cx.catalog.rules.is_oracle();
            let counts = func == "row_number"
                || ranks
                || (grows && !whole && self.cx.catalog.rules.is_postgres());
            if !counts || !partition.is_empty() || bounded || !done.insert(column) {
                continue;
            }
            let rules = self.cx.catalog.rules;
            let reason = if fence {
                format!("`{}` is computed in full first", self.name(column.rel))
            } else if !rules.row_number_stops {
                format!("{} numbers every row first; LIMIT can stop", rules.name)
            } else {
                match self.arrival(inner, &outputs).order {
                    Order::Blocked(reason) => reason,
                    _ => continue,
                }
            };
            let message = format!("`{}` does not bound the rows read", self.show(part));
            self.add(
                Severity::Warning,
                "limit-not-bounding",
                self.behind(inner.all_relations()),
                message,
                vec![reason],
            );
        }
    }

    /// Why the first row of `source` has to wait for a derived table.
    fn built_in_full(&self, source: &Op) -> Option<String> {
        let mut reason = None;
        source.walk(&mut |op| {
            let Op::Derived {
                rel,
                queries,
                materialized,
                distinct,
                recursive,
                ..
            } = op
            else {
                return;
            };
            if !materialized {
                // The branches of a UNION, or a subquery that streams.
                // A recursion compares each round with those before it.
                if *distinct && !recursive && !self.cx.catalog.rules.union_stops_early {
                    reason = Some("UNION reads everything to remove duplicates".into());
                }
                if self.cx.catalog.rules.derived_streams {
                    for query in queries {
                        let (outputs, inner) = outputs(query);
                        // A LIMIT inside is judged on its own.
                        if !matches!(inner, Op::Limit { .. })
                            && let Order::Blocked(why) = self.arrival(inner, &outputs).order
                        {
                            reason = Some(format!("in `{}`, {why}", self.name(*rel)));
                        }
                    }
                }
                return;
            }
            let limited = |q: &Op| match q {
                Op::Project { input, .. } => matches!(**input, Op::Limit { .. }),
                other => matches!(other, Op::Limit { .. }),
            };
            // A LIMIT inside is judged on its own.
            if !queries.iter().all(limited) {
                reason = Some(format!("`{}` is built in full first", self.name(*rel)));
            }
        });
        reason
    }

    /// Looks for one index that yields `sort`, followed by `group` in any order.
    /// Without an incremental sort, an index covering only the first few keys does
    /// not help, and neither do keys spread over several tables. MySQL does skip a key from another table that the earlier keys pin down, but
    /// not one from the same table: `id, name` is sorted even if `id` is unique.
    fn order(
        &self,
        source: &Op,
        facts: &Facts,
        sort: &[SortKey],
        group: Option<&Vec<Expr>>,
    ) -> Order {
        let constants = facts.closure(&Columns::new());
        let own = source.relations();
        let settled = |c: &ColumnRef, earlier: &Columns| {
            constants.contains(c)
                || !own.contains(&c.rel)
                || earlier.contains(c)
                || ((self.cx.catalog.rules.sort_knows_keys
                    || earlier.iter().all(|e| e.rel != c.rel))
                    && facts.closure(earlier).contains(c))
        };
        let mut sorted = Columns::new();
        let mut needed: Vec<(ColumnRef, Direction)> = vec![];
        for key in sort {
            if key.expr.has_unknown() {
                return Order::Undecided(format!("`{}` is not understood", self.show(&key.expr)));
            }
            let Some(c) = key.expr.as_column() else {
                if key.expr.columns().is_empty() && !has_aggregate_expr(&key.expr) {
                    continue;
                }
                // An index on the same expression can give this order.
                let nearest =
                    matches!(&key.expr, Expr::Call { .. }) && self.has_search_index(&key.expr);
                if !has_aggregate_expr(&key.expr)
                    && (nearest || self.has_expression_index(&key.expr))
                {
                    return Order::Free;
                }
                let text = self.show(&key.expr);
                return Order::Blocked(format!("every row is needed to sort by `{text}`"));
            };
            if !settled(c, &sorted) {
                needed.push((c.clone(), (key.desc, key.nulls_first)));
                sorted.insert(c.clone());
            }
        }
        if let Some(keys) = group {
            // Reading in this order would scatter the rows of a group.
            let per_group: Columns = keys.iter().flat_map(Expr::columns).collect();
            if let Some((c, _)) = needed.iter().find(|(c, _)| !settled(c, &per_group)) {
                let keys: Vec<_> = keys.iter().map(|k| format!("`{}`", self.show(k))).collect();
                return Order::Blocked(format!(
                    "all matching rows are grouped by {} and then sorted by `{}` before the \
                     first row is returned",
                    keys.join(", "),
                    print::column(c, self.cx.relations)
                ));
            }
        }
        let mut grouped = Columns::new();
        for key in group.into_iter().flatten() {
            if key.has_unknown() {
                return Order::Undecided(format!("`{}` is not understood", self.show(key)));
            }
            match key.as_column() {
                Some(c) if settled(c, &sorted) => {}
                Some(c) => {
                    grouped.insert(c.clone());
                }
                None if key.columns().iter().all(|c| settled(c, &sorted)) => {}
                None => {
                    let text = self.show(key);
                    return Order::Blocked(format!("every row is needed to group by `{text}`"));
                }
            }
        }
        // A group key that the others pin down adds nothing to the grouping.
        for c in grouped.clone() {
            let mut others = &grouped | &sorted;
            others.remove(&c);
            if settled(&c, &others) {
                grouped.remove(&c);
            }
        }
        if needed.is_empty() && grouped.is_empty() {
            return Order::Free;
        }
        if self.cx.catalog.rules.is_oracle()
            && group.is_some()
            && let Some((c, _)) = needed.iter().find(|(_, (desc, _))| *desc)
        {
            let name = print::column(c, self.cx.relations);
            return Order::Blocked(format!(
                "Oracle groups in ascending order, so all groups are sorted by `{name}` again"
            ));
        }

        let all = needed.iter().map(|(c, _)| c).chain(&grouped);
        // A derived table is known to have no index with an order.
        let unknown = |c: &&ColumnRef| {
            self.cx.table(c.rel).is_none() && self.cx.relations[c.rel.0].columns.is_none()
        };
        if let Some(c) = all.clone().find(unknown) {
            let name = self.name(c.rel);
            return Order::Undecided(format!("the indexes of `{name}` are not known"));
        }
        let held = access::held(source);
        let mut skipped = constants.clone();
        if self.cx.catalog.rules.null_skips_key {
            let null = held.iter().filter_map(|(rel, e)| match e {
                Expr::IsNull { arg } => arg.as_column().filter(|c| c.rel == *rel),
                _ => None,
            });
            skipped.extend(null.cloned());
        }
        for rel in source.relations() {
            // A NULL-extended table cannot be the first one read.
            if facts.optional.contains(&rel) {
                continue;
            }
            let Some(table) = self.cx.table(rel) else {
                continue;
            };
            let ordered = table.indexes.iter().filter(|i| i.method.is_ordered());
            for index in ordered.filter(|i| access::holds_all(i, rel, &held, &self.cx)) {
                let mut parts = index.parts.clone();
                if self.cx.catalog.rules.implied_key
                    && index.complete
                    && !std::ptr::eq(index, table.ordering().unwrap_or(index))
                {
                    parts.extend(table.ordering().into_iter().flat_map(|p| p.parts.clone()));
                }
                let parts = parts.into_iter().map(|p| {
                    (
                        ColumnRef {
                            rel,
                            name: p.column,
                        },
                        (p.desc, p.nulls_first),
                    )
                });
                let rules = self.cx.catalog.rules;
                if yields(parts, &needed, &grouped, &skipped, facts, rules) {
                    return Order::Index {
                        rel,
                        index: index.name.clone(),
                    };
                }
            }
        }

        let show = |c: &ColumnRef| format!("`{}`", print::column(c, self.cx.relations));
        let list = |cs: Vec<String>| cs.join(", ");
        let sort_text = list(needed.iter().map(|(c, _)| show(c)).collect());
        let group_text = list(grouped.iter().map(show).collect());
        let tables: BTreeSet<RelId> = all.map(|c| c.rel).collect();
        let why = if tables.len() > 1 {
            "no single index spans them"
        } else {
            "no index gives it"
        };
        Order::Blocked(match (needed.is_empty(), grouped.is_empty()) {
            (false, true) => format!("all matching rows are sorted by {sort_text} first: {why}"),
            (true, false) => format!("all matching rows are grouped by {group_text} first: {why}"),
            _ => format!(
                "all matching rows are grouped by {group_text} and then sorted by {sort_text} \
                 before the first row is returned"
            ),
        })
    }
}

/// What a query computes on top, and the operator below that.
fn outputs(op: &Op) -> (Vec<&Expr>, &Op) {
    let mut op = op;
    let mut found = vec![];
    // Two for INSERT ... SELECT ... ON DUPLICATE KEY UPDATE.
    while let Op::Project { input, items } = op {
        found.extend(items.iter().map(|i| &i.expr));
        op = input;
    }
    (found, op)
}

/// Descending, and NULL first.
type Direction = (bool, bool);

/// Whether an index with `parts` gives the order. With an incremental
/// sort, it is enough that the first key comes in order: the rest is sorted in batches.
fn yields(
    parts: impl Iterator<Item = (ColumnRef, Direction)>,
    needed: &[(ColumnRef, Direction)],
    grouped: &Columns,
    skipped: &Columns,
    facts: &Facts,
    rules: &Rules,
) -> bool {
    let mut needed = needed.iter().peekable();
    let mut grouped = grouped.clone();
    let mut backwards = None;
    let mut started = false;
    for (part, direction) in parts {
        if needed.peek().is_none() && grouped.is_empty() {
            return true;
        }
        let same = facts.equivalents(&part);
        if let Some((c, wanted)) = needed.peek()
            && same.contains(c)
        {
            // Reading backwards turns both around.
            let flip = wanted.0 != direction.0;
            let fits = (wanted.1 != direction.1) == flip;
            if !fits || *backwards.get_or_insert(flip) != flip {
                break;
            }
            needed.next();
            started = true;
        } else if skipped.contains(&part) {
            continue;
        } else if needed.peek().is_none()
            && !same.is_disjoint(&grouped)
            // PostgreSQL groups in the usual order only.
            && (!rules.is_postgres() || direction.0 == direction.1)
        {
            grouped = &grouped - &same;
            started = true;
        } else {
            break;
        }
    }
    (rules.incremental_sort && started) || (needed.peek().is_none() && grouped.is_empty())
}

/// Columns that a predicate restricts in a way an index range could use.
fn indexable_columns(predicate: &Expr) -> Columns {
    let one = |e: &Expr| e.as_column().cloned().into_iter().collect::<Columns>();
    match predicate {
        Expr::Compare {
            op: CompareOp::Ne, ..
        } => Columns::new(),
        Expr::Compare { left, right, .. } => match (left.as_column(), right.as_column()) {
            (Some(_), None) if right.columns().is_empty() => one(left),
            (None, Some(_)) if left.columns().is_empty() => one(right),
            _ => Columns::new(),
        },
        Expr::InList { arg, .. } | Expr::Between { arg, .. } | Expr::IsNull { arg } => one(arg),
        Expr::Like { pattern, .. } if pattern.starts_with_wildcard() => Columns::new(),
        Expr::Like { arg, .. } => one(arg),
        Expr::And { args } => args.iter().flat_map(indexable_columns).collect(),
        Expr::Or { args } => args
            .iter()
            .map(indexable_columns)
            .reduce(|a, b| &a & &b)
            .unwrap_or_default(),
        _ => Columns::new(),
    }
}

/// Collects columns that a grouped query reads without fixing their value.
fn ungrouped(expr: &Expr, keys: &[Expr], fixed: &Columns, cx: &Context, out: &mut Columns) {
    let text = print::expr(expr, cx.relations);
    if expr.subquery().is_none() && keys.iter().any(|k| print::expr(k, cx.relations) == text) {
        return;
    }
    match expr {
        Expr::Aggregate { .. } => {}
        Expr::Call { name, .. } if name == "any_value" => {}
        // Without a schema there are no keys to reason with.
        Expr::Column(c)
            if !fixed.contains(c)
                && (cx.table(c.rel).is_some() || !cx.catalog.rules.group_by_key) =>
        {
            out.insert(c.clone());
        }
        _ => expr
            .children()
            .into_iter()
            .for_each(|e| ungrouped(e, keys, fixed, cx, out)),
    }
}

/// The value of a sort key once its one-row group is gone.
fn ungroup(key: &SortKey) -> SortKey {
    let expr = match &key.expr {
        Expr::Aggregate { func, args, .. }
            if args.len() == 1 && matches!(func.as_str(), "min" | "max") =>
        {
            args[0].clone()
        }
        other => other.clone(),
    };
    SortKey {
        expr,
        desc: key.desc,
        nulls_first: key.nulls_first,
    }
}

/// True if the first sort keys are exactly these columns.
fn starts_with_all(sort: &[SortKey], keys: &[Expr]) -> bool {
    let keys: BTreeSet<Option<&ColumnRef>> = keys.iter().map(Expr::as_column).collect();
    let first = sort.iter().take(keys.len()).map(|k| k.expr.as_column());
    !keys.contains(&None) && first.collect::<BTreeSet<_>>() == keys
}

/// True if every grouping key is pinned to one value.
fn is_single_group(keys: &[Expr], facts: &Facts) -> bool {
    let constants = facts.closure(&Columns::new());
    keys.iter()
        .all(|k| !k.has_unknown() && k.columns().is_subset(&constants))
}

fn has_aggregate(op: &Op) -> bool {
    match op {
        Op::Aggregate { .. } => true,
        Op::Filter { input, .. } => has_aggregate(input),
        _ => false,
    }
}

fn has_totals(op: &Op) -> bool {
    match op {
        Op::Aggregate { grouping, .. } => !grouping.is_plain(),
        Op::Filter { input, .. } => has_totals(input),
        _ => false,
    }
}

fn has_aggregate_expr(expr: &Expr) -> bool {
    let mut found = false;
    expr.walk(&mut |e| found |= matches!(e, Expr::Aggregate { .. }));
    found
}
