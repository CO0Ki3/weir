//! Text form of the plan.

use crate::plan::*;
use std::fmt::Write;

pub fn statement(statement: &Statement) -> String {
    let mut printer = Printer {
        relations: &statement.relations,
        out: String::new(),
        depth: 1,
        values: 0,
        queries: 0,
    };
    let loc = &statement.loc;
    printer.op(&statement.root);
    let kind = statement.write.as_ref().map_or("query", |w| w.kind.name());
    let kind = kind.to_lowercase();
    format!(
        "{kind} loc(\"{}:{}\") {{\n{}}}\n",
        loc.file, loc.line, printer.out
    )
}

/// One-line form of an expression, for use in messages.
pub fn expr(expr: &Expr, relations: &[Relation]) -> String {
    format_expr(expr, relations, &mut |_| "(subquery)".to_string())
}

pub fn column(column: &ColumnRef, relations: &[Relation]) -> String {
    match relations[column.rel.0].name.as_str() {
        "" => column.name.clone(),
        name => format!("{name}.{}", column.name),
    }
}

/// Text of an expression without table names, to match it with an index on
/// the same expression.
pub fn key(expr: &Expr) -> String {
    let last = expr.columns().iter().map(|c| c.rel.0).max().unwrap_or(0);
    let blank = Relation {
        name: String::new(),
        table: None,
        columns: None,
        origins: vec![],
        shared: false,
        index_hints: vec![],
        schema: None,
    };
    self::expr(expr, &vec![blank; last + 1])
}

struct Printer<'a> {
    relations: &'a [Relation],
    out: String,
    depth: usize,
    values: usize,
    queries: usize,
}

impl Printer<'_> {
    fn line(&mut self, text: &str) {
        let _ = writeln!(self.out, "{}{text}", "  ".repeat(self.depth));
    }

    fn value(&mut self, text: &str) -> String {
        let name = format!("%{}", self.values);
        self.values += 1;
        self.line(&format!("{name} = {text}"));
        name
    }

    /// Subqueries are printed as named regions ahead of the line that uses them.
    fn expr(&mut self, expr: &Expr) -> String {
        let relations = self.relations;
        format_expr(expr, relations, &mut |query| {
            let name = format!("$q{}", self.queries);
            self.queries += 1;
            let outer: Vec<String> = query
                .outer_columns()
                .iter()
                .map(|c| column(c, relations))
                .collect();
            self.line(&format!("{name} = subquery({}) {{", outer.join(", ")));
            self.depth += 1;
            self.op(query);
            self.depth -= 1;
            self.line("}");
            name
        })
    }

    fn list<'b>(&mut self, exprs: impl IntoIterator<Item = &'b Expr>) -> String {
        exprs
            .into_iter()
            .map(|e| self.expr(e))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn op(&mut self, op: &Op) -> String {
        let text = match op {
            Op::Scan { rel } => {
                let relation = &self.relations[rel.0];
                let table = relation.table.as_deref().unwrap_or("?");
                format!("scan @{table} as {}", relation.name)
            }
            Op::Filter { input, predicate } => {
                let input = self.op(input);
                format!("filter {input}, {}", self.expr(predicate))
            }
            Op::Join {
                kind,
                left,
                right,
                on,
            } => {
                let (left, right) = (self.op(left), self.op(right));
                let kind = match kind {
                    JoinKind::Inner => "inner",
                    JoinKind::Left => "left",
                    JoinKind::Full => "full",
                };
                let on = on
                    .as_ref()
                    .map(|e| format!(" on {}", self.expr(e)))
                    .unwrap_or_default();
                format!("join {kind} {left}, {right}{on}")
            }
            Op::Aggregate {
                input,
                keys,
                aggregates,
                distinct,
                grouping,
                ..
            } => {
                let input = self.op(input);
                let keys = self.list(keys);
                if *distinct {
                    format!("distinct {input}, [{keys}]")
                } else {
                    let how = match grouping {
                        Grouping::Plain => "keys",
                        Grouping::Rollup => "rollup",
                        Grouping::Sets => "sets of",
                        Grouping::Pivot => "pivot",
                    };
                    format!(
                        "aggregate {input}, {how} [{keys}], [{}]",
                        self.list(aggregates)
                    )
                }
            }
            Op::Sort { input, keys } => {
                let input = self.op(input);
                let keys: Vec<String> = keys
                    .iter()
                    .map(|k| {
                        format!(
                            "{}{}",
                            self.expr(&k.expr),
                            if k.desc { " desc" } else { "" }
                        )
                    })
                    .collect();
                format!("sort {input}, [{}]", keys.join(", "))
            }
            Op::Limit {
                input,
                count,
                offset,
            } => {
                let input = self.op(input);
                let count = self.expr(count);
                let offset = offset
                    .as_ref()
                    .map(|o| format!(" offset {}", self.expr(o)))
                    .unwrap_or_default();
                format!("limit {input}, {count}{offset}")
            }
            Op::Project { input, items } => {
                let input = self.op(input);
                let items: Vec<String> = items
                    .iter()
                    .map(|i| {
                        let own = i.expr.as_column().map(|c| &c.name);
                        let alias = i.name.as_ref().filter(|n| Some(*n) != own);
                        let alias = alias.map(|n| format!(" as {n}"));
                        format!("{}{}", self.expr(&i.expr), alias.unwrap_or_default())
                    })
                    .collect();
                format!("project {input}, [{}]", items.join(", "))
            }
            Op::Derived {
                rel,
                queries,
                distinct,
                materialized,
                recursive,
                ..
            } => {
                let mut names = vec![];
                for query in queries {
                    let name = format!("$q{}", self.queries);
                    self.queries += 1;
                    self.line(&format!("{name} = query {{"));
                    self.depth += 1;
                    self.op(query);
                    self.depth -= 1;
                    self.line("}");
                    names.push(name);
                }
                let mut kind = String::from(match queries.len() {
                    0 => "previous round",
                    1 => "derived",
                    _ if *recursive => "recursive union",
                    _ => "union",
                });
                if *distinct {
                    kind.push_str(" distinct");
                }
                if *materialized {
                    kind.push_str(" materialized");
                }
                let name = &self.relations[rel.0].name;
                let names: String = names.iter().map(|n| format!(" {n},")).collect();
                format!("{kind}{} as {name}", names.trim_end_matches(','))
            }
            Op::Values { values } => format!("values [{}]", self.list(values)),
            Op::Unknown { reason, rel, .. } => {
                let name = rel.map(|r| format!(" as {}", self.relations[r.0].name));
                format!("unknown \"{reason}\"{}", name.unwrap_or_default())
            }
        };
        self.value(&text)
    }
}

