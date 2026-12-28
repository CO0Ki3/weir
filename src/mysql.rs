//! MySQL frontend: lowers parsed statements into the logical plan.

use crate::catalog::Catalog;
use crate::plan::*;
use sqlparser::ast::{self, BinaryOperator as Bin, SetExpr, TableFactor, UnaryOperator};
use sqlparser::dialect::MySqlDialect;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer, Whitespace};

const DIALECT: MySqlDialect = MySqlDialect {};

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
];

/// One statement of a script, not yet parsed, so that a statement the parser
/// rejects does not take the rest of the file down with it.
pub struct Chunk {
    pub line: u64,
    tokens: Vec<TokenWithSpan>,
}

impl Chunk {
    pub fn parse(self) -> Result<ast::Statement, String> {
        let mut parser = Parser::new(&DIALECT).with_tokens_with_locations(self.tokens);
        let statement = parser.parse_statement().map_err(|e| e.to_string())?;
        match parser.peek_token().token {
            Token::EOF => Ok(statement),
            extra => Err(format!("unexpected `{extra}` after the statement")),
        }
    }

    /// Unquoted words of the statement with their positions, in upper case.
    fn words(&self) -> impl Iterator<Item = (usize, String)> + '_ {
        self.tokens
            .iter()
            .enumerate()
            .filter_map(|(i, t)| match &t.token {
                Token::Word(w) if w.quote_style.is_none() => Some((i, w.value.to_uppercase())),
                _ => None,
            })
    }

    pub fn starts_with(&self, words: &[&str]) -> bool {
        let mut found = self.words().map(|(_, w)| w);
        words.iter().all(|w| found.next().as_deref() == Some(w))
    }

    pub fn is_create_view(&self) -> bool {
        let head = self.words().map(|(_, w)| w).take_while(|w| w != "AS");
        self.starts_with(&["CREATE"]) && head.into_iter().any(|w| w == "VIEW")
    }

    /// Nesting depth in front of every token.
    fn depths(&self) -> Vec<i32> {
        let mut depth = 0;
        let step = |t: &TokenWithSpan| {
            let now = depth;
            match t.token {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                _ => {}
            }
            now
        };
        self.tokens.iter().map(step).collect()
    }

    /// Removes a trailing `PARTITION BY`, which the parser does not know.
    pub fn cut_partitions(&mut self) -> bool {
        let depths = self.depths();
        let start = self
            .words()
            .find(|(i, w)| w == "PARTITION" && depths[*i] == 0)
            .map(|(i, _)| i);
        if let Some(start) = start {
            self.tokens.truncate(start);
        }
        start.is_some()
    }

    /// Removes `INVISIBLE` and `VISIBLE` from index definitions and returns
    /// the names of the invisible ones, in lower case.
    pub fn cut_invisible(&mut self) -> Vec<String> {
        let depths = self.depths();
        let mut names = vec![];
        let mut cut = vec![];
        for (i, word) in self.words() {
            if depths[i] != 1 || !matches!(word.as_str(), "INVISIBLE" | "VISIBLE") {
                continue;
            }
            // The definition starts after the previous comma of the table body.
            let start = (0..i)
                .rev()
                .find(|j| {
                    let token = &self.tokens[*j].token;
                    (*token == Token::Comma && depths[*j] == 1)
                        || (*token == Token::LParen && depths[*j] == 0)
                })
                .map_or(0, |j| j + 1);
            let mut after_key = self.tokens[start..i]
                .iter()
                .filter_map(|t| match &t.token {
                    Token::Word(w) => Some(w),
                    _ => None,
                })
                .skip_while(|w| {
                    w.quote_style.is_some()
                        || !matches!(w.value.to_uppercase().as_str(), "KEY" | "INDEX")
                });
            // An invisible column has no KEY in front. Leave it to the parser.
            if after_key.next().is_none() {
                continue;
            }
            cut.push(i);
            if word == "INVISIBLE" {
                names.extend(after_key.next().map(|w| w.value.to_lowercase()));
            }
        }
        for i in cut.into_iter().rev() {
            self.tokens.remove(i);
        }
        names
    }

    pub fn has_word(&self, word: &str) -> bool {
        self.words().any(|(_, w)| w == word)
    }

    /// Every word of the statement, quoted or not, in lower case.
    pub fn names(&self) -> Vec<String> {
        let words = self.tokens.iter().filter_map(|t| match &t.token {
            Token::Word(w) => Some(w.value.to_lowercase()),
            _ => None,
        });
        words.collect()
    }

    /// The name from a `-- name: recent_orders` or `/* name: ... */` comment.
    fn name(&self) -> Option<String> {
        self.tokens.iter().find_map(|t| {
            let comment = match &t.token {
                Token::Whitespace(Whitespace::SingleLineComment { comment, .. }) => comment,
                Token::Whitespace(Whitespace::MultiLineComment(comment)) => comment,
                _ => return None,
            };
            Some(comment.trim().strip_prefix("name:")?.trim().to_string())
        })
    }

    /// The statement without the parts that do not matter to a plan: values,
    /// letter case, spacing, comments, and the length of value lists.
    pub fn fingerprint(&self) -> String {
        let mut out: Vec<String> = vec![];
        // `ORDER BY 1` is a column position, not a value.
        let mut positions = false;
        for t in &self.tokens {
            let word = match &t.token {
                Token::Whitespace(Whitespace::MultiLineComment(c)) if c.starts_with('+') => {
                    format!("/*{c}*/")
                }
                Token::Whitespace(_) | Token::EOF => continue,
                Token::Word(w) if w.quote_style.is_none() || w.quote_style == Some('`') => {
                    let word = w.value.to_lowercase();
                    match word.as_str() {
                        "by" => positions = true,
                        "limit" | "having" | "order" | "union" => positions = false,
                        _ => {}
                    }
                    word
                }
                Token::Number(..) if !positions => "?".into(),
                Token::Placeholder(_) => "?".into(),
                Token::SingleQuotedString(s) | Token::DoubleQuotedString(s) => {
                    // Whether a pattern starts with a wildcard decides if an index helps.
                    let pattern = out.last().is_some_and(|w| w == "like");
                    if pattern && s.starts_with(['%', '_']) {
                        "?%"
                    } else {
                        "?"
                    }
                    .into()
                }
                Token::RParen => {
                    positions = false;
                    out.push(")".into());
                    drop_repeated_row(&mut out);
                    continue;
                }
                other => other.to_string(),
            };
            let repeats = word == "?" && out.ends_with(&["?".into(), ",".into()]) && in_list(&out);
            if repeats {
                out.pop();
            } else {
                out.push(word);
            }
        }
        out.join(" ")
    }

    pub fn text(&self) -> String {
        self.tokens
            .iter()
            .map(|t| t.token.to_string())
            .collect::<String>()
            .trim()
            .to_string()
    }
}

