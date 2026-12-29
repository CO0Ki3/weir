//! Turns the statements of a script into logical plans.

use crate::catalog::{Catalog, Column, Table, TypeClass, View};
use crate::chunk::{EXPRESSION, split_statements};
use crate::plan::*;
use crate::rules::{Engine, Rules};
use sqlparser::ast::{self, BinaryOperator as Bin, SetExpr, TableFactor, UnaryOperator};
use std::collections::{BTreeMap, BTreeSet};

const AGGREGATES: &[&str] = &[
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "group_concat",
    "bit_and",
    "bit_or",
    "bit_xor",
    "std",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "var_pop",
    "var_samp",
    "variance",
    "json_arrayagg",
    "json_objectagg",
    // PostgreSQL
    "string_agg",
    "array_agg",
    "json_agg",
    "jsonb_agg",
    "json_object_agg",
    "jsonb_object_agg",
    "bool_and",
    "bool_or",
    "every",
    "percentile_cont",
    "percentile_disc",
    "mode",
    "rank",
    "dense_rank",
    "percent_rank",
    "cume_dist",
    "covar_pop",
    "covar_samp",
    "regr_avgx",
    "regr_avgy",
    "regr_count",
    "regr_intercept",
    "regr_r2",
    "regr_slope",
    "regr_sxx",
    "regr_sxy",
    "regr_syy",
    "xmlagg",
    "range_intersect_agg",
    "json_agg_strict",
    "jsonb_agg_strict",
    "json_object_agg_strict",
    "jsonb_object_agg_strict",
    "json_object_agg_unique",
    "jsonb_object_agg_unique",
    "json_object_agg_unique_strict",
    "jsonb_object_agg_unique_strict",
    "corr",
    "range_agg",
    // SQL Server
    "count_big",
    "stdev",
    "stdevp",
    "var",
    "varp",
    "checksum_agg",
    "approx_count_distinct",
    "grouping",
    "grouping_id",
    // SQLite
    "json_group_array",
    "json_group_object",
    "jsonb_group_array",
    "jsonb_group_object",
    "total",
    "median",
    // Oracle
    "stats_mode",
    "collect",
    "listagg",
    "approx_median",
    "approx_percentile",
    "bit_and_agg",
    "bit_or_agg",
    "bit_xor_agg",
    "boolean_and_agg",
    "boolean_or_agg",
    "checksum",
    "corr_s",
    "corr_k",
    "wm_concat",
    "group_id",
    "kurtosis_pop",
    "kurtosis_samp",
    "skewness_pop",
    "skewness_samp",
    "percentile",
];

pub fn last_name(name: &ast::ObjectName) -> String {
    name.0
        .last()
        .and_then(|p| p.as_ident())
        .map(|i| i.value.to_lowercase())
        .unwrap_or_else(|| name.to_string().to_lowercase())
}

/// The part of a name in front of the last.
pub fn schema_of(name: &ast::ObjectName) -> Option<String> {
    let at = name.0.len().checked_sub(2)?;
    Some(name.0[at].as_ident()?.value.to_lowercase())
}

/// Lowers every statement in `sql`. Statements that cannot be represented
/// become `Op::Unknown`; only text that cannot be tokenized is an error.
pub fn lower_script(sql: &str, file: &str, catalog: &Catalog) -> Result<Vec<Statement>, String> {
    Ok(split_statements(sql, catalog.rules)?
        .into_iter()
        .map(|chunk| {
            let loc = Loc {
                file: file.to_string(),
                line: chunk.line,
            };
            let text = chunk.text();
            let (name, fingerprint) = (chunk.name(), chunk.fingerprint());
            let sql = chunk.without_heading();
            let origins = chunk.origins();
            let runs = chunk.runs();
            let params = chunk.declared().to_lowercase().replace(' ', "");
            let added = chunk.added_columns();
            let mut lower = Lower {
                catalog,
                relations: vec![],
                scopes: vec![],
                ignored: vec![],
                params: chunk.params(),
                ctes: vec![],
                merged: BTreeMap::new(),
                uses: BTreeMap::new(),
                hidden: BTreeSet::new(),
                common: BTreeSet::new(),
                windows: vec![],
                views: vec![],
                open_views: vec![],
                recursions: vec![],
                functions: BTreeSet::new(),
                prior: None,
                extra: added,
                last_scope: vec![],
            };
            let mut write = None;
            let root = match chunk.parse() {
                Ok(ast::Statement::Query(query)) => lower.query(&query),
                Ok(ast::Statement::Update(update)) => lower.update(&update, &mut write),
                Ok(ast::Statement::Delete(delete)) => lower.delete(&delete, &mut write),
                Ok(ast::Statement::Insert(insert)) => lower.insert(&insert, &mut write),
                Ok(ast::Statement::Merge(merge)) => lower.merge(&merge, &mut write),
                Ok(_) => unknown_op("this kind of statement is not supported", text),
                Err(e) => unknown_op(&format!("parse error: {e}"), text),
            };
            let repeated = lower.uses.values().filter(|u| u.len() > 1);
            let views = lower.views.iter().map(|(_, range)| range);
            for range in repeated.flatten().chain(views) {
                let shared = &mut lower.relations[range.clone()];
                shared.iter_mut().for_each(|r| r.shared = true);
            }
            Statement {
                loc,
                name,
                fingerprint,
                sql,
                origins,
                runs,
                params,
                relations: lower.relations,
                views: lower.views.into_iter().map(|(name, _)| name).collect(),
                root,
                write,
                ignored: lower.ignored,
            }
        })
        .collect())
}

/// The table that a view with rows of its own amounts to.
pub fn stored_view(name: &str, catalog: &Catalog) -> Option<Table> {
    let mut lower = new_lower(catalog);
    let view = catalog.views.get(name)?;
    let body = lower.view_body(name, view)?;
    let Op::Project { items, .. } = &body else {
        return None;
    };
    let names = match view.columns.as_slice() {
        [] => output_names(&body)?,
        list => list.iter().map(|c| c.value.to_lowercase()).collect(),
    };
    let columns = names.into_iter().zip(items).map(|(name, item)| {
        let source = item.expr.as_column().and_then(|c| {
            let table = lower.relations[c.rel.0].table.as_deref()?;
            catalog.table(table)?.column(&c.name)
        });
        Column {
            name,
            data_type: source.map_or("unknown".into(), |c| c.data_type.clone()),
            class: source.map_or(TypeClass::Other, |c| c.class.clone()),
            // An outer join or an aggregate can bring NULL.
            nullable: true,
            has_default: false,
            generated: false,
            identity: false,
            auto_increment: false,
            computed: false,
        }
    });
    Some(Table {
        columns: columns.collect(),
        heap: true,
        ..Table::default()
    })
}

/// The columns of a view, or `None` if its text is not understood.
pub fn view_columns(name: &str, catalog: &Catalog) -> Option<Vec<String>> {
    let view = catalog.views.get(name)?;
    let body = new_lower(catalog).view_body(name, view)?;
    if !view.columns.is_empty() {
        let names = view.columns.iter().map(|c| c.value.to_lowercase());
        return Some(names.collect());
    }
    output_names(&body)
}

/// Lowers an expression over a single table, such as an index part.
pub fn lower_expression(expr: &ast::Expr, table: &str, catalog: &Catalog) -> Expr {
    let mut lower = new_lower(catalog);
    lower.scopes.push(vec![]);
    lower.relation(table.to_string(), Some(table.to_string()));
    lower.expr(expr)
}

fn new_lower(catalog: &Catalog) -> Lower<'_> {
    Lower {
        catalog,
        relations: vec![],
        scopes: vec![],
        ignored: vec![],
        params: BTreeMap::new(),
        ctes: vec![],
        merged: BTreeMap::new(),
        uses: BTreeMap::new(),
        hidden: BTreeSet::new(),
        common: BTreeSet::new(),
        windows: vec![],
        views: vec![],
        open_views: vec![],
        recursions: vec![],
        functions: BTreeSet::new(),
        prior: None,
        extra: vec![],
        last_scope: vec![],
    }
}

fn unknown_op(reason: &str, sql: impl ToString) -> Op {
    Op::Unknown {
        reason: reason.to_string(),
        sql: sql.to_string(),
        rel: None,
    }
}

fn unknown(reason: &str, sql: impl ToString) -> Expr {
    Expr::Unknown {
        reason: reason.to_string(),
        sql: sql.to_string(),
    }
}

/// Name under which a relation is visible, paired with the relation.
type Scope = Vec<(String, RelId)>;
type Columns = BTreeSet<ColumnRef>;

struct Lower<'a> {
    catalog: &'a Catalog,
    relations: Vec<Relation>,
    /// Innermost query last.
    scopes: Vec<Scope>,
    ignored: Vec<String>,
    /// Types of `@p0` and so on, in lower case.
    params: BTreeMap<String, TypeClass>,
    /// Common table expressions in reach, innermost last.
    ctes: Vec<Cte>,
    /// Relations that each use of a CTE created, by the text of the CTE.
    uses: BTreeMap<String, Vec<std::ops::Range<usize>>>,
    /// Columns that a USING join shows through the other table.
    hidden: BTreeSet<(RelId, String)>,
    /// Columns that stand for both sides of a USING join.
    common: BTreeSet<(RelId, String)>,
    /// Views that were expanded, with the relations each brought.
    views: Vec<(String, std::ops::Range<usize>)>,
    /// In CONNECT BY, the table and its row above.
    prior: Option<(RelId, RelId)>,
    /// Functions in FROM, whose columns may not be known.
    functions: BTreeSet<RelId>,
    /// Columns that a SEARCH or CYCLE clause adds.
    extra: Vec<String>,
    /// Recursive CTEs being lowered right now, innermost last.
    recursions: Vec<Recursion>,
    /// Views being expanded right now, to stop if one leads to itself.
    open_views: Vec<String>,
    /// `WINDOW w AS (...)` of the query being lowered.
    windows: Vec<ast::NamedWindowDefinition>,
    /// Tables of the query lowered last, for clauses that follow it.
    last_scope: Scope,
    /// Derived tables that were merged, with what each output column stands for.
    merged: BTreeMap<RelId, Vec<(String, Expr)>>,
}

#[derive(Clone)]
struct Cte {
    cte: ast::Cte,
    recursive: bool,
    /// How often its name occurs after its definition.
    uses: usize,
    /// Queries around the WITH clause. The CTE does not see those further in.
    depth: usize,
}

struct Recursion {
    /// Its place among the CTEs in reach.
    at: usize,
    /// Number of queries around the one that defines it.
    depth: usize,
    /// Its columns, known once the first part is.
    columns: Option<Vec<String>>,
    /// Whether it did read itself.
    used: bool,
}

/// CTEs that use each other twice double the plan with every step.
const MAX_RELATIONS: usize = 5000;

/// Expression nodes that a derived table may bring when it is merged. Merging
/// copies them to every use, which can double at each level of nesting.
const MAX_MERGED: usize = 500;

impl Behind {
    fn refused(&self) -> Option<String> {
        match self {
            Behind::Nothing(name) => Some(name.clone()),
            _ => None,
        }
    }
}

