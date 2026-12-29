//! The columns of a table that a query makes on PostgreSQL, from the tables that the
//! query reads. If the type of one is not clear, the table counts as unknown.

use super::blocks::type_tokens;
use super::{Item, Kind, Replay, text};
use crate::words::{Words, is};
use sqlparser::ast::{
    BinaryOperator, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, ObjectName, Query,
    SelectItem, SelectItemQualifiedWildcardKind, SetExpr, Statement, TableFactor, UnaryOperator,
    Value,
};
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, Tokenizer};
use std::collections::BTreeMap;

/// Names with their types. NULL and a text alone have none yet.
pub(super) type Columns = Vec<(String, Option<String>)>;

const UNCLEAR: &str = "?";

/// What FROM brings, by the name it goes by.
type Scope = Vec<(String, Columns)>;

struct Made<'a> {
    replay: &'a Replay,
    /// Queries of WITH.
    with: BTreeMap<String, Columns>,
}

impl Replay {
    /// The columns of a view, if they are clear.
    pub(super) fn view_columns(&self, sql: &str) -> Option<Columns> {
        let statements = Parser::parse_sql(self.rules.dialect, sql).ok()?;
        let Some(Statement::CreateView(view)) = statements.first() else {
            return None;
        };
        let mut made = Made {
            replay: self,
            with: BTreeMap::new(),
        };
        let mut columns = made.query(&view.query)?;
        for (column, name) in columns.iter_mut().zip(&view.columns) {
            column.0 = name.name.value.to_lowercase();
        }
        let clear = columns.iter().all(|(n, _)| n != UNCLEAR);
        clear.then_some(columns)
    }

    /// The columns of `CREATE TABLE ... AS`, as items.
    pub(super) fn made_by(&self, query: &Words) -> Option<Vec<Item>> {
        if !self.rules.is_postgres() {
            return None;
        }
        let mut words = query.clone();
        // `(a, b) AS SELECT ...`
        let names = words.group().map_or(vec![], |g| g.columns());
        while !words.left.is_empty() && !words.eat("AS") {
            words.left = &words.left[1..];
        }
        let ends = [&["WITH", "DATA"][..], &["WITH", "NO", "DATA"]];
        let end = ends.iter().find(|e| {
            let at = words.left.len().checked_sub(e.len());
            at.is_some_and(|at| words.left[at..].iter().zip(**e).all(|(t, w)| is(t, w)))
        });
        words.left = &words.left[..words.left.len() - end.map_or(0, |e| e.len())];
        let statements = Parser::parse_sql(self.rules.dialect, &words.text()).ok()?;
        let [Statement::Query(query)] = statements.as_slice() else {
            return None;
        };
        let mut made = Made {
            replay: self,
            with: BTreeMap::new(),
        };
        let mut columns = made.query(query)?;
        for (column, name) in columns.iter_mut().zip(names) {
            column.0 = name;
        }
        if columns.iter().any(|(n, _)| n == UNCLEAR) {
            return None;
        }
        columns
            .into_iter()
            .map(|(name, kind)| {
                // Without a type, it becomes a text.
                let kind = kind.unwrap_or("text".into());
                let mut tokens = Tokenizer::new(self.rules.dialect, &kind).tokenize().ok()?;
                tokens.retain(|t| !matches!(t, Token::Whitespace(_)));
                Some(Item {
                    kind: Kind::Column,
                    name,
                    text: tokens,
                    target: None,
                    implied: false,
                })
            })
            .collect()
    }
}

fn last(name: &ObjectName) -> Option<String> {
    let last = name.0.last()?.as_ident()?;
    Some(last.value.to_lowercase())
}