pub fn split_statements(sql: &str) -> Result<Vec<Chunk>, String> {
    let tokens = Tokenizer::new(&DIALECT, sql)
        .tokenize_with_location()
        .map_err(|e| e.to_string())?;
    Ok(tokens
        .split(|t| t.token == Token::SemiColon)
        .filter_map(|tokens| {
            let first = tokens
                .iter()
                .find(|t| !matches!(t.token, Token::Whitespace(_) | Token::EOF))?;
            Some(Chunk {
                line: first.span.start.line,
                tokens: tokens.to_vec(),
            })
        })
        .collect())
}

pub fn last_name(name: &ast::ObjectName) -> String {
    name.0
        .last()
        .and_then(|p| p.as_ident())
        .map(|i| i.value.to_lowercase())
        .unwrap_or_else(|| name.to_string().to_lowercase())
}

/// Lowers every statement in `sql`. Statements that cannot be represented
/// become `Op::Unknown`; only text that cannot be tokenized is an error.
pub fn lower_script(sql: &str, file: &str, catalog: &Catalog) -> Result<Vec<Statement>, String> {
    Ok(split_statements(sql)?
        .into_iter()
        .map(|chunk| {
            let loc = Loc {
                file: file.to_string(),
                line: chunk.line,
            };
            let text = chunk.text();
            let (name, fingerprint) = (chunk.name(), chunk.fingerprint());
            let sql = text.clone();
            let mut lower = Lower {
                catalog,
                relations: vec![],
                scopes: vec![],
                ignored: vec![],
            };
            let mut write = None;
            let root = match chunk.parse() {
                Ok(ast::Statement::Query(query)) => lower.query(&query),
                Ok(ast::Statement::Update(update)) => lower.update(&update, &mut write),
                Ok(ast::Statement::Delete(delete)) => lower.delete(&delete, &mut write),
                Ok(ast::Statement::Insert(insert)) => lower.insert(&insert, &mut write),
                Ok(_) => unknown_op("this kind of statement is not supported", text),
                Err(e) => unknown_op(&format!("parse error: {e}"), text),
            };
            Statement {
                loc,
                name,
                fingerprint,
                sql,
                relations: lower.relations,
                root,
                write,
                ignored: lower.ignored,
            }
        })
        .collect())
}