impl Lower<'_> {
    /// What stands behind the first table of an UPDATE or DELETE.
    fn target_of(&self, factor: Option<&TableFactor>, kind: WriteKind) -> Behind {
        match factor {
            Some(TableFactor::Table {
                name, args: None, ..
            }) => self.behind(name, kind),
            _ => Behind::Itself,
        }
    }

    fn update(&mut self, update: &ast::Update, write: &mut Option<Write>) -> Op {
        self.scopes.push(vec![]);
        let mut from = vec![update.table.clone()];
        // UPDATE o SET ... FROM orders o: the target is one of the tables.
        let target = update.table.to_string().to_lowercase();
        let listed = |list: &[ast::TableWithJoins]| {
            list.iter().any(|t| {
                let joined = t.joins.iter().map(|j| &j.relation);
                std::iter::once(&t.relation)
                    .chain(joined)
                    .any(|r| names_table(r, &target))
            })
        };
        if let Some(
            ast::UpdateTableFromKind::BeforeSet(more) | ast::UpdateTableFromKind::AfterSet(more),
        ) = &update.from
        {
            if self.catalog.rules.is_sqlserver() && listed(more) {
                from.clear();
            }
            from.extend(more.iter().cloned());
        }
        let source = self.read(&from, &update.selection, &update.order_by, &update.limit);
        let (columns, items) = self.assignments(&update.assignments);
        let returning = match &update.output {
            Some(output) => self.output(output, columns.iter().find_map(|c| c.as_column())),
            None => self.items(update.returning.as_deref().unwrap_or_default()),
        };
        self.scopes.pop();
        let changed = columns.iter().filter_map(|c| c.as_column()).map(|c| c.rel);
        let behind = self.target_of(Some(&update.table.relation), WriteKind::Update);
        let known = !matches!(behind, Behind::Unknown);
        *write = Some(Write {
            kind: WriteKind::Update,
            tables: self.tables(changed),
            supplied: vec![],
            refused: behind.refused(),
            columns: if known { columns } else { vec![] },
            width: None,
            conflict: None,
            overriding: false,
            defaulted: update
                .assignments
                .iter()
                .enumerate()
                .filter(|(_, a)| is_default(&a.value))
                .map(|(i, _)| i)
                .collect(),
            ignore: false,
        });
        let op = Op::Project {
            input: Box::new(source),
            items,
        };
        projected(op, returning)
    }

    fn delete(&mut self, delete: &ast::Delete, write: &mut Option<Write>) -> Op {
        let (ast::FromTable::WithFromKeyword(from) | ast::FromTable::WithoutKeyword(from)) =
            &delete.from;
        // MySQL repeats the target in USING, and PostgreSQL must not.
        let mut source = delete.using.clone().unwrap_or_default();
        if source.is_empty() || self.catalog.rules.is_postgres() {
            source.splice(0..0, from.iter().cloned());
        }
        self.scopes.push(vec![]);
        let mut op = self.read(&source, &delete.selection, &delete.order_by, &delete.limit);
        let items = match &delete.output {
            Some(output) => {
                // Of the target, which is the only table or the one named.
                let target = delete.tables.first().map(last_name);
                let scope = self.scopes.last().into_iter().flatten();
                let mut named = scope.filter(|(n, _)| target.as_ref().is_none_or(|t| t == n));
                let table = named
                    .next()
                    .and_then(|(_, r)| self.relations[r.0].table.clone());
                let columns = table.and_then(|t| self.columns_of(&t));
                self.output_of(output, columns)
            }
            None => self.items(delete.returning.as_deref().unwrap_or_default()),
        };
        if !items.is_empty() {
            op = Op::Project {
                input: Box::new(op),
                items,
            };
        }
        let scope = self.scopes.pop().unwrap_or_default();
        // `DELETE a FROM a JOIN b` and `DELETE FROM a USING a JOIN b` name the
        // tables to change. Otherwise there is only one.
        let mut named: Vec<String> = delete.tables.iter().map(last_name).collect();
        if delete.using.is_some() {
            named.extend(from.iter().map(|t| match &t.relation {
                TableFactor::Table { name, .. } => last_name(name),
                other => other.to_string(),
            }));
        }
        let changed = scope
            .iter()
            .filter(|(name, _)| named.is_empty() || named.contains(name))
            .map(|(_, rel)| *rel);
        *write = Some(Write {
            kind: WriteKind::Delete,
            supplied: vec![],
            refused: self
                .target_of(from.first().map(|t| &t.relation), WriteKind::Delete)
                .refused(),
            tables: self.tables(changed),
            columns: vec![],
            width: None,
            conflict: None,
            overriding: false,
            defaulted: vec![],
            ignore: false,
        });
        op
    }

    fn insert(&mut self, insert: &ast::Insert, write: &mut Option<Write>) -> Op {
        let ast::TableObject::TableName(name) = &insert.table else {
            return unknown_op("INSERT target is not supported", insert);
        };
        let named_table = last_name(name);
        let kind = if insert.replace_into {
            WriteKind::Replace
        } else {
            WriteKind::Insert
        };
        if self.view_key(name).is_none()
            && let Some(reason) = self.ambiguous(name)
        {
            return unknown_op(&reason, insert);
        }
        let behind = self.behind(name, WriteKind::Insert);
        let table = match &behind {
            Behind::Table { table, .. } => table.clone(),
            _ => self.table_name(name),
        };
        let mut names: Vec<String> = insert.columns.iter().map(last_name).collect();
        let mut width = None;
        let mut defaulted = vec![];
        let source = match insert.source.as_deref() {
            Some(query) => match &*query.body {
                SetExpr::Values(rows) => {
                    self.scopes.push(vec![]);
                    let first = rows.rows.first();
                    width = first.map(|r| r.len());
                    let columns = 0..width.unwrap_or(0);
                    let default =
                        |i: &usize| rows.rows.iter().all(|r| r.get(*i).is_some_and(is_default));
                    defaulted = columns.filter(default).collect();
                    self.last_scope = vec![];
                    let values = rows.rows.iter().flat_map(|r| self.exprs(r.iter()));
                    let values = values.collect();
                    self.scopes.pop();
                    Op::Values { values }
                }
                _ => {
                    let op = self.query(query);
                    if let Op::Project { items, .. } = &op {
                        let open =
                            |e: &Expr| matches!(e, Expr::Call { name, .. } if name == COLUMNS);
                        let known = items
                            .iter()
                            .all(|i| !i.expr.has_unknown() && !open(&i.expr));
                        width = known.then_some(items.len());
                    }
                    op
                }
            },
            // INSERT INTO t SET a = 1, or INSERT INTO t DEFAULT VALUES
            None if insert.assignments.is_empty() => {
                width = Some(0);
                Op::Values { values: vec![] }
            }
            None => Op::Values { values: vec![] },
        };
        self.scopes.push(vec![]);
        let rel = self.relation(named_table.clone(), Some(table.clone()));
        // Columns that the statement can name.
        let mut visible = self.columns_of(&table);
        let mut supplied = vec![];
        if let Behind::Table {
            columns, defaults, ..
        } = &behind
        {
            self.scopes.last_mut().expect("just pushed").clear();
            let view = self.relation(named_table.clone(), None);
            let shown: Vec<String> = columns.iter().map(|(name, _)| name.clone()).collect();
            self.relations[view.0].columns = Some(shown.clone());
            let inner = columns.iter().map(|(name, column)| {
                let expr = match column {
                    Some(name) => Expr::Column(ColumnRef {
                        rel,
                        name: name.clone(),
                    }),
                    None => Expr::Call {
                        name: "computed".into(),
                        args: vec![],
                    },
                };
                (name.clone(), expr)
            });
            self.merged.insert(view, inner.collect());
            let given = columns.iter().filter(|(name, _)| defaults.contains(name));
            supplied.extend(given.filter_map(|(_, column)| column.clone()));
            if names.is_empty() && insert.assignments.is_empty() && width != Some(0) {
                // What a list would have to name to mean the same.
                let rules = self.catalog.rules;
                let own = self.catalog.table(&table);
                let listed = |column: &Option<String>| {
                    let column = column.as_ref().and_then(|c| own?.column(c));
                    !rules.skips_generated || !column.is_some_and(|c| c.generated || c.identity)
                };
                let listed = columns.iter().filter(|(_, column)| listed(column));
                names = listed.map(|(name, _)| name.clone()).collect();
                if let (true, Some(width)) = (rules.short_insert, width) {
                    names.truncate(width);
                }
            }
            visible = Some(shown);
        }
        let mut columns: Vec<Expr> = names.iter().map(|c| self.column(None, c, c)).collect();
        let (set, mut items) = self.assignments(&insert.assignments);
        let named = columns.len();
        columns.extend(set);
        let set = insert.assignments.iter().enumerate();
        defaulted.extend(
            set.filter(|(_, a)| is_default(&a.value))
                .map(|(i, _)| named + i),
        );
        let mut conflict = None;
        if let Some(ast::OnInsert::OnConflict(on)) = &insert.on {
            conflict = match &on.conflict_target {
                Some(ast::ConflictTarget::Columns { columns, predicate }) => {
                    let inner = |name: String| match &behind {
                        Behind::Table { columns, .. } => {
                            let mut same = columns.iter().filter(|(outer, _)| *outer == name);
                            same.next()
                                .and_then(|(_, inner)| inner.clone())
                                .unwrap_or(name)
                        }
                        _ => name,
                    };
                    let names = columns
                        .iter()
                        .map(|c| inner(c.value.to_lowercase()))
                        .collect();
                    let predicate = predicate.as_ref().map(|p| self.expr(p));
                    Some(Conflict::Columns(names, predicate))
                }
                Some(ast::ConflictTarget::OnConstraint(name)) => {
                    Some(Conflict::Constraint(last_name(name)))
                }
                None => None,
            };
            // An expression is not looked for.
            let opaque = |c: &Conflict| match c {
                Conflict::Columns(names, _) => names.iter().any(|n| n == EXPRESSION),
                Conflict::Constraint(_) => false,
            };
            conflict = conflict.filter(|c| !opaque(c));
            if let ast::OnConflictAction::DoUpdate(update) = &on.action {
                // EXCLUDED is the row that was meant to be inserted.
                self.scopes.push(vec![]);
                let rel = self.relation("excluded".into(), None);
                self.relations[rel.0].columns = visible.clone();
                let excluded = self.scopes.pop().unwrap_or_default();
                let at = self.scopes.len() - 1;
                self.scopes.insert(at, excluded);
                let (updated, values) = self.assignments(&update.assignments);
                items.extend(values);
                items.extend(updated.into_iter().map(|expr| Item { expr, name: None }));
                if let Some(selection) = &update.selection {
                    let expr = self.expr(selection);
                    items.push(Item { expr, name: None });
                }
                self.scopes.remove(at);
            }
        }
        let returning = match &insert.output {
            Some(output) => self.output_of(output, visible.clone()),
            None => self.items(insert.returning.as_deref().unwrap_or_default()),
        };
        if let Some(ast::OnInsert::DuplicateKeyUpdate(update)) = &insert.on {
            // The new values can use the tables of the SELECT and the alias of
            // the new row. The table itself comes first.
            let mut around = std::mem::take(&mut self.last_scope);
            if let Some(row) = &insert.insert_alias {
                self.scopes.push(vec![]);
                let rel = self.relation(last_name(&row.row_alias), None);
                let aliases = row.col_aliases.as_ref().filter(|a| !a.is_empty());
                let names = match aliases {
                    Some(names) => Some(names.iter().map(|n| n.value.to_lowercase()).collect()),
                    None if insert.columns.is_empty() => visible.clone(),
                    None => Some(insert.columns.iter().map(last_name).collect()),
                };
                self.relations[rel.0].columns = names;
                around.extend(self.scopes.pop().unwrap_or_default());
            }
            let at = self.scopes.len() - 1;
            self.scopes.insert(at, around);
            let (updated, values) = self.assignments(update);
            self.scopes.remove(at);
            // Not given by the INSERT itself, so only checked for existence.
            items.extend(values);
            items.extend(updated.into_iter().map(|expr| Item { expr, name: None }));
        }
        self.scopes.pop();
        *write = Some(Write {
            kind,
            supplied,
            refused: behind.refused(),
            columns: match behind {
                Behind::Nothing(_) => vec![],
                _ => columns,
            },
            tables: vec![table],
            width,
            conflict,
            overriding: insert.overriding.is_some(),
            defaulted,
            ignore: insert.ignore || matches!(insert.or, Some(ast::SqliteOnConflict::Ignore)),
        });
        projected(projected(source, items), returning)
    }

    /// MERGE, which EF Core uses to insert many rows at once.
    fn merge(&mut self, merge: &ast::Merge, write: &mut Option<Write>) -> Op {
        self.scopes.push(vec![]);
        let target = self.source(&merge.table, true);
        let source = self.source(&merge.source, true);
        let on = self.expr(&merge.on);
        let table = target
            .relations()
            .first()
            .and_then(|r| self.relations[r.0].table.clone());
        let table = table.unwrap_or_default();
        let mut columns = vec![];
        let mut width = None;
        let mut items = vec![];
        for clause in &merge.clauses {
            match &clause.action {
                ast::MergeAction::Insert(insert) => {
                    let name = |c: &ast::ObjectName| {
                        self.column(Some(&self.target_name(&merge.table)), &last_name(c), c)
                    };
                    columns = insert.columns.iter().map(name).collect();
                    if let ast::MergeInsertKind::Values(values) = &insert.kind {
                        let row = values.rows.first();
                        width = row.map(|r| r.len());
                        let exprs = self.exprs(row.into_iter().flat_map(|r| r.iter()));
                        items.extend(exprs.into_iter().map(|expr| Item { expr, name: None }));
                    }
                }
                ast::MergeAction::Update(update) => {
                    if let ast::MergeUpdateKind::Set(list) = &update.kind {
                        let target = self.target_name(&merge.table);
                        let (updated, values) = self.assignments_to(Some(&target), list);
                        items.extend(values);
                        items.extend(updated.into_iter().map(|expr| Item { expr, name: None }));
                    }
                }
                ast::MergeAction::Delete { .. } | ast::MergeAction::DoNothing { .. } => {}
            }
        }
        let output = match &merge.output {
            Some(output) => self.output_of(output, self.columns_of(&table)),
            None => vec![],
        };
        self.scopes.pop();
        let inserts = width.is_some();
        *write = Some(Write {
            kind: if inserts {
                WriteKind::Insert
            } else {
                WriteKind::Update
            },
            supplied: vec![],
            refused: None,
            tables: vec![table],
            columns,
            width,
            conflict: None,
            overriding: false,
            defaulted: vec![],
            ignore: false,
        });
        let op = Op::Join {
            kind: JoinKind::Left,
            left: Box::new(source),
            right: Box::new(target),
            on: Some(on),
        };
        projected(projected(op, items), output)
    }

    fn target_name(&self, factor: &TableFactor) -> String {
        match factor {
            TableFactor::Table { name, alias, .. } => alias
                .as_ref()
                .map_or_else(|| last_name(name), |a| a.name.value.to_lowercase()),
            other => other.to_string(),
        }
    }

    /// `OUTPUT INSERTED.id`, over the rows before and after a write.
    fn output(&mut self, output: &ast::OutputClause, changed: Option<&ColumnRef>) -> Vec<Item> {
        let table = changed.and_then(|c| self.relations[c.rel.0].table.clone());
        let columns = table.and_then(|t| self.columns_of(&t));
        self.output_of(output, columns)
    }

    fn columns_of(&self, table: &str) -> Option<Vec<String>> {
        let table = self.catalog.table(table)?;
        Some(table.columns.iter().map(|c| c.name.clone()).collect())
    }

    fn output_of(&mut self, output: &ast::OutputClause, columns: Option<Vec<String>>) -> Vec<Item> {
        let (ast::OutputClause::Output { select_items, .. }
        | ast::OutputClause::Returning { select_items, .. }) = output;
        self.scopes.push(vec![]);
        for name in ["inserted", "deleted"] {
            let rel = self.relation(name.into(), None);
            self.relations[rel.0].columns = columns.clone();
        }
        let items = self.items(select_items);
        self.scopes.pop();
        items
    }

    /// The rows an UPDATE or DELETE looks at.
    fn read(
        &mut self,
        from: &[ast::TableWithJoins],
        selection: &Option<ast::Expr>,
        order_by: &[ast::OrderByExpr],
        limit: &Option<ast::Expr>,
    ) -> Op {
        let Some(mut op) = self.from(from) else {
            return unknown_op("statement without a table", "");
        };
        if let Some(predicate) = selection {
            op = Op::Filter {
                input: Box::new(op),
                predicate: self.expr(predicate),
            };
        }
        if !order_by.is_empty() {
            let keys = order_by.iter().map(|o| SortKey {
                expr: self.expr(&o.expr),
                desc: is_desc(&o.options),
                nulls_first: self.nulls_first(&o.options),
            });
            op = Op::Sort {
                keys: keys.collect(),
                input: Box::new(op),
            };
        }
        if let Some(count) = limit {
            op = Op::Limit {
                input: Box::new(op),
                count: self.expr(count),
                offset: None,
            };
        }
        op
    }

    /// Assigned columns, and the values they get.
    fn assignments(&mut self, list: &[ast::Assignment]) -> (Vec<Expr>, Vec<Item>) {
        self.assignments_to(None, list)
    }

    /// `target` is the table that names without one belong to.
    fn assignments_to(
        &mut self,
        target: Option<&str>,
        list: &[ast::Assignment],
    ) -> (Vec<Expr>, Vec<Item>) {
        let mut columns = vec![];
        let mut items = vec![];
        for a in list {
            let names = match &a.target {
                ast::AssignmentTarget::ColumnName(name) => std::slice::from_ref(name),
                ast::AssignmentTarget::Tuple(names) => names,
            };
            // `(a, b) = (1, 2)` gives a value to each, and a subquery all at once.
            let mut values: Vec<&ast::Expr> = match &a.value {
                ast::Expr::Tuple(parts) if names.len() == parts.len() => parts.iter().collect(),
                other => vec![other],
            };
            values.reverse();
            for name in names {
                let table = schema_of(name);
                let table = table.as_deref().or(target);
                let column = self.column(table, &last_name(name), name);
                let written = column.as_column().map(|c| c.name.clone());
                columns.push(column);
                if let Some(value) = values.pop() {
                    let expr = self.expr(value);
                    items.push(Item {
                        expr,
                        name: written,
                    });
                }
            }
        }
        (columns, items)
    }

    fn tables(&self, rels: impl Iterator<Item = RelId>) -> Vec<String> {
        let names = rels.filter_map(|r| {
            // A view that was merged stands for the table behind it.
            let behind = self.merged.get(&r).and_then(|columns| {
                let mut columns = columns.iter().filter_map(|(_, e)| e.as_column());
                columns.next().map(|c| c.rel)
            });
            self.relations[behind.unwrap_or(r).0].table.clone()
        });
        let names: std::collections::BTreeSet<String> = names.collect();
        names.into_iter().collect()
    }

    fn query(&mut self, query: &ast::Query) -> Op {
        let outer = self.ctes.len();
        if let Some(with) = &query.with {
            let depth = self.scopes.len();
            self.ctes.extend(with.cte_tables.iter().map(|cte| Cte {
                cte: cte.clone(),
                recursive: with.recursive,
                depth,
                uses: uses_of(cte, query),
            }));
        }
        self.scopes.push(vec![]);
        let around = std::mem::take(&mut self.windows);
        if let SetExpr::Select(select) = &*query.body {
            self.windows = select.named_window.clone();
        }
        let op = self.query_in_scope(query);
        self.windows = around;
        self.last_scope = self.scopes.pop().unwrap_or_default();
        self.ctes.truncate(outer);
        op
    }

    fn query_in_scope(&mut self, query: &ast::Query) -> Op {
        let select = match &*query.body {
            SetExpr::Select(select) => select,
            SetExpr::Query(inner) if query.order_by.is_none() && query.limit_clause.is_none() => {
                return self.query(inner);
            }
            SetExpr::SetOperation { .. } => return self.union(query),
            // WITH moved AS (DELETE FROM a RETURNING *) ...
            SetExpr::Update(ast::Statement::Update(update)) => {
                self.ignored.push("the write inside WITH".into());
                return self.update(update, &mut None);
            }
            SetExpr::Delete(ast::Statement::Delete(delete)) => {
                self.ignored.push("the write inside WITH".into());
                return self.delete(delete, &mut None);
            }
            SetExpr::Insert(ast::Statement::Insert(insert)) => {
                self.ignored.push("the write inside WITH".into());
                return self.insert(insert, &mut None);
            }
            SetExpr::Values(rows) => {
                let width = rows.rows.first().map_or(0, |r| r.len());
                let values = rows.rows.iter().flat_map(|r| self.exprs(r.iter()));
                let values = values.collect();
                let items = (1..=width).map(|i| Item {
                    // Differs from row to row.
                    expr: Expr::Call {
                        name: "value".into(),
                        args: vec![],
                    },
                    name: Some(format!("column{i}")),
                });
                return Op::Project {
                    input: Box::new(Op::Values { values }),
                    items: items.collect(),
                };
            }
            _ => return unknown_op("this kind of query is not supported", query),
        };
        self.ignored
            .extend(query.locks.iter().map(|l| l.to_string()));
        self.ignored
            .extend(select.optimizer_hints.iter().map(|h| h.to_string()));

        let source = match select.connect_by.is_empty() {
            true => self.from(&select.from),
            false => match self.hierarchy(&select.from, &select.connect_by) {
                Some(op) => Some(op),
                None => return unknown_op("this form of CONNECT BY is not supported", query),
            },
        };
        let mut op = source.unwrap_or(Op::Values { values: vec![] });
        let mut wanted = None;
        let selection = match (&select.selection, self.catalog.rules.is_oracle()) {
            (Some(selection), true) => {
                let mut parts = vec![];
                conjuncts(selection, &mut parts);
                let limits = |p: &&ast::Expr| rows_wanted(p).is_none();
                wanted = parts.iter().find_map(|p| rows_wanted(p));
                parts.retain(limits);
                // Marks in places that are not looked at would be lost.
                let hidden =
                    |p: &&ast::Expr| p.to_string().matches("(+)").count() != outer_columns(p).len();
                if parts.iter().any(hidden) {
                    return unknown_op("this use of (+) is not supported", query);
                }
                let marked = parts.iter().filter(|p| !outer_columns(p).is_empty());
                let marked: Vec<ast::Expr> = marked.map(|p| (*p).clone()).collect();
                parts.retain(|p| outer_columns(p).is_empty());
                let rest = parts
                    .into_iter()
                    .cloned()
                    .reduce(|a, b| ast::Expr::BinaryOp {
                        left: Box::new(a),
                        op: Bin::And,
                        right: Box::new(b),
                    });
                if !marked.is_empty() {
                    match self.outer_joins(op, &marked) {
                        Some(joined) => op = joined,
                        None => return unknown_op("this use of (+) is not supported", query),
                    }
                }
                rest
            }
            (selection, _) => selection.clone(),
        };
        if let Some(predicate) = &selection {
            let predicate = self.expr(predicate);
            push_down(&mut op, &predicate, self.catalog.rules);
            op = Op::Filter {
                input: Box::new(op),
                predicate,
            };
        }

        // ROWNUM counts rows before anything groups or sorts them.
        if let Some(count) = wanted {
            op = Op::Limit {
                input: Box::new(op),
                count: self.expr(&count),
                offset: None,
            };
        }
        let items = self.items(&select.projection);
        let Some((group, grouping, always)) = self.grouping(&select.group_by) else {
            return unknown_op("this form of GROUP BY is not supported", query);
        };
        let keys: Vec<Expr> = group.iter().map(|k| self.key(k, &items, false)).collect();
        let having = select.having.as_ref().map(|h| self.aliased(h, &items));
        let Some(sort) = self.sort_keys(query, &items) else {
            return unknown_op("ORDER BY ALL is not MySQL", query);
        };

        let mut aggregates = vec![];
        let outputs = items.iter().map(|i| &i.expr).chain(&having);
        for expr in outputs.chain(sort.iter().map(|k| &k.expr)) {
            expr.walk(&mut |e| {
                if matches!(e, Expr::Aggregate { .. }) {
                    aggregates.push(e.clone());
                }
            });
        }
        if !keys.is_empty() || !aggregates.is_empty() {
            op = Op::Aggregate {
                input: Box::new(op),
                keys,
                aggregates,
                distinct: false,
                grouping,
                always,
            };
        }
        if let Some(predicate) = having {
            op = Op::Filter {
                input: Box::new(op),
                predicate,
            };
        }
        match &select.distinct {
            None | Some(ast::Distinct::All) => {}
            Some(ast::Distinct::Distinct) => {
                let keys = items.iter().map(|i| i.expr.clone()).collect();
                op = Op::Aggregate {
                    input: Box::new(op),
                    keys,
                    aggregates: vec![],
                    distinct: true,
                    grouping: Grouping::Plain,
                    always: 0,
                };
            }
            Some(ast::Distinct::On(on)) => {
                op = Op::Aggregate {
                    input: Box::new(op),
                    keys: on.iter().map(|e| self.key(e, &items, true)).collect(),
                    aggregates: vec![],
                    distinct: true,
                    grouping: Grouping::Plain,
                    always: 0,
                };
            }
        }
        if !sort.is_empty() {
            op = Op::Sort {
                input: Box::new(op),
                keys: sort,
            };
        }
        op = self.limited(op, query);
        // TOP (100) PERCENT only makes ORDER BY acceptable in a view.
        let everything = |t: &ast::Top| {
            t.percent
                && t.quantity.as_ref().is_some_and(|q| match q {
                    ast::TopQuantity::Expr(e) => e.to_string() == "100",
                    ast::TopQuantity::Constant(n) => *n == 100,
                })
        };
        let top = select.top.as_ref().filter(|t| !everything(t));
        if let Some(quantity) = top.and_then(|t| t.quantity.as_ref()) {
            let count = match quantity {
                ast::TopQuantity::Expr(e) => self.expr(e),
                ast::TopQuantity::Constant(n) => Expr::Literal {
                    kind: LiteralKind::Number,
                    value: n.to_string(),
                },
            };
            op = Op::Limit {
                input: Box::new(op),
                count,
                offset: None,
            };
        }
        Op::Project {
            input: Box::new(op),
            items,
        }
    }

    /// `a.x = b.y (+)` keeps the rows of `a` that have no match in `b`.
    fn outer_joins(&mut self, mut op: Op, conditions: &[ast::Expr]) -> Option<Op> {
        let mut waiting: BTreeMap<RelId, Vec<Expr>> = BTreeMap::new();
        for condition in conditions {
            let mut rels = BTreeSet::new();
            for marked in outer_columns(condition) {
                rels.extend(self.expr(marked).columns().into_iter().map(|c| c.rel));
            }
            let mut rels = rels.into_iter();
            let (Some(rel), None) = (rels.next(), rels.next()) else {
                return None;
            };
            let condition = self.expr(condition);
            waiting.entry(rel).or_default().push(condition);
        }
        let mut tables = BTreeMap::new();
        let mut rest = Some(op);
        for rel in waiting.keys() {
            let (remains, table) = take_table(rest?, *rel)?;
            tables.insert(*rel, table);
            rest = remains;
        }
        op = rest?;
        // A table goes on once those that its conditions read are there.
        while !waiting.is_empty() {
            let ready = waiting.iter().find(|(rel, conditions)| {
                let mut read = conditions.iter().flat_map(|c| c.columns());
                read.all(|c| c.rel == **rel || !waiting.contains_key(&c.rel))
            });
            let rel = *ready?.0;
            op = Op::Join {
                kind: JoinKind::Left,
                left: Box::new(op),
                right: Box::new(tables.remove(&rel)?),
                on: Some(Expr::And {
                    args: waiting.remove(&rel)?,
                }),
            };
        }
        Some(op)
    }

    /// START WITH and CONNECT BY over one table, which walk it like a recursive CTE.
    fn hierarchy(
        &mut self,
        from: &[ast::TableWithJoins],
        clauses: &[ast::ConnectByKind],
    ) -> Option<Op> {
        let [item] = from else { return None };
        if !item.joins.is_empty() {
            return None;
        }
        let label = match &item.relation {
            TableFactor::Table {
                name, args: None, ..
            } if last_name(name) == "dual" => return self.from(from),
            TableFactor::Table {
                name,
                alias,
                args: None,
                ..
            } => alias
                .as_ref()
                .map_or_else(|| last_name(name), |a| a.name.value.to_lowercase()),
            TableFactor::Derived { alias, .. } => {
                let alias = alias.clone().unwrap_or_else(nameless);
                alias.name.value.to_lowercase()
            }
            _ => return None,
        };
        let mut start = vec![];
        let mut steps = vec![];
        for clause in clauses {
            match clause {
                ast::ConnectByKind::StartWith { condition, .. } => start.push(&**condition),
                ast::ConnectByKind::ConnectBy { relationships, .. } => steps.extend(relationships),
            }
        }
        let all = [ast::SelectItem::Wildcard(Default::default())];
        let filtered = |op: Op, args: Vec<Expr>| match args.is_empty() {
            true => op,
            false => Op::Filter {
                input: Box::new(op),
                predicate: Expr::And { args },
            },
        };

        self.scopes.push(vec![]);
        let roots = self.source(&item.relation, false);
        let conditions = self.exprs(start);
        let items = self.items(&all);
        self.scopes.pop();
        let first = Op::Project {
            input: Box::new(filtered(roots, conditions)),
            items,
        };
        let names = output_names(&first);

        self.scopes.push(vec![]);
        let prior = self.relation(format!("prior {label}"), None);
        self.relations[prior.0].columns = names.clone();
        self.scopes.last_mut()?.clear();
        let children = self.source(&item.relation, true);
        let here = self.scopes.last()?.first()?.1;
        let around = self.prior.replace((here, prior));
        let args = self.exprs(steps);
        self.prior = around;
        let items = self.items(&all);
        self.scopes.pop();
        let above = Op::Derived {
            rel: prior,
            queries: vec![],
            distinct: false,
            materialized: false,
            fence: true,
            recursive: true,
        };
        let next = Op::Project {
            input: Box::new(Op::Join {
                kind: JoinKind::Inner,
                left: Box::new(above),
                right: Box::new(children),
                on: Some(Expr::And { args }),
            }),
            items,
        };
        let rel = self.relation(label, None);
        self.relations[rel.0].columns = names;
        Some(Op::Derived {
            rel,
            queries: vec![first, next],
            distinct: false,
            materialized: false,
            fence: true,
            recursive: true,
        })
    }

    /// The keys of a GROUP BY, each once, the groups that they make, and how
    /// many of the first keys are in all of these.
    fn grouping<'b>(
        &self,
        group_by: &'b ast::GroupByExpr,
    ) -> Option<(Vec<&'b ast::Expr>, Grouping, usize)> {
        use ast::Expr as E;
        use ast::GroupByWithModifier as With;
        let ast::GroupByExpr::Expressions(list, modifiers) = group_by else {
            return None;
        };
        let mut grouping = match modifiers.as_slice() {
            [] => Grouping::Plain,
            [With::Rollup] => Grouping::Rollup,
            [With::Cube] => Grouping::Sets,
            _ => return None,
        };
        let arguments = |f: &'b ast::Function| -> Option<Vec<&'b E>> {
            let ast::FunctionArguments::List(list) = &f.args else {
                return None;
            };
            let args = list.args.iter().map(|a| match a {
                ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(e)) => Some(e),
                _ => None,
            });
            args.collect()
        };
        let mut found: Vec<&'b E> = vec![];
        let mut partial: Vec<&'b E> = vec![];
        let mut open: Vec<(&'b E, bool)> = list.iter().rev().map(|k| (k, true)).collect();
        while let Some((key, whole)) = open.pop() {
            let (how, inside): (Grouping, Vec<&'b E>) = match key {
                E::Rollup(sets) => (Grouping::Rollup, sets.iter().flatten().collect()),
                E::Cube(sets) | E::GroupingSets(sets) => {
                    (Grouping::Sets, sets.iter().flatten().collect())
                }
                E::Function(f) => match last_name(&f.name).as_str() {
                    "rollup" => (Grouping::Rollup, arguments(f)?),
                    "cube" | GROUPING_SETS => (Grouping::Sets, arguments(f)?),
                    _ => (Grouping::Plain, vec![]),
                },
                E::Tuple(parts) => {
                    open.extend(parts.iter().rev().map(|k| (k, whole)));
                    continue;
                }
                E::Nested(inner) => {
                    open.push((inner, whole));
                    continue;
                }
                // Stands for the empty set.
                E::Value(v) if v.value == ast::Value::Null => continue,
                _ => (Grouping::Plain, vec![]),
            };
            if how == Grouping::Plain {
                let side = if whole { &mut found } else { &mut partial };
                if !side.contains(&key) {
                    side.push(key);
                }
                continue;
            }
            // Next to other keys, the totals come in another order.
            let alone = list.len() == 1 && grouping == Grouping::Plain;
            grouping = if alone { how } else { Grouping::Sets };
            let every = |k: &E| match key {
                E::GroupingSets(sets) => sets.iter().all(|s| s.contains(k)),
                _ => false,
            };
            open.extend(inside.into_iter().rev().map(|k| (k, whole && every(k))));
        }
        let always = match modifiers.is_empty() {
            true => found.len(),
            false => 0,
        };
        partial.retain(|k| !found.contains(k));
        found.extend(partial);
        Some((found, grouping, always))
    }

    /// `None` for an ORDER BY that MySQL does not have.
    fn sort_keys(&mut self, query: &ast::Query, items: &[Item]) -> Option<Vec<SortKey>> {
        let list = match query.order_by.as_ref().map(|o| &o.kind) {
            None => return Some(vec![]),
            Some(ast::OrderByKind::Expressions(list)) => list,
            Some(_) => return None,
        };
        let keys = list.iter().map(|o| SortKey {
            expr: self.key(&o.expr, items, true),
            desc: is_desc(&o.options),
            nulls_first: self.nulls_first(&o.options),
        });
        Some(keys.collect())
    }

    /// Whether NULL comes first, which depends on how large it counts.
    fn nulls_first(&self, options: &ast::OrderByOptions) -> bool {
        let desc = is_desc(options);
        let usual = desc == self.catalog.rules.nulls_last;
        options.nulls_first.unwrap_or(usual)
    }

    fn limited(&mut self, mut op: Op, query: &ast::Query) -> Op {
        let (count, offset) = match &query.limit_clause {
            None => (None, None),
            Some(ast::LimitClause::OffsetCommaLimit { offset, limit }) => {
                (Some(limit), Some(offset))
            }
            Some(ast::LimitClause::LimitOffset { limit, offset, .. }) => {
                (limit.as_ref(), offset.as_ref().map(|o| &o.value))
            }
        };
        let first = query.fetch.as_ref().and_then(|f| f.quantity.as_ref());
        if let Some(count) = count.or(first) {
            op = Op::Limit {
                input: Box::new(op),
                count: self.expr(count),
                offset: offset.map(|o| self.expr(o)),
            };
        }
        op
    }

    fn from(&mut self, from: &[ast::TableWithJoins]) -> Option<Op> {
        let mut result: Option<Op> = None;
        for item in from {
            let op = self.joins(item, from.len() > 1);
            result = Some(match result {
                None => op,
                Some(left) => Op::Join {
                    kind: JoinKind::Inner,
                    left: Box::new(left),
                    right: Box::new(op),
                    on: None,
                },
            });
        }
        result
    }

    fn joins(&mut self, item: &ast::TableWithJoins, joined: bool) -> Op {
        let joined = joined || !item.joins.is_empty();
        use ast::JoinOperator as J;
        let start = self.scopes.last().map_or(0, |s| s.len());
        let mut left = self.source(&item.relation, joined);
        for join in &item.joins {
            let middle = self.scopes.last().map_or(0, |s| s.len());
            let apply = matches!(join.join_operator, J::CrossApply | J::OuterApply);
            let right = match &join.relation {
                // Sees the tables in front of it, like LATERAL.
                TableFactor::Derived {
                    subquery, alias, ..
                } if apply => {
                    let alias = alias.clone().unwrap_or_else(nameless);
                    self.derived(subquery, &alias, true, joined)
                }
                other => self.source(other, joined),
            };
            let (kind, swap, constraint) = match &join.join_operator {
                J::Join(c) | J::Inner(c) | J::CrossJoin(c) => (JoinKind::Inner, false, c),
                J::StraightJoin(c) => {
                    self.ignored.push("STRAIGHT_JOIN".into());
                    (JoinKind::Inner, false, c)
                }
                J::Left(c) | J::LeftOuter(c) => (JoinKind::Left, false, c),
                J::CrossApply => (JoinKind::Inner, false, &ast::JoinConstraint::None),
                J::OuterApply => (JoinKind::Left, false, &ast::JoinConstraint::None),
                J::Right(c) | J::RightOuter(c) => (JoinKind::Left, true, c),
                J::FullOuter(c) => (JoinKind::Full, false, c),
                _ => {
                    // Not MySQL. Keep both sides so their columns still resolve.
                    let on = Some(unknown("join type is not supported", join));
                    let (left_box, right) = (Box::new(left), Box::new(right));
                    left = Op::Join {
                        kind: JoinKind::Full,
                        left: left_box,
                        right,
                        on,
                    };
                    continue;
                }
            };
            let on = match constraint {
                ast::JoinConstraint::None => None,
                ast::JoinConstraint::On(e) => Some(self.expr(e)),
                ast::JoinConstraint::Using(names) | ast::JoinConstraint::UsingAlias(names, _) => {
                    Some(Expr::And {
                        args: names
                            .iter()
                            .map(|n| self.using(&last_name(n), start, middle, swap))
                            .collect(),
                    })
                }
                ast::JoinConstraint::Natural => {
                    let scope = self.scopes.last().map_or(&[][..], |s| s.as_slice());
                    let (before, after) = scope[start..].split_at(middle - start);
                    let known = scope[start..].iter().all(|(_, r)| self.is_known(*r));
                    let names = |side: &[(String, RelId)]| -> BTreeSet<String> {
                        let columns = side.iter().filter_map(|(_, r)| self.columns(*r));
                        columns.flatten().map(str::to_string).collect()
                    };
                    let shared: Vec<String> =
                        names(before).intersection(&names(after)).cloned().collect();
                    match (known, shared.is_empty()) {
                        (false, _) => Some(unknown("the columns to join are not known", join)),
                        (true, true) => None,
                        (true, false) => Some(Expr::And {
                            args: shared
                                .iter()
                                .map(|n| self.using(n, start, middle, swap))
                                .collect(),
                        }),
                    }
                }
            };
            let (mut l, mut r) = if swap { (right, left) } else { (left, right) };
            if let (JoinKind::Inner, Some(on)) = (kind, &on) {
                push_down(&mut l, on, self.catalog.rules);
                push_down(&mut r, on, self.catalog.rules);
            }
            left = Op::Join {
                kind,
                left: Box::new(l),
                right: Box::new(r),
                on,
            };
        }
        left
    }

    /// `right` is where the tables of the right side start in the scope.
    fn using(&mut self, name: &str, start: usize, right: usize, swap: bool) -> Expr {
        let scope = self.scopes.last().cloned().unwrap_or_default();
        let find = |side: &[(String, RelId)]| {
            let mut owners = side.iter().map(|(_, rel)| *rel).filter(|rel| {
                self.has_column(*rel, name) && !self.hidden.contains(&(*rel, name.to_string()))
            });
            let known = side.iter().all(|(_, rel)| self.is_known(*rel));
            match (owners.next(), owners.next()) {
                (Some(rel), None) if known => Some(rel),
                _ => None,
            }
        };
        let (Some(l), Some(r)) = (find(&scope[start..right]), find(&scope[right..])) else {
            return unknown("cannot resolve USING column", name);
        };
        let expr = Expr::Compare {
            op: CompareOp::Eq,
            left: Box::new(self.resolved(l, name)),
            right: Box::new(self.resolved(r, name)),
        };
        // The side that an outer join keeps gives the value.
        let (kept, hidden) = if swap { (r, l) } else { (l, r) };
        self.hidden.insert((hidden, name.to_string()));
        self.common.insert((kept, name.to_string()));
        expr
    }

    /// PostgreSQL computes a CTE once if it is used more than once, and does
    /// not take the conditions of either use into it.
    fn is_fenced(&self, cte: &ast::Cte, uses: usize) -> bool {
        self.catalog.rules.is_postgres()
            && match cte.materialized {
                Some(ast::CteAsMaterialized::Materialized) => true,
                Some(ast::CteAsMaterialized::NotMaterialized) => false,
                None => uses > 1,
            }
    }

    /// `generate_series(1, 5) AS n`: rows that no index and no key describes.
    fn table_function(
        &mut self,
        name: &str,
        args: Vec<Expr>,
        alias: Option<&ast::TableAlias>,
    ) -> Op {
        let label = alias.map_or(name.to_string(), |a| a.name.value.to_lowercase());
        let rel = self.relation(label.clone(), None);
        self.functions.insert(rel);
        let named: Vec<String> = alias
            .into_iter()
            .flat_map(|a| &a.columns)
            .map(|c| c.name.value.to_lowercase())
            .collect();
        // These return one column, which goes by the alias.
        let single = [
            "generate_series",
            "string_to_table",
            "regexp_split_to_table",
        ];
        self.relations[rel.0].columns = match named.is_empty() {
            false => Some(named),
            // `unnest(a, b)` has a column for each array.
            true if name == "unnest" => Some(vec![label; args.len()]),
            true if single.contains(&name) => Some(vec![label]),
            true => None,
        };
        Op::Derived {
            rel,
            queries: vec![Op::Values { values: args }],
            distinct: false,
            materialized: false,
            fence: true,
            recursive: false,
        }
    }

    /// The query of a view, which sees nothing of the query around it.
    fn view_body(&mut self, name: &str, view: &View) -> Option<Op> {
        let query = view.query.as_deref()?;
        let within = self.relations.len() > MAX_RELATIONS;
        if within || self.open_views.iter().any(|v| v == name) {
            return None;
        }
        self.open_views.push(name.to_string());
        let scopes = std::mem::take(&mut self.scopes);
        let ctes = std::mem::take(&mut self.ctes);
        let recursions = std::mem::take(&mut self.recursions);
        let body = self.query(query);
        self.scopes = scopes;
        self.ctes = ctes;
        self.recursions = recursions;
        self.open_views.pop();
        Some(body)
    }

    fn view(
        &mut self,
        name: &str,
        view: &View,
        alias: Option<&ast::TableAlias>,
        joined: bool,
    ) -> Op {
        let mut label = alias.cloned().unwrap_or(ast::TableAlias {
            explicit: false,
            name: ast::Ident::new(name.rsplit('.').next().unwrap_or(name)),
            columns: vec![],
            at: None,
        });
        if label.columns.is_empty() {
            let columns = view.columns.iter().map(|name| ast::TableAliasColumnDef {
                name: name.clone(),
                data_type: None,
            });
            label.columns = columns.collect();
        }
        let start = self.relations.len();
        let at = self.views.len();
        let Some(body) = self.view_body(name, view) else {
            let rel = self.relation(label.name.value.to_lowercase(), None);
            return Op::Unknown {
                reason: format!("the definition of view `{name}` is not understood"),
                sql: view.text.clone(),
                rel: Some(rel),
            };
        };
        let op = self.place(body, &label, false, joined, view.separate);
        self.views
            .insert(at, (name.to_string(), start..self.relations.len()));
        op
    }

    /// The key of a table, or its name if the schema does not have it.
    fn table_name(&self, name: &ast::ObjectName) -> String {
        let (schema, last) = (schema_of(name), last_name(name));
        let found = self.catalog.table_key(schema.as_deref(), &last);
        found.unwrap_or_else(|| match schema {
            // Not the one of another schema
            Some(schema) if !self.catalog.schemas_with(&last).is_empty() => {
                format!("{schema}.{last}")
            }
            _ => last,
        })
    }

    /// Why it cannot be told which table is meant.
    fn ambiguous(&self, name: &ast::ObjectName) -> Option<String> {
        let last = last_name(name);
        if schema_of(name).is_some() || self.catalog.table(&last).is_some() {
            return None;
        }
        let schemas = self.catalog.schemas_with(&last);
        (!schemas.is_empty()).then(|| {
            format!(
                "`{last}` is a table in several schemas: {}",
                schemas.join(", ")
            )
        })
    }

    fn view_key(&self, name: &ast::ObjectName) -> Option<String> {
        self.catalog
            .view_key(schema_of(name).as_deref(), &last_name(name))
    }

    /// What a write to this view does.
    fn behind(&self, name: &ast::ObjectName, kind: WriteKind) -> Behind {
        let Some(key) = self.view_key(name) else {
            return Behind::Itself;
        };
        let view = &self.catalog.views[&key];
        if view.redirected.contains(kind.name()) {
            return Behind::Unknown;
        }
        let mut lower = new_lower(self.catalog);
        lower.scopes.push(vec![]);
        let op = lower.view(&key, view, None, false);
        if op.has_unknown() {
            return Behind::Unknown;
        }
        let rules = self.catalog.rules;
        if rules.is_sqlite() || view.separate || view.read_only || is_read_only(&op, kind, rules) {
            return Behind::Nothing(key);
        }
        let table = || {
            let (_, columns) = lower.merged.last_key_value()?;
            let columns = columns.iter().map(|(name, e)| {
                let column = e.as_column().cloned();
                (name.clone(), column)
            });
            let columns: Vec<(String, Option<ColumnRef>)> = columns.collect();
            let rel = columns.iter().find_map(|(_, c)| c.as_ref())?.rel;
            let single = columns.iter().flat_map(|(_, c)| c).all(|c| c.rel == rel);
            let table = lower.relations[rel.0].table.clone().filter(|_| single)?;
            Some(Behind::Table {
                table,
                columns: columns
                    .into_iter()
                    .map(|(n, c)| (n, c.map(|c| c.name)))
                    .collect(),
                defaults: view.defaults.clone(),
            })
        };
        table().unwrap_or(Behind::Unknown)
    }

    fn find_cte(&self, name: &str) -> Option<usize> {
        self.ctes
            .iter()
            .rposition(|c| c.cte.alias.name.value.to_lowercase() == name)
    }

    /// A query in FROM. `joined` says whether other tables stand next to it.
    fn derived(
        &mut self,
        query: &ast::Query,
        alias: &ast::TableAlias,
        lateral: bool,
        joined: bool,
    ) -> Op {
        // Without LATERAL it does not see the tables in front of it.
        let siblings =
            (!lateral).then(|| std::mem::take(self.scopes.last_mut().expect("inside a query")));
        let body = self.query(query);
        if let Some(siblings) = siblings {
            *self.scopes.last_mut().expect("inside a query") = siblings;
        }
        self.place(body, alias, lateral, joined, false)
    }

    /// Makes a lowered query a source of the query around it.
    /// `fenced` keeps it apart, as a materialized CTE is.
    fn place(
        &mut self,
        body: Op,
        alias: &ast::TableAlias,
        lateral: bool,
        joined: bool,
        fenced: bool,
    ) -> Op {
        // ROWNUM around a sorted subquery takes its first rows.
        let ordered = self.catalog.rules.is_postgres() || self.catalog.rules.is_oracle();
        let rel = self.relation(alias.name.value.to_lowercase(), None);
        let mut names = output_names(&body);
        if !alias.columns.is_empty() {
            names = Some(
                alias
                    .columns
                    .iter()
                    .map(|c| c.name.value.to_lowercase())
                    .collect(),
            );
        }
        self.relations[rel.0].columns = names.clone();
        if let Op::Project { items, .. } = &body {
            self.relations[rel.0].origins =
                items.iter().map(|i| i.expr.as_column().cloned()).collect();
        }
        match (body, names) {
            (Op::Project { input, items }, Some(names))
                if !lateral
                    && !fenced
                    && !(ordered && matches!(*input, Op::Sort { .. }))
                    && !items.iter().any(|i| self.catalog.may_multiply(&i.expr))
                    && is_mergeable(&input, &items, joined) =>
            {
                let exprs = items.into_iter().map(|i| i.expr);
                self.merged
                    .insert(rel, names.into_iter().zip(exprs).collect());
                match *input {
                    // An ORDER BY without LIMIT means nothing in here.
                    Op::Sort { input, .. } => *input,
                    other => other,
                }
            }
            (body, _) => Op::Derived {
                rel,
                queries: vec![body],
                distinct: false,
                materialized: !self.catalog.rules.derived_streams,
                fence: false,
                recursive: false,
            },
        }
    }

    fn union(&mut self, query: &ast::Query) -> Op {
        let mut distinct = false;
        let mut branches = vec![];
        let mut open = vec![&*query.body];
        while let Some(part) = open.pop() {
            if let ([first], Some(r)) = (branches.as_slice(), self.recursions.last_mut())
                && r.depth + 1 == self.scopes.len()
                && r.columns.is_none()
            {
                r.columns = output_names(first);
            }
            match part {
                SetExpr::SetOperation {
                    left,
                    op,
                    set_quantifier,
                    right,
                } => {
                    distinct |= *op != ast::SetOperator::Union
                        || *set_quantifier != ast::SetQuantifier::All;
                    open.push(right);
                    open.push(left);
                }
                SetExpr::Query(inner) => branches.push(self.query(inner)),
                other => {
                    // Not a clone of `query`, which holds all the other branches.
                    branches.push(self.query(&ast::Query {
                        with: None,
                        body: Box::new(other.clone()),
                        order_by: None,
                        limit_clause: None,
                        fetch: None,
                        locks: vec![],
                        for_clause: None,
                        settings: None,
                        format_clause: None,
                        pipe_operators: vec![],
                    }));
                }
            }
        }
        let names = branches.first().and_then(output_names);
        let rel = self.relation("union".into(), None);
        self.relations[rel.0].columns = names.clone();
        let Some(names) = names else {
            return Op::Derived {
                rel,
                queries: branches,
                distinct,
                materialized: false,
                fence: false,
                recursive: false,
            };
        };
        let items: Vec<Item> = names
            .into_iter()
            .map(|name| Item {
                expr: Expr::Column(ColumnRef {
                    rel,
                    name: name.clone(),
                }),
                name: Some(name),
            })
            .collect();
        let mut op = Op::Derived {
            rel,
            queries: branches,
            distinct,
            materialized: false,
            fence: false,
            recursive: false,
        };
        let Some(sort) = self.sort_keys(query, &items) else {
            return unknown_op("ORDER BY ALL is not MySQL", query);
        };
        if !sort.is_empty() {
            op = Op::Sort {
                input: Box::new(op),
                keys: sort,
            };
        }
        op = self.limited(op, query);
        Op::Project {
            input: Box::new(op),
            items,
        }
    }

    fn source(&mut self, factor: &TableFactor, joined: bool) -> Op {
        match factor {
            TableFactor::Table { name, alias, .. }
                if name.0.len() == 1 && self.find_cte(&last_name(name)).is_some() =>
            {
                let name = last_name(name);
                let at = self.find_cte(&name).expect("just found");
                let Cte {
                    cte,
                    recursive,
                    depth,
                    uses,
                } = self.ctes[at].clone();
                let mut label = cte.alias.clone();
                if let Some(alias) = alias {
                    label.name = alias.name.clone();
                }
                if let Some(r) = self.recursions.iter_mut().find(|r| r.at == at) {
                    r.used = true;
                    let columns = r.columns.clone();
                    let rel = self.relation(label.name.value.to_lowercase(), None);
                    self.relations[rel.0].columns = columns;
                    return Op::Derived {
                        rel,
                        queries: vec![],
                        distinct: false,
                        materialized: false,
                        fence: true,
                        recursive: true,
                    };
                }
                let text = cte.query.to_string().to_lowercase();
                // Without RECURSIVE its own name means a table or an earlier CTE.
                let rules = self.catalog.rules;
                let keyword = !rules.is_sqlserver() && !rules.is_sqlite() && !rules.is_oracle();
                let recursive = (recursive || !keyword)
                    && text
                        .split(|c: char| !c.is_alphanumeric() && c != '_')
                        .any(|w| w == name);
                if self.relations.len() > MAX_RELATIONS {
                    let rel = self.relation(label.name.value.to_lowercase(), None);
                    return Op::Unknown {
                        reason: format!("very large CTE `{name}` is not supported"),
                        sql: cte.to_string(),
                        rel: Some(rel),
                    };
                }
                // A CTE sees only those defined before it, and itself if it may.
                let later = self.ctes.split_off(at + usize::from(recursive));
                let start = self.relations.len();
                let nearer = self.scopes.split_off(depth);
                if recursive {
                    let columns = cte
                        .alias
                        .columns
                        .iter()
                        .map(|c| c.name.value.to_lowercase());
                    let columns: Vec<String> = columns.collect();
                    self.recursions.push(Recursion {
                        at,
                        depth,
                        columns: (!columns.is_empty()).then_some(columns),
                        used: false,
                    });
                }
                let mut body = self.query(&cte.query);
                let recursive = recursive && self.recursions.pop().is_some_and(|r| r.used);
                if recursive {
                    mark_recursive(&mut body);
                }
                self.scopes.extend(nearer);
                // Conditions from outside would end the recursion too early.
                let fenced = recursive || self.is_fenced(&cte, uses);
                let mut op = self.place(body, &label, false, joined, fenced);
                if let (true, Op::Derived { fence, .. }) = (fenced, &mut op) {
                    *fence = true;
                }
                self.ctes.extend(later);
                let created = start..self.relations.len();
                self.uses.entry(cte.to_string()).or_default().push(created);
                op
            }
            TableFactor::Table { name, .. }
                if name.0.len() == 1
                    && last_name(name) == "dual"
                    && self.catalog.table("dual").is_none() =>
            {
                Op::Values { values: vec![] }
            }
            TableFactor::Table {
                name,
                alias,
                args: None,
                index_directives,
                partitions,
                with_hints,
                ..
            } => {
                self.ignored
                    .extend(with_hints.iter().map(|h| format!("WITH ({h})")));
                // WITH (INDEX(name)) of SQL Server
                let named = with_hints.iter().filter_map(|h| match h {
                    ast::Expr::Function(f) if last_name(&f.name) == "index" => {
                        Some(f.args.to_string())
                    }
                    _ => None,
                });
                let named: Vec<String> = named
                    .flat_map(|n| {
                        let list = n.trim_matches(['(', ')']).to_lowercase();
                        list.split(',')
                            .map(|i| i.trim().trim_matches(['[', ']']).to_string())
                            .collect::<Vec<_>>()
                    })
                    .filter(|n| n.parse::<u32>().is_err())
                    .collect();
                if let Some(key) = self.view_key(name) {
                    let view = &self.catalog.views[&key];
                    return self.view(&key, view, alias.as_ref(), joined);
                }
                if !partitions.is_empty() {
                    let names: Vec<_> = partitions.iter().map(|p| p.to_string()).collect();
                    self.ignored
                        .push(format!("PARTITION ({})", names.join(", ")));
                }
                self.ignored
                    .extend(index_directives.iter().map(|d| d.to_string()));
                let last = last_name(name);
                let schema = schema_of(name);
                if let Some(reason) = self.ambiguous(name) {
                    let alias = alias.as_ref().map(|a| a.name.value.to_lowercase());
                    let rel = self.relation(alias.unwrap_or(last), None);
                    return Op::Unknown {
                        reason,
                        sql: name.to_string(),
                        rel: Some(rel),
                    };
                }
                let table = self.table_name(name);
                let alias = alias.as_ref().map(|a| a.name.value.to_lowercase());
                // Without an alias, columns can name the schema as well.
                let own = schema.filter(|_| alias.is_none());
                let rel = self.relation(alias.unwrap_or(last), Some(table));
                self.relations[rel.0].schema = own;
                self.relations[rel.0].index_hints = index_directives
                    .iter()
                    .filter_map(|d| match d {
                        ast::TableIndexDirective::MySql(h) => Some(h.index_names.clone()),
                        ast::TableIndexDirective::IndexedBy(name) => Some(vec![name.clone()]),
                        _ => None,
                    })
                    .flatten()
                    .map(|n| n.value.to_lowercase())
                    .chain(named)
                    .collect();
                Op::Scan { rel }
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias: None,
            } => self.joins(table_with_joins, true),
            TableFactor::Derived {
                lateral,
                subquery,
                alias,
                ..
            } => {
                let alias = alias.clone().unwrap_or_else(nameless);
                self.derived(subquery, &alias, *lateral, joined)
            }
            // TABLE(f(1, 2))
            TableFactor::TableFunction { expr, alias } => {
                let args = self.exprs([expr]);
                self.table_function("table", args, alias.as_ref())
            }
            TableFactor::Table {
                name,
                alias,
                args: Some(args),
                ..
            } => {
                let args = args.args.iter().filter_map(|a| match a {
                    ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(e)) => Some(e),
                    _ => None,
                });
                let args = self.exprs(args);
                self.table_function(&last_name(name), args, alias.as_ref())
            }
            TableFactor::Function {
                name, args, alias, ..
            } => {
                let args = args.iter().filter_map(|a| match a {
                    ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(e)) => Some(e),
                    _ => None,
                });
                let args = self.exprs(args);
                self.table_function(&last_name(name), args, alias.as_ref())
            }
            TableFactor::OpenJsonTable {
                json_expr,
                columns,
                alias,
                ..
            } => {
                let args = self.exprs([json_expr]);
                let op = self.table_function("openjson", args, alias.as_ref());
                if let (Op::Derived { rel, .. }, false) = (&op, columns.is_empty()) {
                    let names = columns.iter().map(|c| c.name.value.to_lowercase());
                    self.relations[rel.0].columns = Some(names.collect());
                }
                op
            }
            TableFactor::UNNEST {
                array_exprs, alias, ..
            } => {
                let args = self.exprs(array_exprs);
                self.table_function("unnest", args, alias.as_ref())
            }
            TableFactor::JsonTable {
                json_expr,
                columns,
                alias,
                ..
            } => {
                fn names(columns: &[ast::JsonTableColumn], out: &mut Vec<String>) {
                    for column in columns {
                        match column {
                            ast::JsonTableColumn::Named(c) => out.push(c.name.value.to_lowercase()),
                            ast::JsonTableColumn::ForOrdinality(c) => {
                                out.push(c.value.to_lowercase())
                            }
                            ast::JsonTableColumn::Nested(n) => names(&n.columns, out),
                        }
                    }
                }
                let args = self.exprs([json_expr]);
                let op = self.table_function("json_table", args, alias.as_ref());
                if let Op::Derived { rel, .. } = &op {
                    let mut listed = vec![];
                    names(columns, &mut listed);
                    self.relations[rel.0].columns = Some(listed);
                }
                op
            }
            TableFactor::Pivot {
                table,
                aggregate_functions,
                value_column,
                value_source: ast::PivotValueSource::List(values),
                alias,
                ..
            } => {
                let alias = &alias.clone().unwrap_or_else(nameless);
                self.scopes.push(vec![]);
                let input = self.source(table, false);
                let used = aggregate_functions
                    .iter()
                    .map(|f| &f.expr)
                    .chain(value_column);
                let used = self.exprs(used);
                let items = self.items(&[ast::SelectItem::Wildcard(Default::default())]);
                self.scopes.pop();
                let columns: Columns = used.iter().flat_map(Expr::columns).collect();
                // What is neither counted nor turned is grouped by.
                let mut items: Vec<Item> = items
                    .into_iter()
                    .filter(|i| i.expr.as_column().is_none_or(|c| !columns.contains(c)))
                    .collect();
                let keys: Vec<Expr> = items.iter().map(|i| i.expr.clone()).collect();
                let new = values.iter().map(|v| Item {
                    expr: used[0].clone(),
                    name: Some(match (&v.alias, &v.expr) {
                        (Some(alias), _) => alias.value.to_lowercase(),
                        (None, ast::Expr::Identifier(i)) => i.value.to_lowercase(),
                        (None, other) => other.to_string().trim_matches('\'').to_lowercase(),
                    }),
                });
                items.extend(new);
                let aggregates = vec![used[0].clone()];
                let body = Op::Project {
                    input: Box::new(Op::Aggregate {
                        input: Box::new(input),
                        keys,
                        aggregates,
                        distinct: false,
                        grouping: Grouping::Pivot,
                        always: 0,
                    }),
                    items,
                };
                self.place(body, alias, false, true, true)
            }
            TableFactor::Unpivot {
                table,
                value,
                name,
                columns,
                alias,
                ..
            } => {
                let alias = &alias.clone().unwrap_or_else(nameless);
                self.scopes.push(vec![]);
                let input = self.source(table, false);
                let turned = self.exprs(columns.iter().map(|c| &c.expr));
                let mut items = self.items(&[ast::SelectItem::Wildcard(Default::default())]);
                self.scopes.pop();
                let gone: Columns = turned.iter().flat_map(Expr::columns).collect();
                items.retain(|i| i.expr.as_column().is_none_or(|c| !gone.contains(c)));
                for name in [name.value.to_lowercase(), value.to_string().to_lowercase()] {
                    items.push(Item {
                        expr: Expr::Call {
                            name: UNPIVOT.into(),
                            args: turned.clone(),
                        },
                        name: Some(name),
                    });
                }
                let body = Op::Project {
                    input: Box::new(input),
                    items,
                };
                self.place(body, alias, false, true, true)
            }
            other => {
                let rel = self.relation("unknown".into(), None);
                Op::Unknown {
                    reason: "table source is not supported".into(),
                    sql: other.to_string(),
                    rel: Some(rel),
                }
            }
        }
    }

    fn relation(&mut self, alias: String, table: Option<String>) -> RelId {
        let rel = RelId(self.relations.len());
        let taken = self.relations.iter().any(|r| r.name == alias);
        let name = if taken {
            format!("{alias}#{}", rel.0)
        } else {
            alias.clone()
        };
        self.relations.push(Relation {
            name,
            table,
            columns: None,
            origins: vec![],
            shared: false,
            index_hints: vec![],
            schema: None,
        });
        self.scopes
            .last_mut()
            .expect("inside a query")
            .push((alias, rel));
        rel
    }

    fn has_column(&self, rel: RelId, name: &str) -> bool {
        self.columns(rel).is_some_and(|c| c.contains(&name))
    }

    fn is_known(&self, rel: RelId) -> bool {
        self.columns(rel).is_some()
    }

    fn columns(&self, rel: RelId) -> Option<Vec<&str>> {
        let relation = &self.relations[rel.0];
        if let Some(columns) = &relation.columns {
            return Some(columns.iter().map(String::as_str).collect());
        }
        let table = self.catalog.table(relation.table.as_deref()?)?;
        Some(table.columns.iter().map(|c| c.name.as_str()).collect())
    }

    /// A column of a relation in scope, seen through merged derived tables.
    fn resolved(&self, rel: RelId, name: &str) -> Expr {
        let merged = self.merged.get(&rel);
        let expr = merged.and_then(|m| m.iter().find(|(n, _)| n == name));
        expr.map(|(_, e)| e.clone()).unwrap_or_else(|| {
            Expr::Column(ColumnRef {
                rel,
                name: name.to_string(),
            })
        })
    }

    fn items(&mut self, projection: &[ast::SelectItem]) -> Vec<Item> {
        let mut items = vec![];
        for item in projection {
            let rels: Vec<RelId> = match item {
                ast::SelectItem::UnnamedExpr(e) => {
                    // Through a merged derived table the expression can be a
                    // column of another name, so keep the one written here.
                    let name = match e {
                        ast::Expr::Identifier(i) => Some(i.value.to_lowercase()),
                        ast::Expr::CompoundIdentifier(parts) => {
                            parts.last().map(|i| i.value.to_lowercase())
                        }
                        _ => None,
                    };
                    items.push(Item {
                        expr: self.expr(e),
                        name,
                    });
                    continue;
                }
                ast::SelectItem::ExprWithAlias { expr, alias } => {
                    let name = Some(alias.value.to_lowercase());
                    items.push(Item {
                        expr: self.expr(expr),
                        name,
                    });
                    continue;
                }
                ast::SelectItem::Wildcard(_) => self
                    .scopes
                    .last()
                    .into_iter()
                    .flatten()
                    .map(|(_, r)| *r)
                    .collect(),
                ast::SelectItem::QualifiedWildcard(
                    ast::SelectItemQualifiedWildcardKind::ObjectName(name),
                    _,
                ) => {
                    let name = last_name(name);
                    let scope = self.scopes.last().into_iter().flatten();
                    scope.filter(|(n, _)| *n == name).map(|(_, r)| *r).collect()
                }
                _ => vec![],
            };
            let mixed = |r: &RelId| self.is_known(*r) || self.functions.contains(r);
            if !rels.is_empty() && rels.iter().all(mixed) && !rels.iter().all(|r| self.is_known(*r))
            {
                items.push(Item {
                    expr: Expr::Call {
                        name: COLUMNS.into(),
                        args: vec![],
                    },
                    name: None,
                });
                continue;
            }
            if rels.is_empty() || !rels.iter().all(|r| self.is_known(*r)) {
                items.push(Item {
                    expr: unknown("cannot expand *", item),
                    name: None,
                });
                continue;
            }
            let all = matches!(item, ast::SelectItem::Wildcard(_));
            let mut listed: Vec<(RelId, &str)> = vec![];
            for rel in rels {
                let columns = self.columns(rel).unwrap_or_default();
                listed.extend(columns.into_iter().map(|c| (rel, c)));
            }
            if all {
                // `*` lists the columns of USING once, in front.
                listed.retain(|(rel, c)| !self.hidden.contains(&(*rel, c.to_string())));
                listed.sort_by_key(|(rel, c)| !self.common.contains(&(*rel, c.to_string())));
            }
            items.extend(listed.into_iter().map(|(rel, c)| Item {
                expr: self.resolved(rel, c),
                name: Some(c.to_string()),
            }));
        }
        items
    }

    /// A GROUP BY or ORDER BY key: a position, a select alias, or an expression.
    /// ORDER BY prefers aliases over columns and GROUP BY the other way round.
    fn key(&mut self, expr: &ast::Expr, items: &[Item], alias_first: bool) -> Expr {
        if let ast::Expr::Value(v) = expr
            && let ast::Value::Number(n, _) = &v.value
        {
            let item = n
                .parse::<usize>()
                .ok()
                .and_then(|n| items.get(n.wrapping_sub(1)));
            return match item {
                Some(item) => item.expr.clone(),
                None => unknown("position is out of range", expr),
            };
        }
        if let ast::Expr::Identifier(ident) = expr
            && !alias_first
        {
            let direct = self.expr(expr);
            if !matches!(direct, Expr::Unknown { .. }) {
                return direct;
            }
            return find_alias(&ident.value, items).unwrap_or(direct);
        }
        self.aliased(expr, items)
    }

    /// Lowers an expression in which a bare select alias may appear on its own
    /// or as a direct operand, as in `HAVING total > 5`.
    fn aliased(&mut self, expr: &ast::Expr, items: &[Item]) -> Expr {
        match expr {
            ast::Expr::Identifier(ident) => {
                find_alias(&ident.value, items).unwrap_or_else(|| self.expr(expr))
            }
            ast::Expr::Nested(inner) => self.aliased(inner, items),
            ast::Expr::BinaryOp { left, op, right } => {
                let (l, r) = (self.aliased(left, items), self.aliased(right, items));
                binary(op, l, r)
            }
            other => self.expr(other),
        }
    }

    fn column(&self, qualifier: Option<&str>, name: &str, sql: &dyn ToString) -> Expr {
        self.column_of(None, qualifier, name, sql)
    }

    fn column_of(
        &self,
        schema: Option<&str>,
        qualifier: Option<&str>,
        name: &str,
        sql: &dyn ToString,
    ) -> Expr {
        let name = name.to_lowercase();
        let qualifier = qualifier.map(str::to_lowercase);
        for scope in self.scopes.iter().rev() {
            let mut matches = scope.iter().filter(|(alias, rel)| match &qualifier {
                Some(q) => {
                    // `sales.items.id`, next to an `items` of another schema
                    let own = self.relations[rel.0].schema.as_deref();
                    let other = own.is_some() && schema.is_some() && own != schema;
                    alias == q && !other
                }
                None => {
                    self.has_column(*rel, &name) && !self.hidden.contains(&(*rel, name.clone()))
                }
            });
            match (matches.next(), matches.next()) {
                (Some(_), Some(_)) => return unknown("ambiguous column", sql.to_string()),
                (Some((_, rel)), None) => {
                    // A table outside the schema could own this name as well.
                    let hidden = scope.iter().any(|(_, r)| !self.is_known(*r));
                    if qualifier.is_none() && hidden {
                        return unknown("ambiguous column", sql.to_string());
                    }
                    let system: &[&str] = match self.catalog.rules.engine {
                        Engine::Oracle => &["rowid", "ora_rowscn"],
                        Engine::PostgreSql => &["ctid", "xmin", "xmax", "cmin", "cmax", "tableoid"],
                        Engine::Sqlite => &["rowid", "oid", "_rowid_"],
                        _ => &[],
                    };
                    if system.contains(&name.as_str()) && !self.has_column(*rel, &name) {
                        break;
                    }
                    if self.extra.contains(&name) && !self.has_column(*rel, &name) {
                        break;
                    }
                    if self.is_known(*rel) && !self.has_column(*rel, &name) {
                        return unknown("column is not in the schema", sql.to_string());
                    }
                    return self.resolved(*rel, &name);
                }
                (None, _) if qualifier.is_none() => {
                    if scope.iter().any(|(_, r)| !self.is_known(*r)) {
                        break;
                    }
                }
                (None, _) => {}
            }
        }
        if self.extra.contains(&name) {
            return Expr::Call { name, args: vec![] };
        }
        let rowid = ["rowid", "oid", "_rowid_"];
        if self.catalog.rules.is_sqlite() && rowid.contains(&name.as_str()) {
            return self.rowid(qualifier.as_deref());
        }
        if self.catalog.rules.is_oracle() {
            let pseudo = [
                "rownum",
                "rowid",
                "level",
                "sysdate",
                "systimestamp",
                "user",
                "uid",
                "nextval",
                "currval",
                "ora_rowscn",
                "connect_by_isleaf",
                "connect_by_iscycle",
                "current_date",
                "current_timestamp",
                "localtimestamp",
                "column_value",
            ];
            if pseudo.contains(&name.as_str()) {
                return Expr::Call { name, args: vec![] };
            }
        }
        if self.catalog.rules.is_postgres() {
            // Every table has these, and a table name alone means its whole row.
            let system = ["ctid", "xmin", "xmax", "cmin", "cmax", "tableoid"];
            let row = |scope: &Scope| scope.iter().any(|(alias, _)| *alias == name);
            if system.contains(&name.as_str())
                || (qualifier.is_none() && self.scopes.iter().any(row))
            {
                return Expr::Call { name, args: vec![] };
            }
        }
        unknown("cannot resolve column", sql.to_string())
    }

    fn exprs<'b>(&mut self, list: impl IntoIterator<Item = &'b ast::Expr>) -> Vec<Expr> {
        list.into_iter().map(|e| self.expr(e)).collect()
    }

    fn boxed(&mut self, expr: &ast::Expr) -> Box<Expr> {
        Box::new(self.expr(expr))
    }

    fn expr(&mut self, expr: &ast::Expr) -> Expr {
        use ast::Expr as E;
        match expr {
            E::Identifier(ident) if ident.value.starts_with('@') => Expr::Param {
                name: ident.value.clone(),
                class: self.params.get(&ident.value.to_lowercase()).cloned(),
            },
            E::Identifier(ident) if is_default(expr) => Expr::Call {
                name: ident.value.to_lowercase(),
                args: vec![],
            },
            E::Identifier(ident) => self.column(None, &ident.value, expr),
            E::CompoundIdentifier(parts) if parts.len() >= 2 => {
                let n = parts.len();
                let schema = n.checked_sub(3).map(|i| parts[i].value.to_lowercase());
                self.column_of(
                    schema.as_deref(),
                    Some(&parts[n - 2].value),
                    &parts[n - 1].value,
                    expr,
                )
            }
            E::Nested(inner) => self.expr(inner),
            E::Value(v) => literal(&v.value),
            E::TypedString(t) => Expr::Literal {
                kind: match self.catalog.rules.is_oracle()
                    && t.data_type
                        .to_string()
                        .to_uppercase()
                        .starts_with("TIMESTAMP")
                {
                    true => LiteralKind::Timestamp,
                    false => LiteralKind::String,
                },
                value: t.value.value.to_string(),
            },
            E::Interval(i) => {
                let value = self.expr(&i.value);
                Expr::Call {
                    name: "interval".into(),
                    args: vec![value],
                }
            }
            E::BinaryOp { left, op, right } if regex_operator(op).is_none() => {
                let (l, r) = (self.expr(left), self.expr(right));
                if self.catalog.rules.is_postgres()
                    && *op == Bin::Eq
                    && let (Expr::Column(c), Some(value)) = (&l, truth(&r))
                    && self.class(c) == Some(&TypeClass::Named("boolean".into()))
                {
                    return if value { l } else { not(l) };
                }
                binary(op, l, r)
            }
            E::UnaryOp { op, expr: inner } => {
                let arg = self.expr(inner);
                match (op, arg) {
                    (UnaryOperator::Not | UnaryOperator::BangNot, arg) => not(arg),
                    (UnaryOperator::Plus, arg) => arg,
                    (
                        UnaryOperator::Minus,
                        Expr::Literal {
                            kind: LiteralKind::Number,
                            value,
                        },
                    ) => Expr::Literal {
                        kind: LiteralKind::Number,
                        value: format!("-{value}"),
                    },
                    (op, arg) => Expr::Call {
                        name: op.to_string(),
                        args: vec![arg],
                    },
                }
            }
            E::IsNull(e) => Expr::IsNull { arg: self.boxed(e) },
            E::IsNotNull(e) => not(Expr::IsNull { arg: self.boxed(e) }),
            E::In {
                expr: arg,
                target,
                negated,
                ..
            } => {
                let arg = self.boxed(arg);
                let result = match target {
                    // Never true, and true for NULL when negated.
                    ast::InTarget::List(list) if list.is_empty() => Expr::Call {
                        name: "in_nothing".into(),
                        args: vec![*arg],
                    },
                    ast::InTarget::List(list) => Expr::InList {
                        arg,
                        list: self.exprs(list),
                    },
                    ast::InTarget::Subquery(q) => Expr::InQuery {
                        arg,
                        query: Box::new(self.query(q)),
                    },
                    _ => return unknown("IN target is not supported", expr),
                };
                if *negated { not(result) } else { result }
            }
            E::Between {
                expr: arg,
                negated,
                low,
                high,
            } => {
                let (arg, low, high) = (self.boxed(arg), self.boxed(low), self.boxed(high));
                let result = Expr::Between { arg, low, high };
                if *negated { not(result) } else { result }
            }
            E::Like {
                negated,
                expr: arg,
                pattern,
                ..
            } => {
                let result = Expr::Like {
                    arg: self.boxed(arg),
                    pattern: self.boxed(pattern),
                };
                if *negated { not(result) } else { result }
            }
            E::RLike {
                negated,
                expr: arg,
                pattern,
                ..
            } => {
                let result = Expr::Regexp {
                    op: "regexp".into(),
                    arg: self.boxed(arg),
                    pattern: self.boxed(pattern),
                };
                if *negated { not(result) } else { result }
            }
            E::ILike {
                negated,
                expr: arg,
                pattern,
                ..
            } => {
                let result = self.pattern("ilike", arg, pattern);
                if *negated { not(result) } else { result }
            }
            E::SimilarTo {
                negated,
                expr: arg,
                pattern,
                ..
            } => {
                let result = self.pattern("similar to", arg, pattern);
                if *negated { not(result) } else { result }
            }
            E::BinaryOp { left, op, right } if regex_operator(op).is_some() => {
                let (name, negated) = regex_operator(op).expect("just checked");
                let result = self.pattern(name, left, right);
                if negated { not(result) } else { result }
            }
            // `a = ANY ($1)` is how many drivers pass a list.
            E::AnyOp {
                left,
                compare_op: Bin::Eq,
                right,
                ..
            } => self.any(left, right),
            E::AllOp {
                left,
                compare_op: Bin::NotEq,
                right,
            } => match self.any(left, right) {
                // True for an empty array, whatever `left` is.
                Expr::InList { arg, mut list } => {
                    list.insert(0, *arg);
                    Expr::Call {
                        name: "<> all".into(),
                        args: list,
                    }
                }
                other => not(other),
            },
            // Nothing is concluded from these but what the subquery reads.
            E::AnyOp {
                left,
                compare_op,
                right,
                ..
            }
            | E::AllOp {
                left,
                compare_op,
                right,
            } => {
                let word = if matches!(expr, E::AnyOp { .. }) {
                    "any"
                } else {
                    "all"
                };
                Expr::Call {
                    name: format!("{compare_op} {word}"),
                    args: vec![self.expr(left), self.expr(right)],
                }
            }
            E::MatchAgainst {
                columns,
                opt_search_modifier,
                ..
            } => {
                let boolean = matches!(
                    opt_search_modifier,
                    Some(ast::SearchModifier::InBooleanMode)
                );
                let columns = columns.iter().map(|c| {
                    let table = schema_of(c);
                    self.column(table.as_deref(), &last_name(c), c)
                });
                Expr::Call {
                    args: columns.collect(),
                    // MyISAM does without an index in boolean mode.
                    name: if boolean { MATCH_BOOLEAN } else { MATCH }.into(),
                }
            }
            E::MemberOf(m) => Expr::Call {
                name: "member_of".into(),
                args: vec![self.expr(&m.value), self.expr(&m.array)],
            },
            E::Position { expr: what, r#in } => Expr::Call {
                name: "position".into(),
                args: vec![self.expr(what), self.expr(r#in)],
            },
            E::Overlay {
                expr: arg,
                overlay_what,
                overlay_from,
                overlay_for,
            } => {
                let mut args = self.exprs([&**arg, &**overlay_what, &**overlay_from]);
                args.extend(self.exprs(overlay_for.as_deref()));
                Expr::Call {
                    name: "overlay".into(),
                    args,
                }
            }
            E::Prefixed { value, .. } => self.expr(value),
            E::OuterJoin(inner) => self.expr(inner),
            // The same column of the row above.
            E::Prior(inner) => {
                let mut above = self.expr(inner);
                if let Some((here, prior)) = self.prior {
                    let names = self.columns(prior).unwrap_or_default();
                    let names: Vec<String> = names.into_iter().map(str::to_string).collect();
                    above.replace_columns(&|c| {
                        (c.rel == here || names.contains(&c.name)).then(|| {
                            Expr::Column(ColumnRef {
                                rel: prior,
                                name: c.name.clone(),
                            })
                        })
                    });
                }
                above
            }
            E::IsNormalized { expr: arg, .. } => Expr::Call {
                name: "is_normalized".into(),
                args: vec![self.expr(arg)],
            },
            E::CompoundFieldAccess { root, access_chain } => {
                let mut args = vec![self.expr(root)];
                for access in access_chain {
                    use ast::Subscript as S;
                    if let ast::AccessExpr::Subscript(subscript) = access {
                        let bounds = match subscript {
                            S::Index { index } => vec![index],
                            S::Slice {
                                lower_bound,
                                upper_bound,
                                stride,
                            } => {
                                let bounds = [lower_bound, upper_bound, stride];
                                bounds.into_iter().flatten().collect()
                            }
                        };
                        args.extend(self.exprs(bounds));
                    }
                }
                Expr::Call {
                    name: "part_of".into(),
                    args,
                }
            }
            E::IsNotDistinctFrom(left, right) => Expr::Compare {
                op: CompareOp::NullSafeEq,
                left: self.boxed(left),
                right: self.boxed(right),
            },
            E::IsDistinctFrom(left, right) => not(Expr::Compare {
                op: CompareOp::NullSafeEq,
                left: self.boxed(left),
                right: self.boxed(right),
            }),
            E::IsTrue(inner) => match self.expr(inner) {
                column @ Expr::Column(_) if self.catalog.rules.is_postgres() => column,
                other => Expr::Call {
                    name: "is_true".into(),
                    args: vec![other],
                },
            },
            E::IsNotTrue(e)
            | E::IsFalse(e)
            | E::IsNotFalse(e)
            | E::IsUnknown(e)
            | E::IsNotUnknown(e) => Expr::Call {
                name: "is_truth_value".into(),
                args: vec![self.expr(e)],
            },
            E::Tuple(parts) => Expr::Call {
                name: ROW.into(),
                args: self.exprs(parts),
            },
            E::Array(array) => Expr::Call {
                name: "array".into(),
                args: self.exprs(&array.elem),
            },
            E::AtTimeZone {
                timestamp,
                time_zone,
            } => Expr::Call {
                name: "at_time_zone".into(),
                args: vec![self.expr(timestamp), self.expr(time_zone)],
            },
            E::Exists { subquery, negated } => {
                let result = Expr::Exists {
                    query: Box::new(self.query(subquery)),
                };
                if *negated { not(result) } else { result }
            }
            E::Subquery(q) => Expr::Scalar {
                query: Box::new(self.query(q)),
            },
            E::Cast {
                expr: arg,
                data_type,
                ..
            } => {
                let arg = self.expr(arg);
                let name = data_type.to_string().to_lowercase();
                // PostgreSQL writes casts into index definitions that a query
                // leaves out: a constant is still one, and text stays text.
                let text = name == "text"
                    || name.starts_with("character varying")
                    || name.starts_with("varchar");
                let same = match &arg {
                    Expr::Literal { .. } | Expr::Param { .. } => true,
                    Expr::Call { name, .. } => name == "array",
                    Expr::Column(c) => text && self.is_text(c),
                    _ => false,
                };
                if self.catalog.rules.is_postgres() && same {
                    return arg;
                }
                Expr::Call {
                    name: format!("cast_{name}"),
                    args: vec![arg],
                }
            }
            E::Collate {
                expr: arg,
                collation,
            } => Expr::Call {
                name: format!("collate_{}", last_name(collation)),
                args: vec![self.expr(arg)],
            },
            // CONVERT(date, c) is CAST(c AS date).
            E::Convert {
                expr: arg,
                data_type,
                ..
            } => Expr::Call {
                name: match data_type {
                    Some(t) => format!("cast_{}", t.to_string().to_lowercase()),
                    None => "convert".into(),
                },
                args: vec![self.expr(arg)],
            },
            E::Case {
                operand,
                conditions,
                else_result,
                ..
            } => {
                // CASE a WHEN 1 is CASE WHEN a = 1, which Oracle turns around in
                // the definition of an index.
                let operand = operand.as_deref().map(|o| self.boxed(o));
                let mut args = vec![];
                for when in conditions {
                    let condition = self.expr(&when.condition);
                    args.push(match &operand {
                        Some(operand) => Expr::Compare {
                            op: CompareOp::Eq,
                            left: operand.clone(),
                            right: Box::new(condition),
                        },
                        None => condition,
                    });
                    args.push(self.expr(&when.result));
                }
                args.extend(self.exprs(else_result.as_deref()));
                Expr::Call {
                    name: "case".into(),
                    args,
                }
            }
            E::Extract {
                field, expr: arg, ..
            } => Expr::Call {
                name: format!("extract_{}", field.to_string().to_lowercase()),
                args: vec![self.expr(arg)],
            },
            E::Substring {
                expr: arg,
                substring_from,
                substring_for,
                ..
            } => {
                let mut args = vec![self.expr(arg)];
                args.extend(self.exprs(substring_from.as_deref()));
                args.extend(self.exprs(substring_for.as_deref()));
                Expr::Call {
                    name: "substring".into(),
                    args,
                }
            }
            E::Trim {
                expr: arg,
                trim_what,
                ..
            } => {
                let mut args = vec![self.expr(arg)];
                args.extend(self.exprs(trim_what.as_deref()));
                Expr::Call {
                    name: "trim".into(),
                    args,
                }
            }
            E::Ceil { expr: arg, .. } => Expr::Call {
                name: "ceil".into(),
                args: vec![self.expr(arg)],
            },
            E::Floor { expr: arg, .. } => Expr::Call {
                name: "floor".into(),
                args: vec![self.expr(arg)],
            },
            E::Function(f) => self.function(f),
            other => unknown("expression is not supported yet", other),
        }
    }

    /// The number that SQLite gives each row. An INTEGER PRIMARY KEY is another
    /// name for it, and otherwise nothing is known about it but that it is fast.
    fn rowid(&self, qualifier: Option<&str>) -> Expr {
        let scope = self.scopes.last().into_iter().flatten();
        let mut named = scope.filter(|(alias, _)| qualifier.is_none_or(|q| q == alias));
        let key = named.next().and_then(|(_, rel)| {
            let table = self
                .catalog
                .table(self.relations[rel.0].table.as_deref()?)?;
            let [part] = table.primary()?.parts.as_slice() else {
                return None;
            };
            let integer = table.column(&part.column)?.data_type == "integer";
            (integer && !table.heap).then(|| ColumnRef {
                rel: *rel,
                name: part.column.clone(),
            })
        });
        key.map_or_else(
            || Expr::Call {
                name: "rowid".into(),
                args: vec![],
            },
            Expr::Column,
        )
    }

    fn class(&self, column: &ColumnRef) -> Option<&TypeClass> {
        let table = self.relations[column.rel.0].table.as_deref()?;
        Some(&self.catalog.table(table)?.column(&column.name)?.class)
    }

    fn is_text(&self, column: &ColumnRef) -> bool {
        matches!(self.class(column), Some(TypeClass::String(_)))
    }

    fn pattern(&mut self, op: &str, arg: &ast::Expr, pattern: &ast::Expr) -> Expr {
        Expr::Regexp {
            op: op.to_string(),
            arg: self.boxed(arg),
            pattern: self.boxed(pattern),
        }
    }

    /// `left = ANY (right)`, where `right` is an array or a query.
    fn any(&mut self, left: &ast::Expr, right: &ast::Expr) -> Expr {
        let mut right = right;
        while let ast::Expr::Nested(inner) = right {
            right = inner;
        }
        let arg = self.boxed(left);
        match right {
            ast::Expr::Subquery(q) => Expr::InQuery {
                arg,
                query: Box::new(self.query(q)),
            },
            other => {
                // `array['a', 'b']`, which pg_dump also writes for IN.
                let list = match self.expr(other) {
                    Expr::Call { name, args } if name == "array" || name == ROW => args,
                    other => vec![other],
                };
                Expr::InList { arg, list }
            }
        }
    }

    /// `func(args) OVER (...)`, with the parts of named windows filled in.
    fn window(&mut self, func: String, args: Vec<Expr>, over: &ast::WindowType) -> Expr {
        let mut specs = vec![];
        let mut next = match over {
            ast::WindowType::WindowSpec(spec) => {
                specs.push(spec.clone());
                spec.window_name.clone()
            }
            ast::WindowType::NamedWindow(name) => Some(name.clone()),
        };
        while let Some(name) = next {
            let same =
                |w: &&ast::NamedWindowDefinition| w.0.value.eq_ignore_ascii_case(&name.value);
            // More steps than windows means that they name each other.
            let found = self.windows.iter().find(same);
            next = match found.filter(|_| specs.len() <= self.windows.len()) {
                Some(ast::NamedWindowDefinition(_, ast::NamedWindowExpr::WindowSpec(spec))) => {
                    specs.push(spec.clone());
                    spec.window_name.clone()
                }
                Some(ast::NamedWindowDefinition(_, ast::NamedWindowExpr::NamedWindow(name))) => {
                    Some(name.clone())
                }
                None => return unknown("window is not defined", over),
            };
        }
        // Only one of them may have each part.
        let partition = specs.iter().flat_map(|s| &s.partition_by);
        let partition = self.exprs(partition);
        let order: Vec<SortKey> = specs
            .iter()
            .flat_map(|s| &s.order_by)
            .map(|o| SortKey {
                expr: self.expr(&o.expr),
                desc: is_desc(&o.options),
                nulls_first: self.nulls_first(&o.options),
            })
            .collect();
        let frame = specs.iter().find_map(|s| s.window_frame.as_ref());
        let to_the_end = frame
            .is_some_and(|f| matches!(f.end_bound, Some(ast::WindowFrameBound::Following(None))));
        let running = [
            "row_number",
            "rank",
            "dense_rank",
            "lag",
            "lead",
            "first_value",
            "nth_value",
        ];
        let ranks_all = ["ntile", "percent_rank", "cume_dist"].contains(&func.as_str());
        let running = running.contains(&func.as_str());
        // Only PostgreSQL returns the first value before it has seen the last,
        // and SQLite looks one row ahead by reading to the end.
        let rules = self.catalog.rules;
        let picks = ["first_value", "nth_value"].contains(&func.as_str());
        let ranks_all = ranks_all
            || (picks && to_the_end && !rules.is_postgres())
            || (func == "lead" && rules.is_sqlite());
        // Oracle keeps all rows for anything but ranks and frames of rows that
        // end at the current one.
        let ends_here = frame.is_some_and(|f| {
            let end = &f.end_bound;
            f.units == ast::WindowFrameUnits::Rows
                && matches!(end, None | Some(ast::WindowFrameBound::CurrentRow))
        });
        let ranks = ["row_number", "rank", "dense_rank"].contains(&func.as_str());
        let ranks_all = ranks_all || (rules.is_oracle() && !ranks && !ends_here);
        let whole =
            ranks_all || (!running && (to_the_end || (order.is_empty() && frame.is_none())));
        Expr::Window {
            func,
            args,
            partition,
            order,
            whole,
        }
    }

    fn function(&mut self, f: &ast::Function) -> Expr {
        let name = last_name(&f.name);
        let mut args = vec![];
        let mut distinct = false;
        match &f.args {
            ast::FunctionArguments::None => {}
            // array(select id from c)
            ast::FunctionArguments::Subquery(query) => args.push(Expr::Scalar {
                query: Box::new(self.query(query)),
            }),
            ast::FunctionArguments::List(list) => {
                distinct = matches!(
                    list.duplicate_treatment,
                    Some(ast::DuplicateTreatment::Distinct)
                );
                for (i, arg) in list.args.iter().enumerate() {
                    let word = matches!(
                        arg,
                        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(
                            ast::Expr::Identifier(_)
                        ))
                    );
                    let unit = WITH_UNIT.contains(&name.as_str());
                    let sequence = ["nextval", "lastval", "setval"].contains(&name.as_str())
                        && self.catalog.rules.is_mysql();
                    // XMLELEMENT(e, a): the name of the element.
                    let element = name == "xmlelement" && self.catalog.rules.is_oracle();
                    if i == 0 && word && (unit || sequence || element) {
                        continue;
                    }
                    match arg {
                        // JSON_OBJECT('id' VALUE id)
                        ast::FunctionArg::ExprNamed {
                            arg: ast::FunctionArgExpr::Expr(e),
                            ..
                        }
                        | ast::FunctionArg::Named {
                            arg: ast::FunctionArgExpr::Expr(e),
                            ..
                        }
                        | ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(e)) => {
                            args.push(self.expr(e))
                        }
                        // count(*) counts rows and reads no column.
                        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Wildcard) => {}
                        // to_jsonb(u.*)
                        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::QualifiedWildcard(
                            name,
                        )) => args.push(Expr::Call {
                            name: last_name(name),
                            args: vec![],
                        }),
                        _ => return unknown("unsupported argument", f),
                    }
                }
                // GROUP_CONCAT(x ORDER BY y): y is read like an argument.
                for clause in &list.clauses {
                    match clause {
                        ast::FunctionArgumentClause::OrderBy(keys) => {
                            args.extend(keys.iter().map(|k| self.expr(&k.expr)))
                        }
                        ast::FunctionArgumentClause::Separator(_)
                        | ast::FunctionArgumentClause::IgnoreOrRespectNulls(_)
                        | ast::FunctionArgumentClause::Limit(_) => {}
                        _ => return unknown("unsupported argument", f),
                    }
                }
            }
        }
        // Oracle stores TRUNC(d, 'MM') as TRUNC("D",'fmmm').
        if ["trunc", "round"].contains(&name.as_str())
            && self.catalog.rules.is_oracle()
            && let Some(Expr::Literal { value, .. }) = args.get_mut(1)
        {
            *value = value.to_lowercase().replacen("'fm", "'", 1);
        }
        if name == "regexp_like" && args.len() == 2 {
            let pattern = Box::new(args.remove(1));
            return Expr::Regexp {
                op: "regexp".into(),
                arg: Box::new(args.remove(0)),
                pattern,
            };
        }
        if let Some(filter) = &f.filter {
            args.push(self.expr(filter));
        }
        args.extend(f.within_group.iter().map(|k| self.expr(&k.expr)));
        if let Some(over) = &f.over {
            return self.window(name, args, over);
        }
        // With two arguments, these are ordinary functions of SQLite.
        let scalar = self.catalog.rules.is_sqlite()
            && ["min", "max"].contains(&name.as_str())
            && args.len() > 1;
        if (AGGREGATES.contains(&name.as_str()) && !scalar)
            || self.catalog.aggregates.contains(&name)
            || !f.within_group.is_empty()
        {
            Expr::Aggregate {
                func: name,
                args,
                distinct,
            }
        } else {
            Expr::Call { name, args }
        }
    }
}

