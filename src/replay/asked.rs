//! Answers what a script asks the system tables before it changes something, such as
//! `SELECT count(*) FROM information_schema.columns WHERE ...`. The answers come from the
//! schema so far. What only a server knows has no answer.

use sqlparser::ast::{
    BinaryOperator, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, GroupByExpr,
    InTarget, JoinConstraint, JoinOperator, ObjectName, OrderByKind, OrderBySort, Query, Select,
    SelectItem, SetExpr, Statement, TableFactor, UnaryOperator, Value as Literal,
};
use sqlparser::parser::Parser;
use std::cell::Cell;
use std::collections::BTreeMap;

use crate::rules::Rules;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Number(f64),
    Text(String),
    List(Vec<Value>),
    /// The schema or the database that is in use, whatever its name is.
    Here,
}

impl Value {
    pub fn text(text: &str) -> Value {
        Value::Text(text.to_string())
    }

    pub fn is_true(&self) -> bool {
        match self {
            Value::Bool(b) => *b,
            Value::Number(n) => *n != 0.0,
            Value::Text(t) => ["t", "true", "yes", "on", "1"].contains(&t.to_lowercase().as_str()),
            _ => false,
        }
    }

    /// As it is written into a text. NULL has no text.
    pub fn shown(&self) -> Option<String> {
        match self {
            Value::Bool(b) => Some(if *b { "t" } else { "f" }.into()),
            Value::Number(n) => Some(n.to_string()),
            Value::Text(t) => Some(t.clone()),
            Value::Null | Value::Here | Value::List(_) => None,
        }
    }
}

/// Values by the name of their column.
pub type Row = BTreeMap<String, Value>;
pub type Variables = BTreeMap<String, Option<Value>>;

pub struct Asked<'a> {
    pub rules: &'static Rules,
    /// A system table, or nothing if it is not known.
    pub rows: &'a dyn Fn(&str) -> Option<Vec<Row>>,
    pub variables: &'a Variables,
    /// The schema or the database that is in use, if a script named one.
    pub schema: Option<&'a str>,
    /// Whether an answer holds only if something is so that a server would know.
    pub assumed: &'a Cell<bool>,
}

/// A row of a result: names and values.
type Named = Vec<(String, Value)>;

/// More would only cost time.
const MOST: usize = 100_000;

