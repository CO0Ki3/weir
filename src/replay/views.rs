//! What views read, as it was when they were made. CASCADE of PostgreSQL drops those that
//! read what goes, and a view keeps its columns when a table gets more.

use super::made::Columns;
use super::{Kind, Replay, last_part, schema_part};
use crate::words::{Words, is};
use sqlparser::tokenizer::{Token, Tokenizer};

#[derive(Clone, Default)]
pub(super) struct Reads {
    /// Tables and views.
    from: Vec<String>,
    /// Columns that it uses, with their table.
    used: Vec<(String, String)>,
    /// What it gives, if that is clear.
    pub columns: Option<Columns>,
}

/// One level of parentheses.
#[derive(Clone, Copy, Default)]
struct Level {
    /// The number of the SELECT, from 1 on.
    select: usize,
    from: bool,
}

/// A table that a query reads.
struct Relation {
    /// How it is called there.
    alias: String,
    path: Vec<Token>,
    select: usize,
}

/// The tables that a query names, and the number of the SELECT that each token is in.
fn relations(tokens: &[Token]) -> (Vec<Relation>, Vec<usize>) {
    let ends = [
        "WHERE",
        "GROUP",
        "HAVING",
        "ORDER",
        "LIMIT",
        "OFFSET",
        "FETCH",
        "UNION",
        "INTERSECT",
        "EXCEPT",
        "WINDOW",
        "FOR",
        "ON",
        "USING",
        "JOIN",
        "INNER",
        "LEFT",
        "RIGHT",
        "FULL",
        "CROSS",
        "NATURAL",
        "WITH",
        "TABLESAMPLE",
    ];
    let mut found = vec![];
    let mut with = vec![];
    let mut levels = vec![Level::default()];
    let mut next = false;
    let mut selects = 0;
    let mut places: Vec<usize> = vec![];
    let mut i = 0;
    while i < tokens.len() {
        let Some(level) = levels.last_mut() else {
            break;
        };
        let t = &tokens[i];
        places.resize(i + 1, level.select);
        let before = i.checked_sub(1).map(|i| &tokens[i]);
        // `name AS (` of WITH
        if let [Token::Word(w), a, b, ..] = &tokens[i..]
            && is(a, "AS")
            && (*b == Token::LParen || is(b, "MATERIALIZED") || is(b, "NOT"))
        {
            with.push(w.value.to_lowercase());
        }
        if *t == Token::LParen {
            levels.push(Level::default());
            next = false;
        } else if *t == Token::RParen {
            levels.pop();
        } else if is(t, "SELECT") {
            selects += 1;
            *level = Level {
                select: selects,
                from: false,
            };
        } else if is(t, "FROM") && level.select > 0 && !before.is_some_and(|b| is(b, "DISTINCT")) {
            level.from = true;
            next = true;
        } else if is(t, "JOIN") || *t == Token::Comma && level.from {
            next = true;
        } else if [
            "WHERE", "GROUP", "ORDER", "HAVING", "UNION", "LIMIT", "WINDOW",
        ]
        .iter()
        .any(|w| is(t, w))
        {
            level.from = false;
        } else if next && !is(t, "ONLY") && !is(t, "LATERAL") {
            next = false;
            let mut words = Words { left: &tokens[i..] };
            let Some((schema, name)) = words.path() else {
                i += 1;
                continue;
            };
            let path = tokens[i..tokens.len() - words.left.len()].to_vec();
            let end = tokens.len() - words.left.len();
            if words.left.first() != Some(&Token::LParen) {
                words.eat("AS");
                let alias = match words.left.first() {
                    Some(Token::Word(w))
                        if !ends.iter().any(|e| w.value.eq_ignore_ascii_case(e)) =>
                    {
                        w.value.to_lowercase()
                    }
                    _ => name.clone(),
                };
                if schema.is_some() || !with.contains(&name) {
                    found.push(Relation {
                        alias,
                        path,
                        select: level.select,
                    });
                }
            }
            i = end;
            continue;
        }
        i += 1;
    }
    places.resize(tokens.len(), 0);
    (found, places)
}

impl Replay {
    /// The names of the columns of a table or a view.
    fn columns_now(&self, key: &str) -> Vec<String> {
        if let Some(reads) = self.reads.get(key) {
            let columns = reads.columns.iter().flatten();
            return columns.map(|(n, _)| n.clone()).collect();
        }
        let table = self.tables.iter().find(|t| t.name == key);
        let items = table.iter().flat_map(|t| &t.items);
        let columns = items.filter(|i| i.kind == Kind::Column);
        columns.map(|i| i.name.clone()).collect()
    }