/// For a subquery in FROM without a name. No column can be asked of it by one.
fn nameless() -> ast::TableAlias {
    ast::TableAlias {
        explicit: false,
        name: ast::Ident::new("(subquery)"),
        columns: vec![],
        at: None,
    }
}

/// Splits a condition at its ANDs.
fn conjuncts<'b>(expr: &'b ast::Expr, out: &mut Vec<&'b ast::Expr>) {
    match expr {
        ast::Expr::BinaryOp {
            left,
            op: Bin::And,
            right,
        } => {
            conjuncts(left, out);
            conjuncts(right, out);
        }
        ast::Expr::Nested(inner) => conjuncts(inner, out),
        other => out.push(other),
    }
}

/// The count in `ROWNUM <= 10`.
fn rows_wanted(expr: &ast::Expr) -> Option<ast::Expr> {
    let counts = |e: &ast::Expr| matches!(e, ast::Expr::Identifier(i) if i.value.eq_ignore_ascii_case("rownum"));
    match expr {
        ast::Expr::BinaryOp {
            left,
            op: Bin::Lt | Bin::LtEq | Bin::Eq,
            right,
        } if counts(left) => Some((**right).clone()),
        ast::Expr::BinaryOp {
            left,
            op: Bin::Gt | Bin::GtEq,
            right,
        } if counts(right) => Some((**left).clone()),
        _ => None,
    }
}