impl Asked<'_> {
    /// The first value of a query.
    pub fn query(&self, sql: &str) -> Option<Value> {
        Some(self.first(sql)?.into_iter().next().unwrap_or(Value::Null))
    }

    /// The first row of a query, which is empty if there is none.
    pub fn first(&self, sql: &str) -> Option<Vec<Value>> {
        let first = self.table(sql)?.into_iter().next().unwrap_or_default();
        Some(first.into_iter().map(|(_, v)| v).collect())
    }

    /// All rows of a query.
    pub fn table(&self, sql: &str) -> Option<Vec<Named>> {
        let statements = Parser::parse_sql(self.rules.dialect, sql).ok()?;
        let [Statement::Query(query)] = statements.as_slice() else {
            return None;
        };
        self.select(query, &Row::new())
    }

    pub fn expression(&self, sql: &str) -> Option<Value> {
        self.query(&format!("SELECT {sql}"))
    }

    fn select(&self, query: &Query, outer: &Row) -> Option<Vec<Named>> {
        let SetExpr::Select(select) = query.body.as_ref() else {
            return None;
        };
        let grouped = match &select.group_by {
            GroupByExpr::Expressions(by, _) => !by.is_empty(),
            GroupByExpr::All(_) => true,
        };
        let limit = query.limit_clause.as_ref().map(|l| l.to_string());
        let skips = limit.is_some_and(|l| l.contains("OFFSET") || l.contains(','));
        if query.with.is_some() || select.having.is_some() || grouped || skips {
            return None;
        }
        let mut rows = self.from(select, outer)?;
        let mut items: Vec<(String, &Expr)> = vec![];
        for item in &select.projection {
            match item {
                SelectItem::UnnamedExpr(e) => items.push((name_of(e), e)),
                SelectItem::ExprWithAlias { expr, alias } => {
                    items.push((alias.value.to_lowercase(), expr));
                }
                // All columns, if there is nothing else.
                _ if select.projection.len() == 1 => {
                    let own = |r: Row| r.into_iter().filter(|(n, _)| !n.contains('.'));
                    return Some(rows.into_iter().map(|r| own(r).collect()).collect());
                }
                _ => return None,
            }
        }
        let counts = items
            .iter()
            .any(|(_, e)| e.to_string().to_lowercase().contains("count("));
        let value = |(name, e): &(String, &Expr), row: &Row, all: Option<&[Row]>| {
            Some((name.clone(), self.value(e, row, all)?))
        };
        if counts {
            let row = items.iter().map(|i| value(i, outer, Some(&rows)));
            return Some(vec![row.collect::<Option<_>>()?]);
        }
        if let Some(order) = query.order_by.as_ref().filter(|_| rows.len() > 1) {
            let OrderByKind::Expressions(order) = &order.kind else {
                return None;
            };
            // The last one first, since sorting keeps the order of equal rows.
            for by in order.iter().rev() {
                let keys = rows.iter().map(|r| self.value(&by.expr, r, None));
                let keys = keys.collect::<Option<Vec<_>>>()?;
                let mut both: Vec<(Value, Row)> = keys.into_iter().zip(rows).collect();
                let turn = matches!(by.options.sort, Some(OrderBySort::Desc));
                both.sort_by(|(a, _), (b, _)| {
                    let order = match (number(a), number(b)) {
                        (Some(a), Some(b)) => a.total_cmp(&b),
                        _ => a.shown().cmp(&b.shown()),
                    };
                    if turn { order.reverse() } else { order }
                });
                rows = both.into_iter().map(|(_, r)| r).collect();
            }
        }
        rows.iter()
            .map(|r| items.iter().map(|i| value(i, r, None)).collect())
            .collect()
    }

    /// The rows that the conditions leave.
    fn from(&self, select: &Select, outer: &Row) -> Option<Vec<Row>> {
        let mut found = vec![outer.clone()];
        let conditions = select.selection.as_ref().map_or(vec![], each);
        for table in &select.from {
            found = self.with(found, &table.relation, None, &conditions)?;
            for join in &table.joins {
                let on = match &join.join_operator {
                    JoinOperator::Join(on) | JoinOperator::Inner(on) => on,
                    _ => return None,
                };
                let mut both = vec![];
                let on = match on {
                    JoinConstraint::On(e) => Some(e),
                    JoinConstraint::None => None,
                    JoinConstraint::Using(columns) => {
                        both = columns.iter().filter_map(|c| names(c).pop()).collect();
                        None
                    }
                    _ => return None,
                };
                let before = found.clone();
                found = self.with(found, &join.relation, on, &conditions)?;
                if !both.is_empty() {
                    // Rows of the left side come in the same order.
                    let each = found.len().checked_div(before.len()).unwrap_or(0).max(1);
                    let rows = found.into_iter().enumerate();
                    let same = |(i, row): &(usize, Row)| {
                        let old = &before[i / each];
                        both.iter().all(|c| {
                            let left = old.get(c).cloned();
                            let same = self.compare(left, &BinaryOperator::Eq, row.get(c).cloned());
                            same.is_some_and(|v| v.is_true())
                        })
                    };
                    found = rows.filter(same).map(|(_, r)| r).collect();
                }
            }
        }
        match &select.selection {
            Some(condition) => self.filter(found, condition),
            None => Some(found),
        }
    }

    /// Joins a table. Its rows that cannot fulfill the `conditions` are left out before.
    fn with(
        &self,
        rows: Vec<Row>,
        table: &TableFactor,
        on: Option<&Expr>,
        conditions: &[&Expr],
    ) -> Option<Vec<Row>> {
        let TableFactor::Table { name, alias, .. } = table else {
            return None;
        };
        let parts = names(name);
        let whole = parts.join(".");
        let whole = whole.strip_prefix("pg_catalog.").unwrap_or(&whole);
        let new = (self.rows)(whole)?;
        let called = match alias {
            Some(alias) => alias.name.value.to_lowercase(),
            None => parts.last()?.clone(),
        };
        let new = new.into_iter().map(|row| {
            let named = row
                .iter()
                .map(|(c, v)| (format!("{called}.{c}"), v.clone()));
            let mut whole: Row = named.collect();
            whole.extend(row);
            whole
        });
        let can = |row: &Row| {
            let mut answers = conditions.iter().map(|c| self.value(c, row, None));
            answers.all(|a| a.is_none_or(|v| v.is_true()))
        };
        let new: Vec<Row> = new.filter(can).collect();
        if rows.len() * new.len() > MOST {
            return None;
        }
        let mut joined = vec![];
        for row in &rows {
            for other in &new {
                let mut row = row.clone();
                row.extend(other.iter().map(|(c, v)| (c.clone(), v.clone())));
                joined.push(row);
            }
        }
        match on {
            Some(on) => self.filter(joined, on),
            None => Some(joined),
        }
    }

    fn filter(&self, rows: Vec<Row>, condition: &Expr) -> Option<Vec<Row>> {
        let mut kept = vec![];
        for row in rows {
            if self.value(condition, &row, None)?.is_true() {
                kept.push(row);
            }
        }
        Some(kept)
    }

    /// `all` are the rows, if there is one value for all of them.
    fn value(&self, e: &Expr, row: &Row, all: Option<&[Row]>) -> Option<Value> {
        let of = |e: &Expr| self.value(e, row, all);
        let not = |v: Value, no: bool| match v {
            Value::Bool(b) => Value::Bool(b != no),
            other => other,
        };
        Some(match e {
            Expr::Nested(e) => of(e)?,
            Expr::Value(v) => match &v.value {
                Literal::Number(n, _) => Value::Number(n.parse().ok()?),
                Literal::Boolean(b) => Value::Bool(*b),
                Literal::Null => Value::Null,
                other => Value::Text(other.clone().into_string()?),
            },
            // A variable of a procedure hides a column of the same name.
            Expr::Identifier(name) => {
                let own = name.value.to_lowercase();
                match self.variables.get(&own) {
                    Some(value) => value.clone()?,
                    None => row.get(&own)?.clone(),
                }
            }
            Expr::CompoundIdentifier(parts) => {
                let last = &parts[parts.len().saturating_sub(2)..];
                let last: Vec<String> = last.iter().map(|p| p.value.to_lowercase()).collect();
                let own = last.join(".");
                match row.get(&own) {
                    Some(value) => value.clone(),
                    None => self.variables.get(&own)?.clone()?,
                }
            }
            Expr::Array(list) => Value::List(list.elem.iter().map(of).collect::<Option<Vec<_>>>()?),
            Expr::AnyOp {
                left,
                compare_op,
                right,
                ..
            } => {
                let (own, Value::List(list)) = (of(left)?, of(right)?) else {
                    return None;
                };
                let mut found = false;
                for other in list {
                    let same = self.compare(Some(own.clone()), compare_op, Some(other));
                    found |= same?.is_true();
                }
                Value::Bool(found)
            }
            Expr::UnaryOp {
                op: UnaryOperator::Minus,
                expr,
            } => Value::Number(-number(&of(expr)?)?),
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } => match of(expr)? {
                Value::Null => Value::Null,
                value => Value::Bool(!value.is_true()),
            },
            Expr::BinaryOp { left, op, right } => return self.compare(of(left), op, of(right)),
            Expr::IsNull(e) => Value::Bool(of(e)? == Value::Null),
            Expr::IsNotNull(e) => Value::Bool(of(e)? != Value::Null),
            Expr::IsTrue(e) | Expr::IsNotFalse(e) => Value::Bool(of(e)?.is_true()),
            Expr::IsFalse(e) | Expr::IsNotTrue(e) => Value::Bool(!of(e)?.is_true()),
            Expr::In {
                expr,
                target: InTarget::List(list),
                negated,
                ..
            } => {
                let own = of(expr)?;
                let mut found = false;
                for other in list {
                    let same = self.compare(Some(own.clone()), &BinaryOperator::Eq, of(other));
                    found |= same?.is_true();
                }
                Value::Bool(found != *negated)
            }
            Expr::Exists { subquery, negated } => {
                Value::Bool(self.select(subquery, row)?.is_empty() == *negated)
            }
            Expr::Subquery(query) => {
                let rows = self.select(query, row)?;
                let first = rows.into_iter().next();
                first
                    .and_then(|r| r.into_iter().next())
                    .map_or(Value::Null, |(_, v)| v)
            }
            Expr::Like {
                negated,
                expr,
                pattern,
                escape_char: None,
                ..
            }
            | Expr::ILike {
                negated,
                expr,
                pattern,
                escape_char: None,
                ..
            } => match (of(expr)?, of(pattern)?) {
                (Value::Text(text), Value::Text(pattern)) => {
                    let (text, pattern) = (text.to_lowercase(), pattern.to_lowercase());
                    not(Value::Bool(like(&text, &pattern)), *negated)
                }
                _ => return None,
            },
            Expr::Cast {
                expr, data_type, ..
            } => {
                let kind = data_type.to_string().to_lowercase();
                match (of(expr)?, kind.as_str()) {
                    // The number of a table is its name here.
                    (Value::Text(name), "regclass") => match self.relation(&name)? {
                        Value::Null => Value::Text(plain_name(&name)),
                        value => value,
                    },
                    (Value::Text(name), "regtype") => Value::Text(plain_name(&name)),
                    (value, _) => value,
                }
            }
            Expr::Case {
                operand: None,
                conditions,
                else_result,
                ..
            } => {
                for when in conditions {
                    if of(&when.condition)?.is_true() {
                        return of(&when.result);
                    }
                }
                match else_result {
                    Some(e) => of(e)?,
                    None => Value::Null,
                }
            }
            Expr::Function(f) => return self.call(f, row, all),
            _ => return None,
        })
    }

    fn compare(
        &self,
        left: Option<Value>,
        op: &BinaryOperator,
        right: Option<Value>,
    ) -> Option<Value> {
        // One side can be enough.
        let sure = |v: &Option<Value>, wanted: bool| {
            v.as_ref()
                .is_some_and(|v| *v != Value::Null && v.is_true() == wanted)
        };
        match op {
            BinaryOperator::And if sure(&left, false) || sure(&right, false) => {
                return Some(Value::Bool(false));
            }
            BinaryOperator::Or if sure(&left, true) || sure(&right, true) => {
                return Some(Value::Bool(true));
            }
            _ => {}
        }
        let (left, right) = (left?, right?);
        if left == Value::Null || right == Value::Null {
            return Some(Value::Null);
        }
        if *op == BinaryOperator::StringConcat && !self.rules.is_mysql() {
            return Some(Value::Text(left.shown()? + &right.shown()?));
        }
        let whole = |f: fn(f64, f64) -> f64| {
            let result = f(number(&left)?, number(&right)?);
            Some(Value::Number(result))
        };
        match op {
            BinaryOperator::Plus => return whole(|a, b| a + b),
            BinaryOperator::Minus => return whole(|a, b| a - b),
            BinaryOperator::Multiply => return whole(|a, b| a * b),
            _ => {}
        }
        let order = match (&left, &right) {
            (Value::Here, Value::Here) => std::cmp::Ordering::Equal,
            // `public` is the usual one of PostgreSQL. MySQL has no usual name.
            (Value::Here, Value::Text(t)) | (Value::Text(t), Value::Here) => {
                match self.schema.or(self.rules.is_postgres().then_some("public")) {
                    Some(own) => own.cmp(t.as_str()),
                    None => {
                        self.assumed.set(true);
                        std::cmp::Ordering::Equal
                    }
                }
            }
            (Value::Here, _) | (_, Value::Here) => return None,
            (Value::Text(a), Value::Text(b)) => a.to_lowercase().cmp(&b.to_lowercase()),
            (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
            (a, b) => number(a)?.partial_cmp(&number(b)?)?,
        };
        Some(Value::Bool(match op {
            BinaryOperator::And => left.is_true() && right.is_true(),
            BinaryOperator::Or => left.is_true() || right.is_true(),
            BinaryOperator::Eq => order.is_eq(),
            BinaryOperator::NotEq => order.is_ne(),
            BinaryOperator::Lt => order.is_lt(),
            BinaryOperator::LtEq => order.is_le(),
            BinaryOperator::Gt => order.is_gt(),
            BinaryOperator::GtEq => order.is_ge(),
            _ => return None,
        }))
    }

    /// What stands for a table, a view or an index, or NULL if it is not there.
    fn relation(&self, name: &str) -> Option<Value> {
        let name = name.replace('"', "").to_lowercase();
        let (schema, last) = match name.split_once('.') {
            Some((schema, last)) => (Value::text(schema), last),
            None => (Value::Here, name.as_str()),
        };
        for row in (self.rows)("pg_class")? {
            let place = row.get("relnamespace").cloned();
            let near = self.compare(place.clone(), &BinaryOperator::Eq, Some(schema.clone()));
            // Without a schema, `public` is looked at as well.
            let public = schema == Value::Here && place == Some(Value::text("public"));
            if row.get("relname") == Some(&Value::text(last)) && (near?.is_true() || public) {
                return row.get("oid").cloned();
            }
        }
        Some(Value::Null)
    }

    fn call(&self, f: &Function, row: &Row, all: Option<&[Row]>) -> Option<Value> {
        let name = names(&f.name).pop()?;
        let arguments: Vec<&FunctionArg> = match &f.args {
            FunctionArguments::None => vec![],
            FunctionArguments::List(list) => {
                let distinct = list.duplicate_treatment.is_some();
                if name == "count" {
                    let rows = all?;
                    let mut count = rows.len();
                    if let [FunctionArg::Unnamed(FunctionArgExpr::Expr(e))] = &list.args[..] {
                        // `count(column)` leaves out NULL.
                        let values = rows.iter().map(|r| self.value(e, r, None));
                        let mut values: Vec<Value> = values.collect::<Option<_>>()?;
                        values.retain(|v| *v != Value::Null);
                        if distinct {
                            let mut shown: Vec<_> = values.iter().map(Value::shown).collect();
                            shown.sort();
                            shown.dedup();
                            values.truncate(shown.len());
                        }
                        count = values.len();
                    }
                    return Some(Value::Number(count as f64));
                }
                list.args.iter().collect()
            }
            FunctionArguments::Subquery(_) => return None,
        };
        let argument = |i: usize| match arguments.get(i)? {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => self.value(e, row, all),
            _ => None,
        };
        let values = || {
            (0..arguments.len())
                .map(argument)
                .collect::<Option<Vec<_>>>()
        };
        Some(match name.as_str() {
            "current_schema" | "database" | "schema" | "current_database" => Value::Here,
            "trim" | "quote_ident" => argument(0)?,
            "lower" => Value::Text(argument(0)?.shown()?.to_lowercase()),
            "upper" => Value::Text(argument(0)?.shown()?.to_uppercase()),
            "quote_literal" => {
                let text = argument(0)?.shown()?;
                Value::Text(format!("'{}'", text.replace('\'', "''")))
            }
            "replace" => {
                let of = |i: usize| argument(i)?.shown();
                Value::Text(of(0)?.replace(&of(1)?, &of(2)?))
            }
            "concat_ws" => {
                let values = values()?;
                let shown: Vec<String> = values[1..].iter().filter_map(Value::shown).collect();
                Value::Text(shown.join(&values.first()?.shown()?))
            }
            "if" => match argument(0)?.is_true() {
                true => argument(1)?,
                false => argument(2)?,
            },
            "coalesce" | "ifnull" => {
                let mut values = values()?.into_iter();
                values.find(|v| *v != Value::Null).unwrap_or(Value::Null)
            }
            "concat" => {
                let values = values()?;
                if self.rules.is_mysql() && values.contains(&Value::Null) {
                    return Some(Value::Null);
                }
                let shown = values.iter().map(|v| match v {
                    Value::Null => Some(String::new()),
                    other => other.shown(),
                });
                Value::Text(shown.collect::<Option<String>>()?)
            }
            // The time has no value here, so its pattern stands for it.
            "to_char" => match arguments[..] {
                [time, _] if is_now(&time.to_string()) => argument(1)?,
                _ => return None,
            },
            "format" if self.rules.is_postgres() => Value::Text(format(&values()?)?),
            "to_regclass" => self.relation(&argument(0)?.shown()?)?,
            _ => return None,
        })
    }
}