impl Made<'_> {
    fn query(&mut self, query: &Query) -> Option<Columns> {
        let outer = self.with.clone();
        for with in query.with.iter().flat_map(|w| &w.cte_tables) {
            let mut columns = self.query(&with.query)?;
            for (column, name) in columns.iter_mut().zip(&with.alias.columns) {
                column.0 = name.name.value.to_lowercase();
            }
            self.with
                .insert(with.alias.name.value.to_lowercase(), columns);
        }
        let columns = self.set(&query.body);
        self.with = outer;
        columns
    }

    fn set(&mut self, set: &SetExpr) -> Option<Columns> {
        match set {
            SetExpr::Query(query) => self.query(query),
            SetExpr::SetOperation { left, right, .. } => {
                let (left, right) = (self.set(left)?, self.set(right)?);
                let both = left.into_iter().zip(right);
                both.map(|((name, a), (_, b))| Some((name, common(vec![a, b])?)))
                    .collect()
            }
            SetExpr::Table(table) => {
                let name = [table.schema_name.clone(), table.table_name.clone()];
                let name = name.into_iter().flatten().map(|n| n.to_string());
                let name: Vec<String> = name.collect();
                self.columns_of(&name.join("."))
            }
            SetExpr::Select(select) => {
                let mut scope: Scope = vec![];
                // With USING, both sides have some columns once.
                let mut merged = false;
                for table in &select.from {
                    scope.push(self.table(&table.relation)?);
                    for join in &table.joins {
                        let on = join.to_string();
                        merged |= on.contains(" USING(") || on.contains("NATURAL ");
                        scope.push(self.table(&join.relation)?);
                    }
                }
                let mut columns = vec![];
                for item in &select.projection {
                    match item {
                        SelectItem::UnnamedExpr(e) => {
                            // Only the names of the first query of a UNION count.
                            let name = name_of(e).unwrap_or(UNCLEAR.into());
                            columns.push((name, self.kind(e, &scope)?));
                        }
                        SelectItem::ExprWithAlias { expr, alias } => {
                            let name = alias.value.to_lowercase();
                            columns.push((name, self.kind(expr, &scope)?));
                        }
                        _ if merged => return None,
                        SelectItem::Wildcard(_) => {
                            columns.extend(scope.iter().flat_map(|(_, c)| c.clone()));
                        }
                        SelectItem::QualifiedWildcard(
                            SelectItemQualifiedWildcardKind::ObjectName(name),
                            _,
                        ) => {
                            let name = last(name)?;
                            let own = scope.iter().find(|(n, _)| *n == name)?;
                            columns.extend(own.1.clone());
                        }
                        _ => return None,
                    }
                }
                Some(columns)
            }
            _ => None,
        }
    }

    fn table(&mut self, table: &TableFactor) -> Option<(String, Columns)> {
        match table {
            TableFactor::Table { name, alias, .. } => {
                let own = last(name)?;
                let columns = match self.with.get(&own) {
                    Some(columns) => columns.clone(),
                    None => self.known(name)?,
                };
                let alias = alias.as_ref().map(|a| a.name.value.to_lowercase());
                Some((alias.unwrap_or(own), columns))
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let mut columns = self.query(subquery)?;
                let alias = alias.as_ref();
                let names = alias.iter().flat_map(|a| &a.columns);
                for (column, name) in columns.iter_mut().zip(names) {
                    column.0 = name.name.value.to_lowercase();
                }
                let alias = alias.map(|a| a.name.value.to_lowercase());
                Some((alias.unwrap_or_default(), columns))
            }
            _ => None,
        }
    }

    /// The columns of a table or a view.
    fn known(&mut self, name: &ObjectName) -> Option<Columns> {
        self.columns_of(&name.to_string())
    }

    fn columns_of(&self, name: &str) -> Option<Columns> {
        let tokens = Tokenizer::new(self.replay.rules.dialect, name).tokenize();
        let key = self.replay.known(&mut Words {
            left: &tokens.ok()?,
        })?;
        if self.replay.unknown.contains_key(&key) {
            return None;
        }
        if let Some(table) = self.replay.tables.iter().find(|t| t.name == key) {
            let columns = table.items.iter().filter(|i| i.kind == Kind::Column);
            let columns = columns.map(|c| (c.name.clone(), Some(text(type_tokens(&c.text)))));
            return Some(columns.collect());
        }
        // A view keeps the columns that it had at first.
        self.replay.reads.get(&key)?.columns.clone()
    }

    /// Whether it is a type that stands for another.
    fn is_domain(&self, kind: &str) -> bool {
        let name = without_length(kind);
        let mut domains = self.replay.before.iter().filter(|b| {
            let mut words = b.sql.split_whitespace();
            words
                .nth(1)
                .is_some_and(|w| w.eq_ignore_ascii_case("DOMAIN"))
        });
        domains
            .any(|b| super::last_part(&b.name) == name.rsplit([' ', '.']).next().unwrap_or(&name))
    }

    /// The type of an expression. The inner one is missing for NULL.
    fn kind(&mut self, e: &Expr, scope: &Scope) -> Option<Option<String>> {
        let known = |kind: &str| Some(Some(kind.to_string()));
        let column = |columns: &Columns, name: &str| {
            let own = columns.iter().find(|(n, _)| n == name);
            own.map(|(_, kind)| kind.clone())
        };
        match e {
            Expr::Nested(e) => self.kind(e, scope),
            Expr::Identifier(name) => {
                let name = name.value.to_lowercase();
                scope.iter().find_map(|(_, c)| column(c, &name))
            }
            Expr::CompoundIdentifier(parts) => {
                let [.., table, name] = parts.as_slice() else {
                    return None;
                };
                let table = table.value.to_lowercase();
                let own = scope.iter().find(|(n, _)| *n == table)?;
                column(&own.1, &name.value.to_lowercase())
            }
            Expr::Cast { data_type, .. } => {
                let kind = data_type.to_string();
                let tokens = Tokenizer::new(self.replay.rules.dialect, &kind).tokenize();
                let mut tokens = tokens.ok()?;
                tokens.retain(|t| !matches!(t, Token::Whitespace(_)));
                Some(Some(text(&self.replay.plain_type("", tokens))))
            }
            Expr::Value(v) => match &v.value {
                Value::Null => Some(None),
                Value::Boolean(_) => known("boolean"),
                Value::Number(n, _) if n.parse::<i32>().is_ok() => known("integer"),
                Value::Number(n, _) if n.parse::<i64>().is_ok() => known("bigint"),
                Value::Number(..) => known("numeric"),
                Value::SingleQuotedString(_) => Some(None),
                _ => None,
            },
            Expr::BinaryOp { left, op, right } => match op {
                BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq
                | BinaryOperator::And
                | BinaryOperator::Or => known("boolean"),
                BinaryOperator::Plus
                | BinaryOperator::Minus
                | BinaryOperator::Multiply
                | BinaryOperator::Divide => {
                    let sides = (self.kind(left, scope)?, self.kind(right, scope)?);
                    // Of two whole numbers, the larger type counts.
                    let whole = ["smallint", "integer", "bigint"];
                    let at =
                        |k: &Option<String>| whole.iter().position(|w| Some(*w) == k.as_deref());
                    match (at(&sides.0), at(&sides.1)) {
                        (Some(a), Some(b)) => known(whole[a.max(b)]),
                        _ if sides.0 == sides.1
                            && sides.0.as_deref() == Some("double precision") =>
                        {
                            Some(sides.0)
                        }
                        _ => None,
                    }
                }
                _ => None,
            },
            Expr::UnaryOp { op, expr } => match op {
                UnaryOperator::Not => known("boolean"),
                UnaryOperator::Minus | UnaryOperator::Plus => self.kind(expr, scope),
                _ => None,
            },
            Expr::IsNull(_)
            | Expr::IsNotNull(_)
            | Expr::IsTrue(_)
            | Expr::IsNotTrue(_)
            | Expr::IsFalse(_)
            | Expr::IsNotFalse(_)
            | Expr::Exists { .. }
            | Expr::In { .. }
            | Expr::Between { .. }
            | Expr::Like { .. }
            | Expr::ILike { .. }
            | Expr::IsDistinctFrom(..)
            | Expr::IsNotDistinctFrom(..) => known("boolean"),
            Expr::Case {
                conditions,
                else_result,
                ..
            } => {
                // ELSE decides first.
                let results = conditions.iter().map(|c| &c.result);
                let all = else_result.as_deref().into_iter().chain(results);
                self.common(all, scope)
            }
            Expr::Subquery(query) => {
                // It can also read what is around it, which is not followed.
                let columns = self.query(query)?;
                columns.into_iter().next().map(|(_, kind)| kind)
            }
            Expr::Function(f) => {
                let FunctionArguments::List(list) = &f.args else {
                    return None;
                };
                let arguments: Vec<&Expr> = list
                    .args
                    .iter()
                    .filter_map(|a| match a {
                        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e),
                        _ => None,
                    })
                    .collect();
                match last(&f.name)?.as_str() {
                    "coalesce" | "greatest" | "least" => self.common(arguments, scope),
                    "nullif" => {
                        let kind = self.kind(arguments.into_iter().next()?, scope)??;
                        match without_length(&kind).as_str() {
                            "character varying" | "text" => known("text"),
                            "smallint" | "integer" | "bigint" | "boolean" | "date" | "uuid" => {
                                known(&kind)
                            }
                            _ => None,
                        }
                    }
                    "max" | "min" => {
                        let Some(kind) = self.common(arguments, scope)? else {
                            return known("text");
                        };
                        if self.is_domain(&kind) {
                            return None;
                        }
                        // There is one for `text` only.
                        match without_length(&kind).as_str() {
                            "character varying" => known("text"),
                            other => known(other),
                        }
                    }
                    "first_value" | "last_value" | "lag" | "lead" => {
                        let kind = self.kind(arguments.into_iter().next()?, scope)??;
                        known(&without_length(&kind))
                    }
                    "abs" => {
                        let kind = self.kind(arguments.into_iter().next()?, scope)??;
                        known(&without_length(&kind))
                    }
                    "count" | "row_number" | "rank" | "dense_rank" => known("bigint"),
                    "bool_or" | "bool_and" | "every" | "starts_with" => known("boolean"),
                    "now" => known("timestamp with time zone"),
                    "gen_random_uuid" => known("uuid"),
                    "lower" | "upper" | "concat" | "string_agg" | "md5" | "replace" => {
                        known("text")
                    }
                    "sum" => {
                        let kind = self.kind(arguments.into_iter().next()?, scope)??;
                        match without_length(&kind).as_str() {
                            "smallint" | "integer" => known("bigint"),
                            "bigint" | "numeric" => known("numeric"),
                            own @ ("real" | "double precision" | "interval") => known(own),
                            _ => None,
                        }
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The type that several values have together.
    fn common<'e>(
        &mut self,
        all: impl IntoIterator<Item = &'e Expr>,
        scope: &Scope,
    ) -> Option<Option<String>> {
        let kinds = all.into_iter().map(|e| self.kind(e, scope));
        common(kinds.collect::<Option<Vec<_>>>()?)
    }
}

/// The type that several values have together, as far as it is clear.
fn common(kinds: Vec<Option<String>>) -> Option<Option<String>> {
    // `public."state"` is the same as `state`.
    let plain = |k: String| k.replace('"', "").replace("public . ", "");
    let kinds: Vec<Option<String>> = kinds.into_iter().map(|k| k.map(plain)).collect();
    let known: Vec<&String> = kinds.iter().flatten().collect();
    let Some(first) = known.first() else {
        return Some(None);
    };
    if known.len() == kinds.len() && known.iter().all(|k| k == first) {
        return Some(Some(first.to_string()));
    }
    let plain: Vec<String> = known.iter().map(|k| without_length(k)).collect();
    if plain.iter().all(|k| *k == plain[0]) {
        return Some(Some(plain[0].clone()));
    }
    // The larger number counts, and of two texts the first one.
    let numbers = ["smallint", "integer", "bigint", "numeric"];
    let sizes = plain.iter().map(|k| numbers.iter().position(|n| n == k));
    if let Some(sizes) = sizes.collect::<Option<Vec<_>>>() {
        return Some(sizes.into_iter().max().map(|i| numbers[i].to_string()));
    }
    let texts = ["text", "character varying"];
    let all = plain.iter().all(|k| texts.contains(&k.as_str()));
    all.then(|| Some(plain[0].clone()))
}

/// Functions forget the length of what they are given.
fn without_length(kind: &str) -> String {
    if kind.starts_with("character (") || kind == "character" {
        return "bpchar".into();
    }
    match (kind.find('('), kind.find(')')) {
        (Some(open), Some(close)) => {
            let rest = [kind[..open].trim(), kind[close + 1..].trim()];
            rest.join(" ").trim().to_string()
        }
        _ => kind.to_string(),
    }
}

/// How PostgreSQL calls a column without an alias, if that is clear.
fn name_of(e: &Expr) -> Option<String> {
    let name = match e {
        Expr::Identifier(name) => name.value.to_lowercase(),
        Expr::CompoundIdentifier(parts) => parts.last()?.value.to_lowercase(),
        Expr::Function(f) => last(&f.name)?,
        Expr::Nested(expr) => name_of(expr)?,
        Expr::Cast {
            expr, data_type, ..
        } => {
            let own = name_of(expr)?;
            if own != "?column?" {
                return Some(own);
            }
            // The type then, by the name that it has inside.
            let kind = data_type.to_string().to_lowercase();
            let kind = kind.split('(').next().unwrap_or(&kind).trim().to_string();
            match kind.as_str() {
                "int" | "integer" | "int4" => "int4".into(),
                "bigint" | "int8" => "int8".into(),
                "smallint" | "int2" => "int2".into(),
                "boolean" | "bool" => "bool".into(),
                "character varying" | "varchar" => "varchar".into(),
                "timestamptz" | "timestamp with time zone" => "timestamptz".into(),
                "timestamp" | "timestamp without time zone" => "timestamp".into(),
                "text" | "date" | "uuid" | "json" | "jsonb" | "numeric" | "interval" | "bytea" => {
                    kind
                }
                _ => return None,
            }
        }
        Expr::Case { else_result, .. } => match else_result.as_deref() {
            Some(e @ (Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Function(_))) => {
                name_of(e)?
            }
            _ => "case".into(),
        },
        Expr::Exists { .. } => "exists".into(),
        Expr::Array(_) => "array".into(),
        Expr::Subquery(query) => {
            let SetExpr::Select(select) = query.body.as_ref() else {
                return None;
            };
            match select.projection.first()? {
                SelectItem::UnnamedExpr(e) => name_of(e)?,
                SelectItem::ExprWithAlias { alias, .. } => alias.value.to_lowercase(),
                _ => return None,
            }
        }
        _ => "?column?".into(),
    };
    Some(name)
}