/// Expressions marked with `(+)`.
fn outer_columns(expr: &ast::Expr) -> Vec<&ast::Expr> {
    use ast::Expr as E;
    let mut open = vec![expr];
    let mut found = vec![];
    while let Some(e) = open.pop() {
        match e {
            E::OuterJoin(inner) => found.push(&**inner),
            E::BinaryOp { left, right, .. } => open.extend([&**left, &**right]),
            E::Nested(e) | E::IsNull(e) | E::IsNotNull(e) => open.push(e),
            E::UnaryOp { expr, .. } | E::Cast { expr, .. } => open.push(expr),
            E::Trim { expr, .. } | E::Extract { expr, .. } => open.push(expr),
            E::Substring {
                expr,
                substring_from,
                substring_for,
                ..
            } => {
                open.push(expr);
                open.extend(substring_from.as_deref());
                open.extend(substring_for.as_deref());
            }
            E::Case {
                operand,
                conditions,
                else_result,
                ..
            } => {
                open.extend(operand.as_deref());
                open.extend(else_result.as_deref());
                open.extend(conditions.iter().flat_map(|w| [&w.condition, &w.result]));
            }
            E::Between {
                expr, low, high, ..
            } => open.extend([&**expr, &**low, &**high]),
            E::Like { expr, pattern, .. } => open.extend([&**expr, &**pattern]),
            E::In { expr, .. } => open.push(expr),
            E::Function(f) => {
                if let ast::FunctionArguments::List(list) = &f.args {
                    open.extend(list.args.iter().filter_map(|a| match a {
                        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(e)) => Some(e),
                        _ => None,
                    }));
                }
            }
            _ => {}
        }
    }
    found
}

