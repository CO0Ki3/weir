//! Turns the statements of a script into logical plans.

use crate::catalog::{Catalog, TypeClass};
use crate::plan::*;
use crate::rules::Rules;
use sqlparser::ast::{self, BinaryOperator as Bin, SetExpr, TableFactor, UnaryOperator};
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer, Whitespace};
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
    "corr",
    "range_agg",
];

/// One statement of a script, not yet parsed, so that a statement the parser
/// rejects does not take the rest of the file down with it.
pub struct Chunk {
    pub line: u64,
    tokens: Vec<TokenWithSpan>,
    rules: &'static Rules,
}

impl Chunk {
    pub fn parse(self) -> Result<ast::Statement, String> {
        let mut parser = Parser::new(self.rules.dialect).with_tokens_with_locations(self.tokens);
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

    /// True if `ALTER TABLE name` is followed by these words.
    pub fn alters(&self, words: &[&str]) -> bool {
        let mut tokens = self
            .tokens
            .iter()
            .map(|t| &t.token)
            .filter(|t| !matches!(t, Token::Whitespace(_)));
        let is = |t: &Token, word: &str| match t {
            Token::Word(w) => w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word),
            _ => false,
        };
        // Up to the name, which ends at the first word not joined by a dot.
        let mut rest = tokens
            .by_ref()
            .skip_while(|t| !is(t, "TABLE"))
            .skip(1)
            .peekable();
        while rest
            .next_if(|t| ["IF", "EXISTS", "ONLY"].iter().any(|w| is(t, w)))
            .is_some()
        {}
        rest.next();
        while rest.next_if(|t| **t == Token::Period).is_some() {
            rest.next();
        }
        words.iter().all(|w| rest.next().is_some_and(|t| is(t, w)))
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
        let words: Vec<(usize, String)> = self.words().collect();
        let start = words
            .windows(2)
            .find(|w| w[0].1 == "PARTITION" && w[1].1 == "BY" && depths[w[0].0] == 0)
            .map(|w| w[0].0);
        if let Some(start) = start {
            self.tokens.truncate(start);
        }
        start.is_some()
    }