/// Lowers an expression over a single table, such as an index part.
pub fn lower_expression(expr: &ast::Expr, table: &str, catalog: &Catalog) -> Expr {
    let mut lower = Lower {
        catalog,
        relations: vec![],
        scopes: vec![vec![]],
        ignored: vec![],
    };
    lower.relation(table.to_string(), Some(table.to_string()));
    lower.expr(expr)
}

/// `VALUES (?, ?), (?, ?)` is the same statement as `VALUES (?, ?)`.
fn drop_repeated_row(words: &mut Vec<String>) {
    let Some(start) = words.iter().rposition(|w| w == "(") else {
        return;
    };
    let row = &words[start..];
    let plain = row[1..row.len() - 1].iter().all(|w| w == "?" || w == ",");
    if plain && start > row.len() && words[start - 1] == "," && words[..start - 1].ends_with(row) {
        words.truncate(start - 1);
    }
}

/// True if the last open parenthesis belongs to `IN (...)`.
fn in_list(words: &[String]) -> bool {
    let open = words.iter().rposition(|w| w == "(");
    open.is_some_and(|i| i > 0 && words[i - 1] == "in")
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

struct Lower<'a> {
    catalog: &'a Catalog,
    relations: Vec<Relation>,
    /// Innermost query last.
    scopes: Vec<Scope>,
    ignored: Vec<String>,
}