/// Takes one table out of a list of tables. `None` in front if it was alone.
fn take_table(op: Op, rel: RelId) -> Option<(Option<Op>, Op)> {
    match op {
        Op::Join {
            kind: JoinKind::Inner,
            left,
            right,
            on: None,
        } => {
            let rest = |a: Option<Op>, b: Op| match a {
                Some(a) => Op::Join {
                    kind: JoinKind::Inner,
                    left: Box::new(a),
                    right: Box::new(b),
                    on: None,
                },
                None => b,
            };
            if left.relations().contains(&rel) {
                let (remains, found) = take_table(*left, rel)?;
                Some((Some(rest(remains, *right)), found))
            } else {
                let (remains, found) = take_table(*right, rel)?;
                Some((Some(rest(remains, *left)), found))
            }
        }
        // A merged subquery can bring several tables.
        other if other.relations().contains(&rel) => Some((None, other)),
        _ => None,
    }
}

/// What stands behind the target of a write.
enum Behind {
    /// It is no view.
    Itself,
    /// Each column of the view, with the column of the table that it shows.
    Table {
        table: String,
        columns: Vec<(String, Option<String>)>,
        defaults: BTreeSet<String>,
    },
    /// The database rejects writes to the view.
    Nothing(String),
    Unknown,
}