fn is_now(sql: &str) -> bool {
    let names = [
        "now()",
        "current_timestamp",
        "current_date",
        "clock_timestamp()",
    ];
    let sql = sql.to_lowercase();
    names.iter().any(|n| sql.starts_with(n))
}

/// The parts of a condition that all have to be true.
fn each(condition: &Expr) -> Vec<&Expr> {
    match condition {
        Expr::Nested(e) => each(e),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => [each(left), each(right)].concat(),
        other => vec![other],
    }
}

/// The name of a column in a result.
fn name_of(e: &Expr) -> String {
    match e {
        Expr::Identifier(name) => name.value.to_lowercase(),
        Expr::CompoundIdentifier(parts) => parts
            .last()
            .map_or(String::new(), |p| p.value.to_lowercase()),
        Expr::Cast { expr, .. } | Expr::Nested(expr) => name_of(expr),
        Expr::Function(f) => names(&f.name).pop().unwrap_or_default(),
        _ => String::new(),
    }
}

fn names(name: &ObjectName) -> Vec<String> {
    let parts = name.0.iter().filter_map(|p| p.as_ident());
    parts.map(|i| i.value.to_lowercase()).collect()
}

/// `public."Orders"` as `orders`, which is how tables are called here.
fn plain_name(name: &str) -> String {
    let name = name.replace('"', "").to_lowercase();
    name.strip_prefix("public.").unwrap_or(&name).to_string()
}

fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => Some(*n),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Text(t) => t.trim().parse().ok(),
        _ => None,
    }
}

fn like(text: &str, pattern: &str) -> bool {
    let mut letters = pattern.chars();
    match letters.next() {
        None => text.is_empty(),
        Some('%') => {
            let rest = letters.as_str();
            let mut ends = text.char_indices().map(|(i, _)| i).chain([text.len()]);
            ends.any(|i| like(&text[i..], rest))
        }
        Some(c) => {
            let c = match c {
                '\\' => letters.next(),
                other => Some(other),
            };
            let mut own = text.chars();
            let first = own.next();
            let any = pattern.starts_with('_');
            first.is_some() && (any || first == c) && like(own.as_str(), letters.as_str())
        }
    }
}

/// The function of PostgreSQL, with `%s`, `%I` and `%L`, and `%1$s` for the first value.
fn format(values: &[Value]) -> Option<String> {
    let pattern = values.first()?.shown()?;
    let mut next = 1;
    let mut out = String::new();
    let mut rest = pattern.as_str();
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits > 0 && rest[digits..].starts_with('$') {
            next = rest[..digits].parse().ok()?;
            rest = &rest[digits + 1..];
        }
        let kind = rest.chars().next()?;
        rest = &rest[kind.len_utf8()..];
        if kind == '%' {
            out.push('%');
            continue;
        }
        let value = values.get(next)?;
        next += 1;
        match (kind, value.shown()) {
            ('s', Some(text)) => out.push_str(&text),
            ('s', None) if *value == Value::Null => {}
            ('I', Some(text)) => out.push_str(&format!("\"{}\"", text.replace('"', "\"\""))),
            ('L', Some(text)) => out.push_str(&format!("'{}'", text.replace('\'', "''"))),
            ('L', None) if *value == Value::Null => out.push_str("NULL"),
            _ => return None,
        }
    }
    Some(out + rest)
}