impl Lower<'_> {
    fn update(&mut self, update: &ast::Update, write: &mut Option<Write>) -> Op {
        self.scopes.push(vec![]);
        let from = std::slice::from_ref(&update.table);
        let source = self.read(from, &update.selection, &update.order_by, &update.limit);
        let (columns, items) = self.assignments(&update.assignments);
        self.scopes.pop();
        let changed = columns.iter().filter_map(|c| c.as_column()).map(|c| c.rel);
        *write = Some(Write {
            kind: WriteKind::Update,
            tables: self.tables(changed),
            columns,
            width: None,
        });
        Op::Project {
            input: Box::new(source),
            items,
        }
    }

    fn delete(&mut self, delete: &ast::Delete, write: &mut Option<Write>) -> Op {
        let (ast::FromTable::WithFromKeyword(from) | ast::FromTable::WithoutKeyword(from)) =
            &delete.from;
        let source = delete.using.as_ref().unwrap_or(from);
        self.scopes.push(vec![]);
        let op = self.read(source, &delete.selection, &delete.order_by, &delete.limit);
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
            tables: self.tables(changed),
            columns: vec![],
            width: None,
        });
        op
    }

    fn insert(&mut self, insert: &ast::Insert, write: &mut Option<Write>) -> Op {
        let ast::TableObject::TableName(name) = &insert.table else {
            return unknown_op("INSERT target is not supported", insert);
        };
        let table = last_name(name);
        let mut width = None;
        let mut from_query = false;
        let source = match insert.source.as_deref() {
            Some(query) => match &*query.body {
                SetExpr::Values(rows) => {
                    self.scopes.push(vec![]);
                    let first = rows.rows.first();
                    width = first.map(|r| r.len());
                    let values = rows.rows.iter().flat_map(|r| self.exprs(r.iter()));
                    let values = values.collect();
                    self.scopes.pop();
                    Op::Values { values }
                }
                _ => {
                    from_query = true;
                    let op = self.query(query);
                    if let Op::Project { items, .. } = &op {
                        let known = items.iter().all(|i| !i.expr.has_unknown());
                        width = known.then_some(items.len());
                    }
                    op
                }
            },
            // INSERT INTO t SET a = 1
            None => Op::Values { values: vec![] },
        };
        self.scopes.push(vec![]);
        self.relation(table.clone(), Some(table.clone()));
        let mut columns: Vec<Expr> = insert
            .columns
            .iter()
            .map(|c| self.column(None, &last_name(c), c))
            .collect();
        let (set, mut items) = self.assignments(&insert.assignments);
        columns.extend(set);
        if let Some(ast::OnInsert::DuplicateKeyUpdate(update)) = &insert.on {
            if from_query {
                // The values may read the tables of the SELECT.
                self.ignored.push("ON DUPLICATE KEY UPDATE".into());
            } else {
                let (updated, values) = self.assignments(update);
                // Not given by the INSERT itself, so only checked for existence.
                items.extend(values);
                items.extend(updated.into_iter().map(|expr| Item { expr, name: None }));
            }
        }
        self.scopes.pop();
        *write = Some(Write {
            kind: if insert.replace_into {
                WriteKind::Replace
            } else {
                WriteKind::Insert
            },
            tables: vec![table],
            columns,
            width,
        });
        if items.is_empty() {
            return source;
        }
        Op::Project {
            input: Box::new(source),
            items,
        }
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
                desc: matches!(o.options.sort, Some(ast::OrderBySort::Desc)),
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
        list.iter()
            .map(|a| {
                let column = match &a.target {
                    ast::AssignmentTarget::ColumnName(name) => {
                        let parts: Vec<&str> = name
                            .0
                            .iter()
                            .filter_map(|p| p.as_ident())
                            .map(|i| i.value.as_str())
                            .collect();
                        match parts.as_slice() {
                            [.., table, column] => self.column(Some(table), column, name),
                            [column] => self.column(None, column, name),
                            [] => unknown("assignment is not supported", a),
                        }
                    }
                    _ => unknown("assignment is not supported", a),
                };
                let name = column.as_column().map(|c| c.name.clone());
                let expr = self.expr(&a.value);
                (column, Item { expr, name })
            })
            .unzip()
    }

    fn tables(&self, rels: impl Iterator<Item = RelId>) -> Vec<String> {
        let names = rels.filter_map(|r| self.relations[r.0].table.clone());
        let names: std::collections::BTreeSet<String> = names.collect();
        names.into_iter().collect()
    }

    fn query(&mut self, query: &ast::Query) -> Op {
        self.scopes.push(vec![]);
        let op = self.query_in_scope(query);
        self.scopes.pop();
        op
    }

    fn query_in_scope(&mut self, query: &ast::Query) -> Op {
        if query.with.is_some() {
            return unknown_op("common table expressions are not supported yet", query);
        }
        let select = match &*query.body {
            SetExpr::Select(select) => select,
            SetExpr::Query(inner) if query.order_by.is_none() && query.limit_clause.is_none() => {
                return self.query_in_scope(inner);
            }
            _ => return unknown_op("set operations are not supported yet", query),
        };
        self.ignored
            .extend(query.locks.iter().map(|l| l.to_string()));
        self.ignored
            .extend(select.optimizer_hints.iter().map(|h| h.to_string()));

        let Some(mut op) = self.from(&select.from) else {
            return unknown_op("SELECT without FROM", query);
        };
        if let Some(predicate) = &select.selection {
            op = Op::Filter {
                input: Box::new(op),
                predicate: self.expr(predicate),
            };
        }

        let items = self.items(&select.projection);
        let group = match &select.group_by {
            ast::GroupByExpr::Expressions(keys, modifiers) if modifiers.is_empty() => keys,
            _ => return unknown_op("GROUP BY modifiers are not supported yet", query),
        };
        let keys: Vec<Expr> = group.iter().map(|k| self.key(k, &items, false)).collect();
        let having = select.having.as_ref().map(|h| self.aliased(h, &items));
        let sort = match query.order_by.as_ref().map(|o| &o.kind) {
            None => vec![],
            Some(ast::OrderByKind::Expressions(list)) => list
                .iter()
                .map(|o| SortKey {
                    expr: self.key(&o.expr, &items, true),
                    desc: matches!(o.options.sort, Some(ast::OrderBySort::Desc)),
                })
                .collect(),
            Some(_) => return unknown_op("ORDER BY ALL is not MySQL", query),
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
                };
            }
            Some(_) => return unknown_op("DISTINCT ON is not MySQL", query),
        }
        if !sort.is_empty() {
            op = Op::Sort {
                input: Box::new(op),
                keys: sort,
            };
        }
        let (count, offset) = match &query.limit_clause {
            None => (None, None),
            Some(ast::LimitClause::OffsetCommaLimit { offset, limit }) => {
                (Some(limit), Some(offset))
            }
            Some(ast::LimitClause::LimitOffset { limit, offset, .. }) => {
                (limit.as_ref(), offset.as_ref().map(|o| &o.value))
            }
        };
        if let Some(count) = count {
            op = Op::Limit {
                input: Box::new(op),
                count: self.expr(count),
                offset: offset.map(|o| self.expr(o)),
            };
        }
        Op::Project {
            input: Box::new(op),
            items,
        }
    }

    fn from(&mut self, from: &[ast::TableWithJoins]) -> Option<Op> {
        let mut result: Option<Op> = None;
        for item in from {
            let op = self.joins(item);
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

    fn joins(&mut self, item: &ast::TableWithJoins) -> Op {
        use ast::JoinOperator as J;
        let mut left = self.source(&item.relation);
        for join in &item.joins {
            let right = self.source(&join.relation);
            let (kind, swap, constraint) = match &join.join_operator {
                J::Join(c) | J::Inner(c) | J::CrossJoin(c) => (JoinKind::Inner, false, c),
                J::StraightJoin(c) => {
                    self.ignored.push("STRAIGHT_JOIN".into());
                    (JoinKind::Inner, false, c)
                }
                J::Left(c) | J::LeftOuter(c) => (JoinKind::Left, false, c),
                J::Right(c) | J::RightOuter(c) => (JoinKind::Left, true, c),
                _ => {
                    // Not MySQL. Keep both sides so their columns still resolve.
                    let on = Some(unknown("join type is not supported", join));
                    let (left_box, right) = (Box::new(left), Box::new(right));
                    left = Op::Join {
                        kind: JoinKind::Left,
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
                ast::JoinConstraint::Using(names) => Some(Expr::And {
                    args: names
                        .iter()
                        .map(|n| self.using(&last_name(n), &left, &right))
                        .collect(),
                }),
                other => Some(unknown(
                    "join condition is not supported",
                    format!("{other:?}"),
                )),
            };
            let (l, r) = if swap { (right, left) } else { (left, right) };
            left = Op::Join {
                kind,
                left: Box::new(l),
                right: Box::new(r),
                on,
            };
        }
        left
    }

    fn using(&self, name: &str, left: &Op, right: &Op) -> Expr {
        let find = |side: &Op| {
            let mut owners = side
                .relations()
                .into_iter()
                .filter(|r| self.has_column(*r, name));
            match (owners.next(), owners.next()) {
                (Some(rel), None) => Some(Expr::Column(ColumnRef {
                    rel,
                    name: name.into(),
                })),
                _ => None,
            }
        };
        match (find(left), find(right)) {
            (Some(l), Some(r)) => Expr::Compare {
                op: CompareOp::Eq,
                left: Box::new(l),
                right: Box::new(r),
            },
            _ => unknown("cannot resolve USING column", name),
        }
    }

    fn source(&mut self, factor: &TableFactor) -> Op {
        match factor {
            TableFactor::Table {
                name,
                alias,
                args: None,
                index_directives,
                partitions,
                ..
            } => {
                if !partitions.is_empty() {
                    let names: Vec<_> = partitions.iter().map(|p| p.to_string()).collect();
                    self.ignored
                        .push(format!("PARTITION ({})", names.join(", ")));
                }
                self.ignored
                    .extend(index_directives.iter().map(|d| d.to_string()));
                let table = last_name(name);
                let alias = alias.as_ref().map(|a| a.name.value.to_lowercase());
                let rel = self.relation(alias.unwrap_or_else(|| table.clone()), Some(table));
                self.relations[rel.0].index_hints = index_directives
                    .iter()
                    .filter_map(|d| match d {
                        ast::TableIndexDirective::MySql(h) => Some(&h.index_names),
                        _ => None,
                    })
                    .flatten()
                    .map(|n| n.value.to_lowercase())
                    .collect();
                Op::Scan { rel }
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias: None,
            } => self.joins(table_with_joins),
            TableFactor::Derived { alias, .. } => {
                let alias = alias.as_ref().map(|a| a.name.value.to_lowercase());
                let rel = self.relation(alias.unwrap_or_else(|| "derived".into()), None);
                Op::Unknown {
                    reason: "derived tables are not supported yet".into(),
                    sql: factor.to_string(),
                    rel: Some(rel),
                }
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
            index_hints: vec![],
        });
        self.scopes
            .last_mut()
            .expect("inside a query")
            .push((alias, rel));
        rel
    }

    fn has_column(&self, rel: RelId, name: &str) -> bool {
        let table = self.relations[rel.0].table.as_deref();
        table
            .and_then(|t| self.catalog.table(t))
            .is_some_and(|t| t.column(name).is_some())
    }

    fn is_known(&self, rel: RelId) -> bool {
        let table = self.relations[rel.0].table.as_deref();
        table.is_some_and(|t| self.catalog.table(t).is_some())
    }

    fn items(&mut self, projection: &[ast::SelectItem]) -> Vec<Item> {
        let mut items = vec![];
        for item in projection {
            let rels: Vec<RelId> = match item {
                ast::SelectItem::UnnamedExpr(e) => {
                    items.push(Item {
                        expr: self.expr(e),
                        name: None,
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
            if rels.is_empty() || !rels.iter().all(|r| self.is_known(*r)) {
                items.push(Item {
                    expr: unknown("cannot expand *", item),
                    name: None,
                });
                continue;
            }
            for rel in rels {
                let table = self.relations[rel.0].table.as_deref().unwrap_or_default();
                let columns = self.catalog.table(table).map(|t| t.columns.as_slice());
                items.extend(columns.unwrap_or_default().iter().map(|c| Item {
                    expr: Expr::Column(ColumnRef {
                        rel,
                        name: c.name.clone(),
                    }),
                    name: None,
                }));
            }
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
        let name = name.to_lowercase();
        let qualifier = qualifier.map(str::to_lowercase);
        for scope in self.scopes.iter().rev() {
            let mut matches = scope.iter().filter(|(alias, rel)| match &qualifier {
                Some(q) => alias == q,
                None => self.has_column(*rel, &name),
            });
            match (matches.next(), matches.next()) {
                (Some(_), Some(_)) => return unknown("ambiguous column", sql.to_string()),
                (Some((_, rel)), None) => {
                    // A table outside the schema could own this name as well.
                    let hidden = scope.iter().any(|(_, r)| !self.is_known(*r));
                    if qualifier.is_none() && hidden {
                        return unknown("ambiguous column", sql.to_string());
                    }
                    if self.is_known(*rel) && !self.has_column(*rel, &name) {
                        return unknown("column is not in the schema", sql.to_string());
                    }
                    return Expr::Column(ColumnRef { rel: *rel, name });
                }
                (None, _) if qualifier.is_none() => {
                    if scope.iter().any(|(_, r)| !self.is_known(*r)) {
                        break;
                    }
                }
                (None, _) => {}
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
            },
            E::Identifier(ident) => self.column(None, &ident.value, expr),
            E::CompoundIdentifier(parts) if parts.len() >= 2 => {
                let n = parts.len();
                self.column(Some(&parts[n - 2].value), &parts[n - 1].value, expr)
            }
            E::Nested(inner) => self.expr(inner),
            E::Value(v) => literal(&v.value),
            E::TypedString(t) => Expr::Literal {
                kind: LiteralKind::String,
                value: t.value.value.to_string(),
            },
            E::Interval(i) => {
                let value = self.expr(&i.value);
                Expr::Call {
                    name: "interval".into(),
                    args: vec![value],
                }
            }
            E::BinaryOp { left, op, right } => {
                let (l, r) = (self.expr(left), self.expr(right));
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
                    arg: self.boxed(arg),
                    pattern: self.boxed(pattern),
                };
                if *negated { not(result) } else { result }
            }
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
            } => Expr::Call {
                name: format!("cast_{}", data_type.to_string().to_lowercase()),
                args: vec![self.expr(arg)],
            },
            E::Case {
                operand,
                conditions,
                else_result,
                ..
            } => {
                let mut args = self.exprs(operand.as_deref());
                for when in conditions {
                    args.push(self.expr(&when.condition));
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

    fn function(&mut self, f: &ast::Function) -> Expr {
        let name = last_name(&f.name);
        if f.over.is_some() {
            return unknown("window functions are not supported yet", f);
        }
        let mut args = vec![];
        let mut distinct = false;
        match &f.args {
            ast::FunctionArguments::None => {}
            ast::FunctionArguments::Subquery(_) => return unknown("unsupported argument", f),
            ast::FunctionArguments::List(list) => {
                distinct = matches!(
                    list.duplicate_treatment,
                    Some(ast::DuplicateTreatment::Distinct)
                );
                for arg in &list.args {
                    match arg {
                        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(e)) => {
                            args.push(self.expr(e))
                        }
                        // count(*) counts rows and reads no column.
                        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Wildcard) => {}
                        _ => return unknown("unsupported argument", f),
                    }
                }
                // GROUP_CONCAT(x ORDER BY y): y is read like an argument.
                for clause in &list.clauses {
                    match clause {
                        ast::FunctionArgumentClause::OrderBy(keys) => {
                            args.extend(keys.iter().map(|k| self.expr(&k.expr)))
                        }
                        ast::FunctionArgumentClause::Separator(_) => {}
                        _ => return unknown("unsupported argument", f),
                    }
                }
            }
        }
        if name == "regexp_like" && args.len() == 2 {
            let pattern = Box::new(args.remove(1));
            return Expr::Regexp {
                arg: Box::new(args.remove(0)),
                pattern,
            };
        }
        if AGGREGATES.contains(&name.as_str()) {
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

fn find_alias(name: &str, items: &[Item]) -> Option<Expr> {
    let name = name.to_lowercase();
    items
        .iter()
        .find(|i| i.name.as_deref() == Some(&name))
        .map(|i| i.expr.clone())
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
        V::Boolean(_) => LiteralKind::Number,
        V::Placeholder(name) => return Expr::Param { name: name.clone() },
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
        Bin::And => {
            let args = [left, right].into_iter().flat_map(|e| match e {
                Expr::And { args } => args,
                other => vec![other],
            });
            return Expr::And {
                args: args.collect(),
            };
        }
        Bin::Or => {
            let args = [left, right].into_iter().flat_map(|e| match e {
                Expr::Or { args } => args,
                other => vec![other],
            });
            return Expr::Or {
                args: args.collect(),
            };
        }
        Bin::Eq => compare(CompareOp::Eq),
        Bin::NotEq => compare(CompareOp::Ne),
        Bin::Lt => compare(CompareOp::Lt),
        Bin::LtEq => compare(CompareOp::Le),
        Bin::Gt => compare(CompareOp::Gt),
        Bin::GtEq => compare(CompareOp::Ge),
        Bin::Spaceship => compare(CompareOp::NullSafeEq),
        other => {
            return Expr::Call {
                name: other.to_string(),
                args: vec![left, right],
            };
        }
    };
    Expr::Compare { op, left, right }
}