/// Whether writes to a view with this query are rejected. Checked on each server
/// for a dozen kinds of views; what is left out here can be rejected too.
fn is_read_only(op: &Op, kind: WriteKind, rules: &Rules) -> bool {
    // Left as a query of its own, unless a plain SELECT was merged.
    let body = match op {
        Op::Derived { queries, .. } if queries.len() == 1 => &queries[0],
        other => other,
    };
    let mut found = false;
    body.walk(&mut |op| {
        found |= match op {
            Op::Aggregate { .. } => true,
            // Not measured for other views.
            _ if rules.is_oracle() => false,
            Op::Join { .. } => rules.is_postgres() || kind == WriteKind::Delete,
            Op::Limit { .. } => !rules.is_sqlserver(),
            Op::Derived { queries, .. } => {
                rules.is_postgres() || (queries.len() > 1 && rules.is_mysql())
            }
            Op::Project { items, .. } => {
                !rules.is_sqlserver() && items.iter().any(|i| !i.expr.windows().is_empty())
            }
            _ => false,
        }
    });
    found
}

/// Marks the union that a recursive CTE consists of.
fn mark_recursive(op: &mut Op) {
    match op {
        Op::Project { input, .. } | Op::Limit { input, .. } | Op::Sort { input, .. } => {
            mark_recursive(input)
        }
        Op::Derived { recursive, .. } => *recursive = true,
        _ => {}
    }
}