    /// Removes the sequence options after `ADD GENERATED ... AS IDENTITY`.
    pub fn cut_identity(&mut self) {
        let end = self.words().find(|(_, w)| w == "IDENTITY").map(|(i, _)| i);
        if let Some(end) = end {
            self.tokens.truncate(end + 1);
        }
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

    /// The text without comments in front of it.
    fn without_heading(&self) -> String {
        let blank = |t: &&TokenWithSpan| matches!(t.token, Token::Whitespace(_));
        let tokens = self.tokens.iter().skip_while(blank);
        let text: String = tokens.map(|t| t.token.to_string()).collect();
        text.trim().to_string()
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

pub fn split_statements(sql: &str, rules: &'static Rules) -> Result<Vec<Chunk>, String> {
    let tokens = Tokenizer::new(rules.dialect, sql)
        // Keeps `''` and backslashes, so that the text can be written out again.
        .with_unescape(false)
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
                rules,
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
            let mut lower = Lower {
                catalog,
                relations: vec![],
                scopes: vec![],
                ignored: vec![],
                ctes: vec![],
                merged: BTreeMap::new(),
                uses: BTreeMap::new(),
                hidden: BTreeSet::new(),
                common: BTreeSet::new(),
                last_scope: vec![],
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
            for uses in lower.uses.values().filter(|u| u.len() > 1) {
                for range in uses {
                    lower.relations[range.clone()]
                        .iter_mut()
                        .for_each(|r| r.shared = true);
                }
            }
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
        ctes: vec![],
        merged: BTreeMap::new(),
        uses: BTreeMap::new(),
        hidden: BTreeSet::new(),
        common: BTreeSet::new(),
        last_scope: vec![],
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
    /// Common table expressions in reach, innermost last.
    ctes: Vec<Cte>,
    /// Relations that each use of a CTE created, by the text of the CTE.
    uses: BTreeMap<String, Vec<std::ops::Range<usize>>>,
    /// Columns that a USING join shows through the other table.
    hidden: BTreeSet<(RelId, String)>,
    /// Columns that stand for both sides of a USING join.
    common: BTreeSet<(RelId, String)>,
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

/// CTEs that use each other twice double the plan with every step.
const MAX_RELATIONS: usize = 5000;

/// Expression nodes that a derived table may bring when it is merged. Merging
/// copies them to every use, which can double at each level of nesting.
const MAX_MERGED: usize = 500;

impl Lower<'_> {
    fn update(&mut self, update: &ast::Update, write: &mut Option<Write>) -> Op {
        self.scopes.push(vec![]);
        let mut from = vec![update.table.clone()];
        if let Some(
            ast::UpdateTableFromKind::BeforeSet(more) | ast::UpdateTableFromKind::AfterSet(more),
        ) = &update.from
        {
            from.extend(more.iter().cloned());
        }
        let source = self.read(&from, &update.selection, &update.order_by, &update.limit);
        let (columns, mut items) = self.assignments(&update.assignments);
        items.extend(self.items(update.returning.as_deref().unwrap_or_default()));
        self.scopes.pop();
        let changed = columns.iter().filter_map(|c| c.as_column()).map(|c| c.rel);
        *write = Some(Write {
            kind: WriteKind::Update,
            tables: self.tables(changed),
            columns,
            width: None,
            conflict: vec![],
            defaulted: update
                .assignments
                .iter()
                .enumerate()
                .filter(|(_, a)| is_default(&a.value))
                .map(|(i, _)| i)
                .collect(),
            ignore: false,
        });
        Op::Project {
            input: Box::new(source),
            items,
        }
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
        let items = self.items(delete.returning.as_deref().unwrap_or_default());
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
            tables: self.tables(changed),
            columns: vec![],
            width: None,
            conflict: vec![],
            defaulted: vec![],
            ignore: false,
        });
        op
    }

    fn insert(&mut self, insert: &ast::Insert, write: &mut Option<Write>) -> Op {
        let ast::TableObject::TableName(name) = &insert.table else {
            return unknown_op("INSERT target is not supported", insert);
        };
        let table = last_name(name);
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
                        let known = items.iter().all(|i| !i.expr.has_unknown());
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
        self.relation(table.clone(), Some(table.clone()));
        let mut columns: Vec<Expr> = insert
            .columns
            .iter()
            .map(|c| self.column(None, &last_name(c), c))
            .collect();
        let (set, mut items) = self.assignments(&insert.assignments);
        let named = columns.len();
        columns.extend(set);
        let set = insert.assignments.iter().enumerate();
        defaulted.extend(
            set.filter(|(_, a)| is_default(&a.value))
                .map(|(i, _)| named + i),
        );
        let mut conflict = vec![];
        if let Some(ast::OnInsert::OnConflict(on)) = &insert.on {
            if let Some(ast::ConflictTarget::Columns { columns, .. }) = &on.conflict_target {
                conflict = columns.iter().map(|c| c.value.to_lowercase()).collect();
            }
            if let ast::OnConflictAction::DoUpdate(update) = &on.action {
                // EXCLUDED is the row that was meant to be inserted.
                self.scopes.push(vec![]);
                let rel = self.relation("excluded".into(), None);
                let columns = self.catalog.table(&table);
                self.relations[rel.0].columns =
                    columns.map(|t| t.columns.iter().map(|c| c.name.clone()).collect());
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
        items.extend(self.items(insert.returning.as_deref().unwrap_or_default()));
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
                    None if insert.columns.is_empty() => {
                        let table = self.catalog.table(&table);
                        table.map(|t| t.columns.iter().map(|c| c.name.clone()).collect())
                    }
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
            kind: if insert.replace_into {
                WriteKind::Replace
            } else {
                WriteKind::Insert
            },
            tables: vec![table],
            columns,
            width,
            conflict,
            defaulted,
            // OVERRIDING SYSTEM VALUE is not about missing values, but it does
            // allow what is reported for identity columns.
            ignore: insert.ignore,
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
        let op = self.query_in_scope(query);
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
            _ => return unknown_op("this kind of query is not supported", query),
        };
        self.ignored
            .extend(query.locks.iter().map(|l| l.to_string()));
        self.ignored
            .extend(select.optimizer_hints.iter().map(|h| h.to_string()));

        let Some(mut op) = self.from(&select.from) else {
            return unknown_op("SELECT without FROM", query);
        };
        if let Some(predicate) = &select.selection {
            let predicate = self.expr(predicate);
            push_down(&mut op, &predicate);
            op = Op::Filter {
                input: Box::new(op),
                predicate,
            };
        }

        let items = self.items(&select.projection);
        let group = match &select.group_by {
            ast::GroupByExpr::Expressions(keys, modifiers) if modifiers.is_empty() => keys,
            _ => return unknown_op("GROUP BY modifiers are not supported yet", query),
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
            Some(ast::Distinct::On(on)) => {
                op = Op::Aggregate {
                    input: Box::new(op),
                    keys: on.iter().map(|e| self.key(e, &items, true)).collect(),
                    aggregates: vec![],
                    distinct: true,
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
        Op::Project {
            input: Box::new(op),
            items,
        }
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

    /// PostgreSQL sorts NULL as the largest value and MySQL as the smallest.
    fn nulls_first(&self, options: &ast::OrderByOptions) -> bool {
        let desc = is_desc(options);
        let usual = desc == self.catalog.rules.is_postgres();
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
            let right = self.source(&join.relation, joined);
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
                        .map(|n| self.using(&last_name(n), start, middle, swap))
                        .collect(),
                }),
                other => Some(unknown(
                    "join condition is not supported",
                    format!("{other:?}"),
                )),
            };
            let (mut l, mut r) = if swap { (right, left) } else { (left, right) };
            if let (JoinKind::Inner, Some(on)) = (kind, &on) {
                push_down(&mut l, on);
                push_down(&mut r, on);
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
        let postgres = self.catalog.rules.is_postgres();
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
                    && !(postgres && matches!(*input, Op::Sort { .. }))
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
            },
        }
    }

    fn union(&mut self, query: &ast::Query) -> Op {
        let mut distinct = false;
        let mut branches = vec![];
        let mut open = vec![&*query.body];
        while let Some(part) = open.pop() {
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
                let text = cte.query.to_string().to_lowercase();
                // Without RECURSIVE its own name means a table or an earlier CTE.
                let recursive = recursive
                    && text
                        .split(|c: char| !c.is_alphanumeric() && c != '_')
                        .any(|w| w == name);
                if recursive || self.relations.len() > MAX_RELATIONS {
                    let rel = self.relation(label.name.value.to_lowercase(), None);
                    return Op::Unknown {
                        reason: format!("recursive or very large CTE `{name}` is not supported"),
                        sql: cte.to_string(),
                        rel: Some(rel),
                    };
                }
                // A CTE sees only those defined before it.
                let later = self.ctes.split_off(at);
                let start = self.relations.len();
                let nearer = self.scopes.split_off(depth);
                let body = self.query(&cte.query);
                self.scopes.extend(nearer);
                let fenced = self.is_fenced(&cte, uses);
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
            } => self.joins(table_with_joins, true),
            TableFactor::Derived {
                lateral,
                subquery,
                alias: Some(alias),
                ..
            } => self.derived(subquery, alias, *lateral, joined),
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
        let name = name.to_lowercase();
        let qualifier = qualifier.map(str::to_lowercase);
        for scope in self.scopes.iter().rev() {
            let mut matches = scope.iter().filter(|(alias, rel)| match &qualifier {
                Some(q) => alias == q,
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
            E::Identifier(ident) if is_default(expr) => Expr::Call {
                name: ident.value.to_lowercase(),
                args: vec![],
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
            E::BinaryOp { left, op, right } if regex_operator(op).is_none() => {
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
            } => not(self.any(left, right)),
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
            E::IsTrue(inner) if self.catalog.rules.is_postgres() => self.expr(inner),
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

    fn is_text(&self, column: &ColumnRef) -> bool {
        let table = self.relations[column.rel.0].table.as_deref();
        let table = table.and_then(|t| self.catalog.table(t));
        let column = table.and_then(|t| t.column(&column.name));
        column.is_some_and(|c| matches!(c.class, TypeClass::String(_)))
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
            other => Expr::InList {
                arg,
                list: vec![self.expr(other)],
            },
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
                op: "regexp".into(),
                arg: Box::new(args.remove(0)),
                pattern,
            };
        }
        if let Some(filter) = &f.filter {
            args.push(self.expr(filter));
        }
        args.extend(f.within_group.iter().map(|k| self.expr(&k.expr)));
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

/// Names that an outer query sees. `None` if one cannot be told.
fn output_names(query: &Op) -> Option<Vec<String>> {
    let Op::Project { items, .. } = query else {
        return None;
    };
    let name = |i: &Item| match (&i.name, &i.expr) {
        (Some(name), _) => Some(name.clone()),
        (None, Expr::Column(c)) => Some(c.name.clone()),
        (None, Expr::Unknown { .. }) => None,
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
            Op::Derived { queries, .. } => queries.len() == 1,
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
    small && is_plain(source) && items.iter().all(simple)
}

/// Copies conditions on a derived table into the queries behind it, as MySQL
/// does, so that indexes inside can serve them.
fn push_down(op: &mut Op, predicate: &Expr) {
    match op {
        Op::Filter { input, .. } => push_down(input, predicate),
        Op::Join {
            kind, left, right, ..
        } => {
            push_down(left, predicate);
            if *kind == JoinKind::Inner {
                push_down(right, predicate);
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
                        for query in queries.iter_mut() {
                            push_into(query, part, &names, &used);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn push_into(query: &mut Op, predicate: &Expr, names: &[String], used: &[usize]) {
    let Op::Project { input, items } = query else {
        return;
    };
    // Below a LIMIT the condition would change which rows are kept, and below
    // a GROUP BY only its keys are the same for the whole group.
    let mut allowed = items.len() == names.len();
    input.walk(&mut |op| match op {
        Op::Limit { .. } | Op::Unknown { .. } => allowed = false,
        Op::Aggregate { keys, .. } => {
            allowed &= used.iter().all(|i| {
                let key = items.get(*i).and_then(|i| i.expr.as_column());
                key.is_some_and(|c| keys.iter().any(|k| k.as_column() == Some(c)))
            });
        }
        _ => {}
    });
    if !allowed || used.iter().any(|i| items[*i].expr.has_unknown()) {
        return;
    }
    let mut inner = predicate.clone();
    inner.replace_columns(&|c| {
        let at = names.iter().position(|n| *n == c.name)?;
        Some(items[at].expr.clone())
    });
    let source = input.source_mut();
    push_down(source, &inner);
    let old = std::mem::replace(source, Op::Values { values: vec![] });
    *source = Op::Filter {
        input: Box::new(old),
        predicate: inner,
    };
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
        other => {
            return Expr::Call {
                name: other.to_string(),
                args: vec![left, right],
            };
        }
    };
    Expr::Compare { op, left, right }
}