fn format_expr(
    expr: &Expr,
    relations: &[Relation],
    subquery: &mut dyn FnMut(&Op) -> String,
) -> String {
    let mut go = |e: &Expr| {
        let text = format_expr(e, relations, subquery);
        match e {
            Expr::And { .. } | Expr::Or { .. } => format!("({text})"),
            _ => text,
        }
    };
    let mut join =
        |args: &[Expr], sep: &str| args.iter().map(&mut go).collect::<Vec<_>>().join(sep);
    match expr {
        Expr::Column(c) => column(c, relations),
        Expr::Literal { value, .. } => value.clone(),
        Expr::Param { name, .. } => name.clone(),
        Expr::Compare { op, left, right } => {
            let op = match op {
                CompareOp::Eq => "=",
                CompareOp::Ne => "<>",
                CompareOp::Lt => "<",
                CompareOp::Le => "<=",
                CompareOp::Gt => ">",
                CompareOp::Ge => ">=",
                CompareOp::NullSafeEq => "<=>",
            };
            format!("{} {op} {}", go(left), go(right))
        }
        Expr::And { args } => join(args, " and "),
        Expr::Or { args } => join(args, " or "),
        Expr::Not { arg } => match &**arg {
            Expr::IsNull { arg } => format!("{} is not null", go(arg)),
            _ => format!("not ({})", go(arg)),
        },
        Expr::IsNull { arg } => format!("{} is null", go(arg)),
        Expr::InList { arg, list } => {
            let arg = go(arg);
            format!(
                "{arg} in ({})",
                list.iter().map(go).collect::<Vec<_>>().join(", ")
            )
        }
        Expr::Between { arg, low, high } => {
            format!("{} between {} and {}", go(arg), go(low), go(high))
        }
        Expr::Like { arg, pattern } => format!("{} like {}", go(arg), go(pattern)),
        Expr::Regexp { op, arg, pattern } => format!("{} {op} {}", go(arg), go(pattern)),
        Expr::Call { name, args } => format!("{name}({})", join(args, ", ")),
        Expr::Aggregate { func, args, .. } if args.is_empty() => format!("{func}(*)"),
        Expr::Aggregate {
            func,
            args,
            distinct,
        } => {
            format!(
                "{func}({}{})",
                if *distinct { "distinct " } else { "" },
                join(args, ", ")
            )
        }
        Expr::Window {
            func,
            args,
            partition,
            order,
            ..
        } => {
            let counts = args.is_empty() && func == "count";
            let args = if counts { "*".into() } else { join(args, ", ") };
            let mut over = vec![];
            if !partition.is_empty() {
                over.push(format!("partition by {}", join(partition, ", ")));
            }
            if !order.is_empty() {
                let keys = order.iter().map(|k| {
                    let desc = if k.desc { " desc" } else { "" };
                    format!("{}{desc}", join(std::slice::from_ref(&k.expr), ""))
                });
                over.push(format!("order by {}", keys.collect::<Vec<_>>().join(", ")));
            }
            format!("{func}({args}) over ({})", over.join(" "))
        }
        Expr::Scalar { query } => subquery(query),
        Expr::Exists { query } => format!("exists {}", subquery(query)),
        Expr::InQuery { arg, query } => {
            let arg = go(arg);
            format!("{arg} in {}", subquery(query))
        }
        Expr::Unknown { sql, .. } => format!("unknown<{sql}>"),
    }
}