/// Puts a projection on top, unless there is nothing to project.
fn projected(input: Op, items: Vec<Item>) -> Op {
    if items.is_empty() {
        return input;
    }
    Op::Project {
        input: Box::new(input),
        items,
    }
}

/// Whether a table in FROM goes by this name.
fn names_table(factor: &TableFactor, target: &str) -> bool {
    match factor {
        TableFactor::Table { name, alias, .. } => match alias {
            Some(alias) => alias.name.to_string().to_lowercase() == target,
            None => name.to_string().to_lowercase() == target || last_name(name) == target,
        },
        _ => false,
    }
}

/// Names that an outer query sees. `None` if one cannot be told.
fn output_names(query: &Op) -> Option<Vec<String>> {
    let Op::Project { items, .. } = query else {
        return None;
    };
    let name = |i: &Item| match (&i.name, &i.expr) {
        (Some(name), _) => Some(name.clone()),
        (None, Expr::Column(c)) => Some(c.name.clone()),
        (None, Expr::Unknown { .. }) => None,
        (None, Expr::Call { name, .. }) if name == COLUMNS => None,
        // Reachable only by quoting the text of the expression.
        (None, _) => Some(String::new()),
    };
    items.iter().map(name).collect()
}

/// Whether MySQL would merge a derived table into the query around it.
fn is_mergeable(input: &Op, items: &[Item], joined: bool) -> bool {
    fn is_plain(op: &Op) -> bool {
        match op {
            Op::Scan { .. } => true,
            // A union is not merged, only a derived table inside this one.
            Op::Derived { queries, .. } => matches!(queries.as_slice(), [Op::Project { .. }]),
            Op::Filter { input, .. } => is_plain(input),
            Op::Join { left, right, .. } => is_plain(left) && is_plain(right),
            _ => false,
        }
    }
    let source = match input {
        Op::Sort { input, .. } => input,
        other => other,
    };
    // On the inner side of an outer join a computed column becomes NULL for
    // unmatched rows, which the expression itself would not show.
    let simple = |i: &Item| match &i.expr {
        Expr::Column(_) => true,
        other => {
            let mut plain = !joined;
            other.walk(&mut |e| {
                plain &= e.subquery().is_none() && !matches!(e, Expr::Unknown { .. })
            });
            plain
        }
    };
    let mut size = 0;
    items.iter().for_each(|i| i.expr.walk(&mut |_| size += 1));
    // Plain columns do not grow, however many there are.
    let small = size <= MAX_MERGED || size == items.len();
    let windowed = items.iter().any(|i| !i.expr.windows().is_empty());
    small && !windowed && is_plain(source) && items.iter().all(simple)
}