    /// Looks at the query of a view that is new.
    pub(super) fn read_view(&self, sql: &str) -> Reads {
        let tokens = Tokenizer::new(self.rules.dialect, sql)
            .with_unescape(false)
            .tokenize();
        let mut tokens = tokens.unwrap_or_default();
        tokens.retain(|t| !matches!(t, Token::Whitespace(_)));
        let body = tokens.iter().position(|t| is(t, "AS")).unwrap_or(0);
        let body = &tokens[body..];
        let (relations, places) = relations(body);
        let mut named: Vec<(Relation, String)> = vec![];
        for relation in relations {
            let mut path = Words {
                left: &relation.path,
            };
            if let Some(key) = self.known(&mut path) {
                named.push((relation, key));
            }
        }
        let mut used = vec![];
        for (i, t) in body.iter().enumerate() {
            let before = i.checked_sub(1).map(|i| &body[i]);
            let table = match i.checked_sub(2).map(|i| &body[i]) {
                Some(Token::Word(w)) if before == Some(&Token::Period) => {
                    Some(w.value.to_lowercase())
                }
                _ => None,
            };
            let own = named
                .iter()
                .filter(|(r, _)| table.as_ref().is_none_or(|t| *t == r.alias));
            match t {
                Token::Word(w)
                    if body.get(i + 1) != Some(&Token::LParen)
                        && !before.is_some_and(|b| is(b, "AS")) =>
                {
                    let name = w.value.to_lowercase();
                    let has = |k: &&(Relation, String)| self.columns_now(&k.1).contains(&name);
                    let mut with: Vec<&String> = own.filter(has).map(|(_, k)| k).collect();
                    with.dedup();
                    // Without a table, it would have to be clear.
                    if table.is_some() || with.len() == 1 {
                        used.extend(with.into_iter().map(|k| (k.clone(), name.clone())));
                    }
                }
                // Not `count(*)` and `a * b`
                Token::Mul
                    if before.is_some_and(|b| {
                        [Token::Comma, Token::Period].contains(b)
                            || is(b, "SELECT")
                            || is(b, "DISTINCT")
                    }) =>
                {
                    // Alone, it is for the tables of its own SELECT.
                    for (_, key) in own.filter(|(r, _)| table.is_some() || r.select == places[i]) {
                        let all = self.columns_now(key).into_iter();
                        used.extend(all.map(|c| (key.clone(), c)));
                    }
                }
                _ => {}
            }
        }
        Reads {
            from: named.into_iter().map(|(_, k)| k).collect(),
            used,
            columns: self.view_columns(sql),
        }
    }

    pub(super) fn drop_view(&mut self, name: &str) {
        self.views.retain(|v| v.0 != name);
        self.reads.remove(name);
        if !self.has(name) {
            self.indexes.retain(|i| i.table != name);
        }
    }

    /// Whether a view uses a column.
    pub(super) fn is_used(&self, table: &str, column: &str) -> bool {
        let mut used = self.reads.values().flat_map(|r| &r.used);
        used.any(|(t, c)| t == table && c == column)
    }

    /// Drops the views that read a table or a view, or only those that use a column of it.
    pub(super) fn drop_dependent(&mut self, name: &str, column: Option<&str>) {
        let uses = |r: &Reads| match column {
            None => r.from.iter().any(|f| f == name),
            Some(column) => r.used.iter().any(|(t, c)| t == name && c == column),
        };
        let gone = self.reads.iter().filter(|(_, r)| uses(r));
        let gone: Vec<String> = gone.map(|(n, _)| n.clone()).collect();
        for view in gone.into_iter().filter(|v| v != name) {
            self.drop_view(&view);
            self.drop_dependent(&view, None);
        }
    }

    /// A table or a view that views read has another name now.
    pub(super) fn follow_name(&mut self, old: &str, new: &str) {
        for reads in self.reads.values_mut() {
            let used = reads.used.iter_mut().map(|(t, _)| t);
            for name in reads.from.iter_mut().chain(used).filter(|n| *n == old) {
                *name = new.to_string();
            }
        }
        if let Some(own) = self.reads.remove(old) {
            self.reads.insert(new.to_string(), own);
        }
    }

    pub(super) fn follow_column(&mut self, table: &str, old: &str, new: &str) {
        let used = self.reads.values_mut().flat_map(|r| &mut r.used);
        for (_, column) in used.filter(|(t, c)| t == table && c == old) {
            *column = new.to_string();
        }
    }

    /// The table or view that a schema holds.
    pub(super) fn is_in(key: &str, schema: &str) -> bool {
        schema_part(key) == schema && !last_part(key).is_empty()
    }
}