/// Copies conditions on a derived table into the queries behind it, as MySQL
/// does, so that indexes inside can serve them.
fn push_down(op: &mut Op, predicate: &Expr, rules: &Rules) {
    match op {
        Op::Filter { input, .. } => push_down(input, predicate, rules),
        Op::Join {
            kind, left, right, ..
        } => {
            push_down(left, predicate, rules);
            if *kind == JoinKind::Inner {
                push_down(right, predicate, rules);
            }
        }
        Op::Derived { fence: true, .. } => {}
        Op::Derived { rel, queries, .. } => {
            let names: Option<Vec<String>> = queries.first().and_then(output_names);
            let Some(names) = names else { return };
            for part in predicate.conjuncts() {
                let columns = part.columns();
                let mut plain = !part.has_unknown() && !columns.is_empty();
                part.walk(&mut |e| plain &= e.subquery().is_none());
                if plain && columns.iter().all(|c| c.rel == *rel) {
                    let used: Option<Vec<usize>> = columns
                        .iter()
                        .map(|c| names.iter().position(|n| *n == c.name))
                        .collect();
                    if let Some(used) = used {
                        // SQLite leaves a UNION alone if any part has a window.
                        if rules.is_sqlite() && queries.len() > 1 && queries.iter().any(has_window)
                        {
                            continue;
                        }
                        for query in queries.iter_mut() {
                            push_into(query, part, &names, &used, rules);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn push_into(query: &mut Op, predicate: &Expr, names: &[String], used: &[usize], rules: &Rules) {
    let Op::Project { input, items } = query else {
        return;
    };
    // Below a LIMIT the condition would change which rows are kept, and below
    // a GROUP BY only its keys are the same for the whole group.
    let mut allowed = items.len() == names.len();
    input.walk(&mut |op| match op {
        Op::Limit { .. } | Op::Unknown { .. } => allowed = false,
        Op::Aggregate { grouping, .. } if grouping.has_totals() => allowed = false,
        Op::Aggregate { keys, .. } => {
            allowed &= used.iter().all(|i| {
                let key = items.get(*i).and_then(|i| i.expr.as_column());
                key.is_some_and(|c| keys.iter().any(|k| k.as_column() == Some(c)))
            });
        }
        _ => {}
    });
    let windows: Vec<&Expr> = items.iter().flat_map(|i| i.expr.windows()).collect();
    let partition = |w: &Expr| match w {
        Expr::Window { partition, .. } => {
            let columns = partition.iter().map(|p| p.as_column().cloned());
            columns.collect::<BTreeSet<_>>()
        }
        _ => BTreeSet::new(),
    };
    // SQLite looks only at windows with the same partition, and MariaDB not at
    // windows over groups.
    let mixed = windows
        .iter()
        .any(|w| partition(w) != partition(windows[0]));
    let left_alone = (rules.is_sqlite() && mixed)
        || (rules.engine == Engine::MariaDb && !windows.is_empty() && has_groups(input));
    if left_alone {
        return;
    }
    // The numbers that ROWNUM gives depend on which rows are left.
    let numbered = |i: &Item| {
        let mut found = false;
        i.expr
            .walk(&mut |e| found |= matches!(e, Expr::Call { name, .. } if name == "rownum"));
        found
    };
    if items.iter().any(numbered) {
        return;
    }
    // A window has to see all rows of a partition, or none.
    let split = |i: &usize| {
        let mut windows = items.iter().flat_map(|i| i.expr.windows());
        let column = items[*i].expr.as_column();
        windows.any(|w| match w {
            Expr::Window { partition, .. } => {
                column.is_none() || !partition.iter().any(|p| p.as_column() == column)
            }
            _ => false,
        })
    };
    if !allowed
        || used
            .iter()
            .any(|i| items[*i].expr.has_unknown() || split(i))
    {
        return;
    }
    let mut inner = predicate.clone();
    inner.replace_columns(&|c| {
        let at = names.iter().position(|n| *n == c.name)?;
        Some(items[at].expr.clone())
    });
    let turned = |i: &usize| matches!(&items[*i].expr, Expr::Call { name, .. } if name == UNPIVOT);
    if used.iter().any(turned) {
        return;
    }
    // With each level of nesting the condition can grow several times over.
    let mut size = 0;
    inner.walk(&mut |_| size += 1);
    if size > MAX_MERGED {
        return;
    }
    let source = input.source_mut();
    push_down(source, &inner, rules);
    let old = std::mem::replace(source, Op::Values { values: vec![] });
    *source = Op::Filter {
        input: Box::new(old),
        predicate: inner,
    };
}

fn has_window(query: &Op) -> bool {
    let mut found = false;
    query.walk(&mut |op| found |= op.exprs().iter().any(|e| !e.windows().is_empty()));
    found
}

fn has_groups(query: &Op) -> bool {
    let mut found = false;
    query.walk(&mut |op| found |= matches!(op, Op::Aggregate { .. }));
    found
}

/// The keyword DEFAULT in place of a value.
fn is_default(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::Identifier(i) => {
            i.quote_style.is_none() && i.value.eq_ignore_ascii_case("default")
        }
        _ => false,
    }
}

/// Name of the calls that stand for `MATCH (a) AGAINST ('x')`.
pub const MATCH: &str = "match_against";
pub const MATCH_BOOLEAN: &str = "match_against_boolean";

/// Stands for GROUPING SETS where the parser takes only functions.
pub const GROUPING_SETS: &str = "weir_grouping_sets";

/// Name of the calls that stand for the columns UNPIVOT makes.
const UNPIVOT: &str = "unpivot";

/// Name of the call for `!a` where NOT would mean something else.
pub const NEGATED: &str = "weir_negated";

/// Columns that nothing is known about, from `x.*` over a function.
const COLUMNS: &str = "*";

/// Units of time, which SQL Server and MySQL take as a bare word.
const WITH_UNIT: &[&str] = &[
    "dateadd",
    "datediff",
    "datediff_big",
    "datename",
    "datepart",
    "datetrunc",
    "date_bucket",
    "timestampadd",
    "timestampdiff",
];

/// Name of the call that stands for `(a, b)`.
pub const ROW: &str = "row";

/// Counts the tables called like a CTE in the query it belongs to.
fn uses_of(cte: &ast::Cte, query: &ast::Query) -> usize {
    let name = cte.alias.name.value.to_lowercase();
    let text = query.to_string().to_lowercase().replace('"', "");
    let mut before = "";
    let mut count = 0;
    let word = |c: char| !(c.is_alphanumeric() || c == '_' || c == '$');
    for w in text.split(word).filter(|w| !w.is_empty()) {
        // `from a, b` lists tables too, which overcounts nothing but aliases.
        count += usize::from(w == name && matches!(before, "from" | "join" | "lateral" | "only"));
        before = w;
    }
    count
}

fn is_desc(options: &ast::OrderByOptions) -> bool {
    matches!(options.sort, Some(ast::OrderBySort::Desc))
}

fn find_alias(name: &str, items: &[Item]) -> Option<Expr> {
    let name = name.to_lowercase();
    items
        .iter()
        .find(|i| i.name.as_deref() == Some(&name))
        .map(|i| i.expr.clone())
}

/// Name of a pattern operator of PostgreSQL, and whether it is negated.
fn regex_operator(op: &Bin) -> Option<(&'static str, bool)> {
    Some(match op {
        Bin::PGRegexMatch => ("~", false),
        Bin::PGRegexIMatch => ("~*", false),
        Bin::PGRegexNotMatch => ("~", true),
        Bin::PGRegexNotIMatch => ("~*", true),
        Bin::PGILikeMatch => ("ilike", false),
        Bin::PGNotILikeMatch => ("ilike", true),
        _ => return None,
    })
}

fn truth(expr: &Expr) -> Option<bool> {
    match expr {
        Expr::Literal {
            kind: LiteralKind::Boolean,
            value,
        } => Some(value.eq_ignore_ascii_case("true")),
        _ => None,
    }
}

fn not(arg: Expr) -> Expr {
    Expr::Not { arg: Box::new(arg) }
}

fn literal(value: &ast::Value) -> Expr {
    use ast::Value as V;
    let kind = match value {
        V::Number(..) => LiteralKind::Number,
        V::SingleQuotedString(_) | V::DoubleQuotedString(_) => LiteralKind::String,
        V::Null => LiteralKind::Null,
        V::Boolean(_) => LiteralKind::Boolean,
        V::NationalStringLiteral(_) => LiteralKind::WideString,
        V::Placeholder(name) => {
            return Expr::Param {
                name: name.clone(),
                class: None,
            };
        }
        _ => LiteralKind::Other,
    };
    Expr::Literal {
        kind,
        value: value.to_string(),
    }
}

fn binary(op: &Bin, left: Expr, right: Expr) -> Expr {
    let compare = |op| (op, Box::new(left.clone()), Box::new(right.clone()));
    let (op, left, right) = match op {
        // Appended in place: a chain of thousands arrives one operand at a time.
        Bin::And => {
            let mut args = match left {
                Expr::And { args } => args,
                other => vec![other],
            };
            match right {
                Expr::And { args: more } => args.extend(more),
                other => args.push(other),
            }
            return Expr::And { args };
        }
        Bin::Or => {
            let mut args = match left {
                Expr::Or { args } => args,
                other => vec![other],
            };
            match right {
                Expr::Or { args: more } => args.extend(more),
                other => args.push(other),
            }
            return Expr::Or { args };
        }
        Bin::Eq => compare(CompareOp::Eq),
        Bin::NotEq => compare(CompareOp::Ne),
        Bin::Lt => compare(CompareOp::Lt),
        Bin::LtEq => compare(CompareOp::Le),
        Bin::Gt => compare(CompareOp::Gt),
        Bin::GtEq => compare(CompareOp::Ge),
        Bin::Spaceship => compare(CompareOp::NullSafeEq),
        // `a IS 1` of SQLite, which also compares NULL.
        other if other.to_string() == "IS" => compare(CompareOp::NullSafeEq),
        other if other.to_string() == "IS NOT" => {
            let (op, left, right) = compare(CompareOp::NullSafeEq);
            return not(Expr::Compare { op, left, right });
        }
        other => {
            return Expr::Call {
                name: other.to_string(),
                args: vec![left, right],
            };
        }
    };
    Expr::Compare { op, left, right }
}
