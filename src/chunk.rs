//! The statements of a script as tokens: how to split them, what they are called,
//! what makes two of them the same, and how to rewrite what the parser does not know.

use crate::catalog::{Partitioning, TypeClass, View, classify};
use crate::lower::{GROUPING_SETS, NEGATED};
use crate::origin;
use crate::plan::Runs;
use crate::rules::{Rules, WIDE};
use crate::shape::Values;
use sqlparser::ast;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer, Whitespace};
use std::collections::{BTreeMap, BTreeSet};

/// One statement of a script, not yet parsed, so that a statement the parser
/// rejects does not take the rest of the file down with it.
pub struct Chunk {
    pub line: u64,
    tokens: Vec<TokenWithSpan>,
    rules: &'static Rules,
}

fn comment_of(token: &Token) -> Option<&str> {
    match token {
        Token::Whitespace(Whitespace::SingleLineComment { comment, .. }) => Some(comment),
        Token::Whitespace(Whitespace::MultiLineComment(comment)) => Some(comment),
        _ => None,
    }
}

/// A token as it can be read again.
pub fn spell(token: &Token) -> String {
    match token {
        // The tokenizer has resolved what the backslashes stand for.
        Token::EscapedStringLiteral(text) => {
            let text = text.replace('\\', "\\\\").replace('\'', "\\'");
            let text = text.replace('\n', "\\n").replace('\r', "\\r");
            format!("E'{text}'")
        }
        other => other.to_string(),
    }
}

/// Ends a statement for a script. A comment at its end would take the semicolon along.
pub fn terminated(sql: &str) -> String {
    let last = sql.lines().next_back().unwrap_or_default();
    let comment = last.contains("--") || last.contains('#');
    format!("{sql}{};", if comment { "\n" } else { "" })
}

/// Takes out commands for psql, such as `\restrict`. Blank lines keep the count.
pub fn without_commands(sql: &str) -> String {
    let lines = sql.lines();
    let lines = lines.map(|l| if l.starts_with('\\') { "" } else { l });
    lines.collect::<Vec<_>>().join("\n")
}

/// The parts of a script for `mysql`, each with its first line. What stands between two
/// DELIMITER lines is split where its own delimiter is, and marked.
pub fn delimited(sql: &str) -> Vec<(usize, String, bool)> {
    let mut parts = vec![(0, String::new(), false)];
    let mut own: Option<String> = None;
    // The quote or the comment that is open, where a delimiter is none.
    let mut open = None;
    for (i, line) in sql.lines().enumerate() {
        let mut words = line.split_whitespace();
        let first = words.next();
        if first.is_some_and(|w| w.eq_ignore_ascii_case("delimiter")) {
            own = words.next().filter(|w| *w != ";").map(String::from);
            parts.push((i + 1, String::new(), own.is_some()));
            continue;
        }
        let mut start = 0;
        let mut at = 0;
        while let Some(delimiter) = own.as_deref()
            && let Some(c) = line[at..].chars().next()
        {
            let rest = &line[at..];
            let mut step = c.len_utf8();
            match open {
                Some('*') if rest.starts_with("*/") => {
                    (open, step) = (None, 2);
                }
                Some('*') => {}
                Some(_) if c == '\\' => {
                    step += rest[1..].chars().next().map_or(0, char::len_utf8);
                }
                Some(quote) if c == quote => open = None,
                Some(_) => {}
                None if rest.starts_with(delimiter) => {
                    if let Some(last) = parts.last_mut() {
                        last.1.push_str(&line[start..at]);
                    }
                    parts.push((i, String::new(), true));
                    step = delimiter.len();
                    start = at + step;
                }
                None if c == '#' || rest == "--" || rest.starts_with("-- ") => break,
                None if rest.starts_with("/*") => (open, step) = (Some('*'), 2),
                None if ['\'', '"', '`'].contains(&c) => open = Some(c),
                None => {}
            }
            at += step;
        }
        if let Some(last) = parts.last_mut() {
            last.1.push_str(&line[start..]);
            last.1.push('\n');
        }
    }
    parts.retain(|p| !p.1.trim().is_empty());
    parts
}

/// Takes the definitions of triggers and procedures out of a script for `mysql`,
/// where they stand between two DELIMITER lines. Returns the rest, on the same
/// lines, and the tables with a trigger in front of an INSERT.
pub fn without_routines(sql: &str) -> (String, Vec<String>) {
    let (mut rest, mut routines) = (String::new(), String::new());
    let mut inside = false;
    for line in sql.lines() {
        let mut words = line.split_whitespace();
        if words
            .next()
            .is_some_and(|w| w.eq_ignore_ascii_case("delimiter"))
        {
            inside = words.next() != Some(";");
        } else if inside {
            routines.push_str(line);
            routines.push('\n');
        } else {
            rest.push_str(line);
        }
        rest.push('\n');
    }
    let words: Vec<&str> = routines.split_whitespace().collect();
    let filled = words.windows(4).filter(|w| {
        let is = |i: usize, word: &str| w[i].eq_ignore_ascii_case(word);
        is(0, "before") && is(1, "insert") && is(2, "on")
    });
    let name = |w: &[&str]| {
        let last = w[3].rsplit('.').next().unwrap_or(w[3]);
        last.replace('`', "").to_lowercase()
    };
    (rest, filled.map(name).collect())
}

/// Stands for an expression in an ON CONFLICT target.
pub const EXPRESSION: &str = "weir_expression";

impl Chunk {
    pub fn parse(mut self) -> Result<ast::Statement, String> {
        if self.rules.is_postgres() {
            self.simplify();
        } else if self.rules.is_sqlserver() {
            self.simplify_t_sql();
        }
        self.simplify_windows();
        if !self.starts_with(&["CREATE"]) && !self.starts_with(&["ALTER"]) {
            self.simplify_query();
        }
        let mut parser = Parser::new(self.rules.dialect).with_tokens_with_locations(self.tokens);
        let statement = parser.parse_statement().map_err(|e| e.to_string())?;
        match parser.peek_token().token {
            Token::EOF => Ok(statement),
            extra => Err(format!("unexpected `{extra}` after the statement")),
        }
    }

    /// Unquoted words of the statement with their positions, in upper case.
    pub fn words(&self) -> impl Iterator<Item = (usize, String)> + '_ {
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
        // A column can be called `view` too, but comes in parentheses.
        let paren = self.tokens.iter().position(|t| t.token == Token::LParen);
        let mut head = self
            .words()
            .take_while(|(i, w)| w != "AS" && w != "TABLE" && paren.is_none_or(|p| *i < p));
        self.starts_with(&["CREATE"]) && head.any(|(_, w)| w == "VIEW")
    }

    /// The name and the query of a `CREATE VIEW`.
    pub fn view(&self) -> Option<(String, View)> {
        let (mut schema, mut name) = self.path_after("VIEW")?;
        // The text that SQL Server keeps can have an old name, so the export
        // puts the real one in front.
        let named = self
            .comments()
            .find_map(|c| c.trim().strip_prefix("view: "));
        if let Some((outer, inner)) = named.and_then(|n| n.split_once("].[")) {
            schema = Some(outer.trim_start_matches('[').to_lowercase());
            name = inner
                .trim_end_matches(']')
                .replace("]]", "]")
                .to_lowercase();
        }
        let depths = self.depths();
        let words: Vec<(usize, String)> = self.words().filter(|(i, _)| depths[*i] == 0).collect();
        let at = words.iter().position(|(_, w)| w == "VIEW")?;
        let start = words[at..].iter().find(|(_, w)| w == "AS")?.0;
        let head = &self.tokens[words[at].0..start];
        // A list right after the name, not `WITH (security_barrier = true)`.
        let options = head.iter().position(
            |t| matches!(&t.token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("with")),
        );
        let list = &head[..options.unwrap_or(head.len())];
        let list = list.iter().skip_while(|t| t.token != Token::LParen);
        let columns = list.filter_map(|t| match &t.token {
            Token::Word(w) => Some(w.to_ident(t.span)),
            _ => None,
        });
        // WITH CHECK OPTION and WITH NO DATA come last.
        let is = |i: usize, options: &[&str]| {
            words
                .get(i)
                .is_some_and(|(_, w)| options.contains(&w.as_str()))
        };
        let end = (at..words.len()).find(|i| {
            words[*i].0 > start
                && is(*i, &["WITH"])
                && (is(i + 1, &["CHECK"]) && is(i + 2, &["OPTION"])
                    || is(i + 1, &["CASCADED", "LOCAL"]) && is(i + 2, &["CHECK"])
                    || is(i + 1, &["NO"]) && is(i + 2, &["DATA"])
                    || is(i + 1, &["READ"]) && is(i + 2, &["ONLY"])
                    || is(i + 1, &["DATA"]) && i + 2 == words.len())
        });
        let read_only = end.is_some_and(|i| is(i + 1, &["READ"]));
        let end = end.map_or(self.tokens.len(), |i| words[i].0);
        let mut body = Chunk {
            line: self.line,
            tokens: self.tokens[start + 1..end].to_vec(),
            rules: self.rules,
        };
        if self.rules.is_sqlite() {
            body.simplify_sqlite();
        }
        if self.rules.is_mysql() {
            body.spell_out_not();
        }
        let text = body.text();
        let query = match body.parse() {
            Ok(ast::Statement::Query(query)) => Some(query),
            _ => None,
        };
        let before = |word: &str| words[..at].iter().any(|(_, w)| w == word);
        let view = View {
            text: query.as_ref().map_or(text, |q| q.to_string()),
            query,
            columns: columns.collect(),
            stored: before("MATERIALIZED"),
            separate: before("TEMPTABLE"),
            schema,
            read_only,
            defaults: BTreeSet::new(),
            redirected: BTreeSet::new(),
        };
        Some((name, view))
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
    pub fn cut_partitions(&mut self) -> Option<Partitioning> {
        let depths = self.depths();
        let words: Vec<(usize, String)> = self.words().collect();
        let at = words
            .windows(2)
            .position(|w| w[0].1 == "PARTITION" && w[1].1 == "BY" && depths[w[0].0] == 0)?;
        let start = words[at].0;
        let rest = &words[at + 2..];
        // `RANGE COLUMNS (a, b) (PARTITION p0 VALUES ..., PARTITION p1 ...)`
        let open = (start..self.tokens.len()).find(|i| self.tokens[*i].token == Token::LParen);
        let close = open.and_then(|open| {
            let closes = |i: &usize| self.tokens[*i].token == Token::RParen && depths[*i] == 1;
            (open..self.tokens.len()).find(closes)
        });
        let inside = open.zip(close).map_or(0..0, |(open, close)| open..close);
        let names = self.tokens[inside.clone()]
            .iter()
            .filter_map(|t| match &t.token {
                Token::Word(w) => Some(w.value.to_lowercase()),
                _ => None,
            });
        let listed = rest
            .iter()
            .filter(|(i, w)| w == "PARTITION" && depths[*i] == 1 && *i > inside.end);
        let number = self.tokens.iter().skip_while(
            |t| !matches!(&t.token, Token::Word(w) if w.value.eq_ignore_ascii_case("partitions")),
        );
        let number = number.skip(1).find_map(|t| match &t.token {
            Token::Number(n, _) => n.parse().ok(),
            _ => None,
        });
        let found = Partitioning {
            key: rest.iter().take(2).any(|(_, w)| w == "KEY"),
            words: names.collect(),
            count: match listed.count() {
                0 => number.unwrap_or(0),
                listed => listed,
            },
        };
        self.tokens.truncate(start);
        Some(found)
    }

    pub fn has_words(&self, wanted: &[&str]) -> bool {
        let words: Vec<String> = self.words().map(|(_, w)| w).collect();
        words.windows(wanted.len()).any(|w| w == wanted)
    }

    /// The last part of the name that follows a word, as in `VIEW shop.v`.
    pub fn name_after(&self, word: &str) -> Option<String> {
        self.path_after(word).map(|(_, name)| name)
    }

    /// The schema, if one is given, and the name.
    pub fn path_after(&self, word: &str) -> Option<(Option<String>, String)> {
        let at = self.words().find(|(_, w)| w == word)?.0;
        let mut parts: Vec<String> = vec![];
        for t in &self.tokens[at + 1..] {
            match &t.token {
                Token::Whitespace(_) if parts.is_empty() => {}
                Token::Word(w)
                    if w.quote_style.is_none()
                        && ["ONLY", "IF", "NOT", "EXISTS"]
                            .contains(&w.value.to_uppercase().as_str()) => {}
                Token::Word(w) => parts.push(w.value.to_lowercase()),
                // SQLite writes the tables behind a virtual one like this.
                Token::SingleQuotedString(s) if parts.is_empty() => parts.push(s.to_lowercase()),
                Token::Period => {}
                _ => break,
            }
        }
        let name = parts.pop()?;
        Some((parts.pop(), name))
    }

    /// Unquoted words up to the first `word`, in upper case.
    pub fn words_before(&self, word: &str) -> Vec<String> {
        self.words()
            .map(|(_, w)| w)
            .take_while(|w| w != word)
            .collect()
    }

    /// `ALTER COLUMN a SET STATISTICS 100` and the like.
    pub fn alters_storage(&self) -> bool {
        self.alters(&["ALTER", "COLUMN"])
            && (["STATISTICS", "STORAGE", "COMPRESSION"]
                .iter()
                .any(|w| self.has_words(&["SET", w]))
                || self.significant().collect::<Vec<_>>().windows(2).any(|w| {
                    matches!(w[0], Token::Word(k) if k.value.eq_ignore_ascii_case("set"))
                        && *w[1] == Token::LParen
                }))
    }

    /// The tokens without spaces and comments.
    pub fn code(&self) -> Vec<Token> {
        let tokens = self.significant().filter(|t| **t != Token::EOF);
        tokens.cloned().collect()
    }

    fn significant(&self) -> impl Iterator<Item = &Token> {
        let tokens = self.tokens.iter().map(|t| &t.token);
        tokens.filter(|t| !matches!(t, Token::Whitespace(_)))
    }

    /// Removes the tokens from `(` to its `)`, starting at `open`.
    fn cut_group(&mut self, open: usize) {
        let mut depth = 0;
        let mut end = open;
        for (i, t) in self.tokens.iter().enumerate().skip(open) {
            match t.token {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                _ => {}
            }
            end = i;
            if depth == 0 {
                break;
            }
        }
        self.tokens.drain(open..=end);
    }

    /// Index of the next token that is no space, if it opens a group.
    fn group_at(&self, from: usize) -> Option<usize> {
        let mut rest = self.tokens.iter().enumerate().skip(from);
        let (i, t) = rest.find(|(_, t)| !matches!(t.token, Token::Whitespace(_)))?;
        (t.token == Token::LParen).then_some(i)
    }

    /// Removes details of indexes and foreign keys that the parser does not
    /// know and that no query depends on.
    pub fn cut_definition(&mut self) {
        let index =
            self.starts_with(&["CREATE", "INDEX"]) || self.starts_with(&["CREATE", "UNIQUE"]);
        let words: Vec<(usize, String)> = self.words().collect();
        for (n, (i, word)) in words.iter().enumerate().rev() {
            let before = |k: usize| n.checked_sub(k).map(|m| words[m].1.as_str());
            if index && word == "ONLY" && before(1) == Some("ON") {
                self.tokens.remove(*i);
            }
            // `gist_trgm_ops (siglen='32')`
            let class = index && word.ends_with("_OPS");
            // `ON DELETE SET NULL (column)`
            let action = matches!(word.as_str(), "NULL" | "DEFAULT")
                && before(1) == Some("SET")
                && before(2) == Some("DELETE");
            if (class || action)
                && let Some(open) = self.group_at(i + 1)
            {
                self.cut_group(open);
            }
        }
    }

    /// Rewrites clauses of PostgreSQL that the parser does not know.
    fn simplify(&mut self) {
        let words: Vec<(usize, String)> = self.words().collect();
        for (n, (i, word)) in words.iter().enumerate().rev() {
            let next = |k: usize| words.get(n + k).map(|w| w.1.as_str());
            // FOR NO KEY UPDATE and FOR KEY SHARE lock less, which is not modelled.
            if word == "FOR" && next(1) == Some("NO") && next(2) == Some("KEY") && next(3).is_some()
            {
                self.tokens.drain(words[n + 1].0..words[n + 3].0);
            } else if word == "FOR" && next(1) == Some("KEY") && next(2) == Some("SHARE") {
                self.tokens.drain(words[n + 1].0..words[n + 2].0);
            }
            // ON CONFLICT (lower(email)): only columns can be parsed.
            if word == "CONFLICT"
                && let Some(open) = self.group_at(i + 1)
            {
                let mut depth = 0;
                let mut nested = false;
                for t in &self.tokens[open..] {
                    match t.token {
                        Token::LParen => depth += 1,
                        Token::RParen => depth -= 1,
                        _ => {}
                    }
                    nested |= depth > 1;
                    if depth == 0 {
                        break;
                    }
                }
                if nested {
                    let at = self.tokens[open].span;
                    self.cut_group(open);
                    let word = Token::make_word(EXPRESSION, None);
                    let group = [Token::LParen, word, Token::RParen];
                    let group = group.map(|token| TokenWithSpan { token, span: at });
                    self.tokens.splice(open..open, group);
                }
            }
        }
    }

    /// Removes parts of a window function that the parser does not know and
    /// that change nothing about the rows it reads.
    fn simplify_windows(&mut self) {
        let words: Vec<(usize, String)> = self.words().collect();
        let has = |n: usize, text: &[&str]| {
            let found = words.iter().skip(n).map(|(_, w)| w.as_str());
            found.take(text.len()).eq(text.iter().copied())
        };
        let mut cut = vec![];
        for (n, (i, _)) in words.iter().enumerate() {
            let before = self.tokens[..*i].iter().rev();
            let mut before = before.filter(|t| !matches!(t.token, Token::Whitespace(_)));
            let before = before.next().map(|t| t.token.to_string().to_uppercase());
            let before = before.unwrap_or_default();
            let excluded: [&[&str]; 4] = [
                &["EXCLUDE", "CURRENT", "ROW"],
                &["EXCLUDE", "GROUP"],
                &["EXCLUDE", "TIES"],
                &["EXCLUDE", "NO", "OTHERS"],
            ];
            let frame = ["ROW", "PRECEDING", "FOLLOWING"].contains(&before.as_str());
            let after_call =
                before == ")" || (before == "FIRST" && has(n.wrapping_sub(2), &["FROM", "FIRST"]));
            let options: [&[&str]; 2] = [&["FROM", "FIRST"], &["RESPECT", "NULLS"]];
            let excluded = excluded.iter().filter(|e| frame && has(n, e));
            let options = options.iter().filter(|o| {
                let over =
                    has(n + o.len(), &["OVER"]) || has(n + o.len(), &["RESPECT", "NULLS", "OVER"]);
                after_call && over && self.rules.is_mysql() && has(n, o)
            });
            for text in excluded.chain(options) {
                cut.push(*i..=words[n + text.len() - 1].0);
            }
        }
        for range in cut.into_iter().rev() {
            self.tokens.drain(range);
        }
    }

    /// Columns that SEARCH and CYCLE clauses of PostgreSQL add to a CTE.
    pub fn added_columns(&self) -> Vec<String> {
        if !self.rules.is_postgres() {
            return vec![];
        }
        let words = self.words().map(|(i, _)| i);
        words
            .filter_map(|i| self.walk_order(i))
            .flat_map(|(names, _)| names)
            .collect()
    }

    /// If a SEARCH or CYCLE clause starts here, the columns that it adds and
    /// its last token.
    fn walk_order(&self, at: usize) -> Option<(Vec<String>, usize)> {
        let is = |t: &Token, text: &str| matches!(t, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(text));
        let first = &self.tokens[at].token;
        let (search, cycle) = (is(first, "search"), is(first, "cycle"));
        if !(search || cycle) || !matches!(self.beside(at, true), Some((_, Token::RParen))) {
            return None;
        }
        // Before the names there are only words, values and commas.
        let find = |from: usize, text: &str| {
            let mut i = from;
            loop {
                let (next, token) = self.beside(i, false)?;
                match token {
                    t if is(t, text) => return Some(next),
                    Token::Word(_)
                    | Token::Comma
                    | Token::Number(..)
                    | Token::SingleQuotedString(_) => {
                        i = next;
                    }
                    _ => return None,
                }
            }
        };
        let name = |at: usize| match self.beside(at, false) {
            Some((i, Token::Word(w))) => Some((i, w.value.to_lowercase())),
            _ => None,
        };
        let (end, set) = name(find(at, "set")?)?;
        if search {
            return Some((vec![set], end));
        }
        let (end, path) = name(find(end, "using")?)?;
        Some((vec![set, path], end))
    }

    /// Token at the end of the group that opens at `open`.
    fn end_of(&self, open: usize) -> usize {
        let mut depth = 0;
        for (i, t) in self.tokens.iter().enumerate().skip(open) {
            match t.token {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                return i;
            }
        }
        self.tokens.len() - 1
    }

    /// The token before or after one, leaving out space.
    fn beside(&self, at: usize, back: bool) -> Option<(usize, &Token)> {
        let solid = |i: &usize| !matches!(self.tokens[*i].token, Token::Whitespace(_));
        let found = if back {
            (0..at).rev().find(solid)
        } else {
            (at + 1..self.tokens.len()).find(solid)
        };
        found.map(|i| (i, &self.tokens[i].token))
    }

    /// Rewrites or removes what the parser does not know in statements, where
    /// that changes nothing about how rows are read.
    fn simplify_query(&mut self) {
        let (mysql, postgres) = (self.rules.is_mysql(), self.rules.is_postgres());
        let (sqlserver, sqlite) = (self.rules.is_sqlserver(), self.rules.is_sqlite());
        let oracle = self.rules.is_oracle();
        let word = |text: &str| Token::make_word(text, None);
        let space = || Token::Whitespace(Whitespace::Space);
        if mysql {
            self.spell_out_not();
        }
        // TABLE t is SELECT * FROM t, also as the source of an INSERT.
        let first = self.words().next().map(|(_, w)| w).unwrap_or_default();
        let depths = self.depths();
        let table = self.words().find(|(i, w)| w == "TABLE" && depths[*i] == 0);
        let table = table.filter(|(i, _)| {
            let last = self.beside(*i, true).map(|(_, t)| t);
            first == "TABLE" || (first == "INSERT" && !matches!(last, Some(Token::Word(w)) if w.value.eq_ignore_ascii_case("into")))
        });
        if let Some((at, _)) = table.filter(|_| mysql || postgres) {
            let span = self.tokens[at].span;
            let new = [
                word("SELECT"),
                space(),
                Token::Mul,
                space(),
                word("FROM"),
                space(),
            ];
            let new = new.map(|token| TokenWithSpan { token, span });
            self.tokens.splice(at..=at, new);
        }
        // `a ^= b` is another way to write `a <> b`.
        if oracle {
            for i in (1..self.tokens.len()).rev() {
                if self.tokens[i].token == Token::Eq && self.tokens[i - 1].token == Token::Caret {
                    self.tokens[i - 1].token = Token::Neq;
                    self.tokens.remove(i);
                }
            }
        }
        // UPDATE t, c SET ... joins them.
        if mysql && self.starts_with(&["UPDATE"]) {
            let depths = self.depths();
            let set = self.words().find(|(i, w)| w == "SET" && depths[*i] == 0);
            for i in (0..set.map_or(0, |(i, _)| i)).rev() {
                if self.tokens[i].token == Token::Comma && depths[i] == 0 {
                    let span = self.tokens[i].span;
                    let new = [space(), word("CROSS"), space(), word("JOIN"), space()];
                    let new = new.map(|token| TokenWithSpan { token, span });
                    self.tokens.splice(i..=i, new);
                }
            }
        }
        let words: Vec<(usize, String)> = self.words().collect();
        let deleting = words.first().is_some_and(|w| w.1 == "DELETE");
        for (n, (i, text)) in words.iter().enumerate().rev() {
            let i = *i;
            let has = |k: usize, wanted: &[&str]| {
                let found = words.iter().skip(n + k).map(|(_, w)| w.as_str());
                found.take(wanted.len()).eq(wanted.iter().copied())
            };
            let before = n.checked_sub(1).map_or("", |m| words[m].1.as_str());
            let end = |k: usize| words[n + k].0;
            // `x.mod` is a column, whatever it is called.
            if matches!(self.beside(i, true), Some((_, Token::Period))) {
                continue;
            }
            let group = self.group_at(i + 1);
            match text.as_str() {
                "LOCK" if mysql && has(1, &["IN", "SHARE", "MODE"]) => {
                    self.tokens.drain(i..=end(3));
                }
                // CAST(s AS CHAR CHARSET utf8mb4)
                "CHARSET" if mysql && before == "CHAR" && words.len() > n + 1 => {
                    self.tokens.drain(i..=end(1));
                }
                "CHARACTER"
                    if mysql && before == "CHAR" && has(1, &["SET"]) && words.len() > n + 2 =>
                {
                    self.tokens.drain(i..=end(2));
                }
                "CHAR" if mysql && group.is_some() => {
                    let last = self.end_of(group.expect("just checked"));
                    let using = words[n..].iter().find(|(at, w)| w == "USING" && *at < last);
                    if let Some((at, _)) = using {
                        self.tokens.drain(*at..last);
                    }
                }
                // The function INTERVAL(a, 1, 10), not a span of time.
                "INTERVAL" if mysql && group.is_some() => {
                    let open = group.expect("just checked");
                    let mut depth = 0;
                    let several = self.tokens[open..=self.end_of(open)].iter().any(|t| {
                        match t.token {
                            Token::LParen => depth += 1,
                            Token::RParen => depth -= 1,
                            _ => {}
                        }
                        depth == 1 && t.token == Token::Comma
                    });
                    if several {
                        self.tokens[i].token = word("interval_index");
                    }
                }
                "MOD" if mysql && group.is_none() => self.tokens[i].token = Token::Mod,
                "ROWS" if mysql && has(1, &["EXAMINED"]) => {
                    if let Some((last, _)) = self.beside(end(1), false) {
                        self.tokens.drain(i..=last);
                    }
                }
                "FOR" if mysql && has(1, &["SYSTEM_TIME", "ALL"]) => {
                    self.tokens.drain(i..=end(2));
                }
                "FOR" if mysql && has(1, &["SYSTEM_TIME", "AS", "OF"]) => {
                    let at = if has(4, &["TIMESTAMP"]) {
                        end(4)
                    } else {
                        end(3)
                    };
                    if let Some((mut last, _)) = self.beside(at, false) {
                        if let Some(open) = self.group_at(last + 1) {
                            last = self.end_of(open);
                        }
                        self.tokens.drain(i..=last);
                    }
                }
                "NEXT"
                    if (mysql || sqlserver) && has(1, &["VALUE", "FOR"]) && words.len() > n + 3 =>
                {
                    self.tokens.drain(i + 1..=end(3));
                    self.tokens[i].token = word("NULL");
                }
                "SYMMETRIC" if postgres && before == "BETWEEN" => {
                    self.tokens.remove(i);
                }
                "SEARCH" | "CYCLE" if postgres => {
                    if let Some((_, last)) = self.walk_order(i) {
                        self.tokens.drain(i..=last);
                    }
                }
                // FROM t (nolock), without the WITH that newer code writes.
                "NOLOCK" | "READPAST" | "UPDLOCK" | "HOLDLOCK" | "ROWLOCK" | "TABLOCK"
                | "READUNCOMMITTED"
                    if sqlserver =>
                {
                    if let Some((open, Token::LParen)) = self.beside(i, true)
                        && before != "WITH"
                        && let Some((_, Token::Word(_))) = self.beside(open, true)
                    {
                        let span = self.tokens[i].span;
                        let new = [space(), word("WITH"), space()];
                        let new = new.map(|token| TokenWithSpan { token, span });
                        self.tokens.splice(open..open, new);
                    }
                }
                "TOP" if sqlserver && ["UPDATE", "DELETE"].contains(&before) => {
                    if let Some(open) = group {
                        let mut last = self.end_of(open);
                        if let Some((at, Token::Word(w))) = self.beside(last, false)
                            && w.value.eq_ignore_ascii_case("percent")
                        {
                            last = at;
                        }
                        self.tokens.drain(i..=last);
                    }
                }
                // DELETE x OUTPUT deleted.id FROM t x
                "OUTPUT" if sqlserver && deleting => {
                    let depths = self.depths();
                    let from = |w: &&(usize, String)| w.1 == "FROM" && depths[w.0] == 0;
                    let earlier = words[..n].iter().any(|w| from(&w));
                    if let (false, Some(next)) = (earlier, words[n..].iter().find(from)) {
                        self.tokens.drain(i..next.0);
                    }
                }
                "HASH" | "LOOP" | "MERGE" | "REMOTE"
                    if sqlserver
                        && has(1, &["JOIN"])
                        && ["INNER", "LEFT", "RIGHT", "FULL", "OUTER"].contains(&before) =>
                {
                    self.tokens.remove(i);
                }
                // GROUP BY a WITH ROLLUP is GROUP BY ROLLUP (a).
                "WITH" if sqlserver && (has(1, &["ROLLUP"]) || has(1, &["CUBE"])) => {
                    let by = words[..n].windows(2).rev();
                    let mut by = by.filter(|w| w[0].1 == "GROUP" && w[1].1 == "BY");
                    if let Some(at) = by.next().map(|w| w[1].0) {
                        let span = self.tokens[i].span;
                        let name = words[n + 1].1.clone();
                        self.tokens.splice(
                            i..=end(1),
                            [TokenWithSpan {
                                token: Token::RParen,
                                span,
                            }],
                        );
                        let new = [space(), word(&name), Token::LParen];
                        let new = new.map(|token| TokenWithSpan { token, span });
                        self.tokens.splice(at + 1..at + 1, new);
                    }
                }
                "GROUPING" if sqlserver && has(1, &["SETS"]) => {
                    let open = self.group_at(end(1) + 1);
                    if let Some(open) = open {
                        let last = self.end_of(open);
                        for j in (open + 1..last).rev() {
                            // The grand total, which no function takes.
                            let closes = matches!(self.beside(j, false), Some((_, Token::RParen)));
                            if self.tokens[j].token == Token::LParen && closes {
                                let to = self.beside(j, false).expect("just seen").0;
                                let span = self.tokens[j].span;
                                let null = TokenWithSpan {
                                    token: word("NULL"),
                                    span,
                                };
                                self.tokens.splice(j..=to, [null]);
                            }
                        }
                        self.tokens.drain(i + 1..=end(1));
                        self.tokens[i].token = word(GROUPING_SETS);
                    }
                }
                // TRANSLATE(:1 USING NCHAR_CS), which Django wraps text in.
                "TRANSLATE" if oracle && group.is_some() => {
                    let open = group.expect("just checked");
                    let last = self.end_of(open);
                    let using = words[n..].iter().find(|(at, w)| w == "USING" && *at < last);
                    if let Some((at, _)) = using {
                        self.tokens.drain(*at..=last);
                        self.tokens.drain(i..=open);
                    }
                }
                // a = ANY (1, 2) is a IN (1, 2).
                "ANY" | "SOME" if oracle && !has(1, &["SELECT"]) && !has(1, &["WITH"]) => {
                    if let (Some(_), Some((equal, Token::Eq))) = (group, self.beside(i, true)) {
                        self.tokens[equal].token = space();
                        self.tokens[i].token = word("IN");
                    }
                }
                // SELECT PRIOR name ... CONNECT BY
                "PRIOR" if oracle && !words[..n].iter().any(|w| w.1 == "CONNECT") => {
                    self.tokens.remove(i);
                }
                // FROM t AS OF TIMESTAMP ...
                "AS" if oracle && (has(1, &["OF", "TIMESTAMP"]) || has(1, &["OF", "SCN"])) => {
                    let ends = [
                        "WHERE", "JOIN", "LEFT", "RIGHT", "INNER", "FULL", "CROSS", "GROUP",
                        "ORDER", "FETCH",
                    ];
                    let next = words[n + 3..].iter().find(|w| ends.contains(&w.1.as_str()));
                    let mut last = next.map_or(self.tokens.len(), |w| w.0);
                    let mut depth = 0;
                    for (at, t) in self.tokens.iter().enumerate().take(last).skip(i) {
                        match t.token {
                            Token::LParen => depth += 1,
                            Token::RParen => depth -= 1,
                            _ => {}
                        }
                        if depth < 0 {
                            last = at;
                            break;
                        }
                    }
                    let span = self.tokens[i].span;
                    self.tokens.splice(
                        i..last,
                        [TokenWithSpan {
                            token: space(),
                            span,
                        }],
                    );
                }
                // FOR UPDATE WAIT 5
                "WAIT" if oracle => {
                    if let Some((last, Token::Number(..))) = self.beside(i, false) {
                        self.tokens.drain(i..=last);
                    }
                }
                // RETURNING id INTO :1
                "INTO"
                    if oracle
                        && words[..n]
                            .iter()
                            .any(|w| w.1 == "RETURNING" || w.1 == "RETURN") =>
                {
                    self.tokens.truncate(i);
                }
                // MAX(a) KEEP (DENSE_RANK FIRST ORDER BY b)
                "KEEP" if oracle && has(1, &["DENSE_RANK"]) => {
                    if let Some(open) = group {
                        let last = self.end_of(open);
                        self.tokens.drain(i..=last);
                    }
                }
                "UNIQUE" if oracle && before == "SELECT" => self.tokens[i].token = word("DISTINCT"),
                // DELETE t WHERE ...
                "DELETE" if oracle && n == 0 && !has(1, &["FROM"]) => {
                    let span = self.tokens[i].span;
                    let new = [space(), word("FROM")];
                    let new = new.map(|token| TokenWithSpan { token, span });
                    self.tokens.splice(i + 1..i + 1, new);
                }
                "MATERIALIZED" if sqlite && ["AS", "NOT"].contains(&before) && group.is_some() => {
                    let from = if before == "NOT" { words[n - 1].0 } else { i };
                    self.tokens.drain(from..=i);
                }
                _ => {}
            }
        }
    }

    /// MariaDB dumps `NOT EXISTS (...)` as `!exists(...)`.
    fn spell_out_not(&mut self) {
        let ends = [
            "and", "or", "xor", "from", "where", "group", "having", "order", "limit", "union",
            "then", "else", "end", "when", "as", "for", "on", "join", "left", "right", "inner",
        ];
        // Inserted at once, since a long statement can have thousands.
        let mut added: BTreeMap<usize, Vec<Token>> = BTreeMap::new();
        for i in 0..self.tokens.len() {
            if self.tokens[i].token != Token::ExclamationMark {
                continue;
            }
            // Up to the end of a group, a column or a call.
            let mut last = i;
            while let Some((at, token)) = self.beside(last, false) {
                let first = last == i;
                match token {
                    Token::LParen if first => {
                        last = self.end_of(at);
                        break;
                    }
                    Token::LParen => last = self.end_of(at),
                    Token::Word(_) | Token::Number(..) | Token::Placeholder(_) if first => {
                        last = at
                    }
                    Token::Period => match self.beside(at, false) {
                        Some((next, _)) => last = next,
                        None => break,
                    },
                    _ => break,
                }
            }
            if last == i {
                continue;
            }
            // `!a = b` compares `!a`, unlike NOT.
            let plain = match self.beside(last, false) {
                None | Some((_, Token::Comma | Token::RParen | Token::EOF)) => true,
                Some((_, Token::Word(w))) => ends.contains(&w.value.to_lowercase().as_str()),
                _ => false,
            };
            if plain {
                self.tokens[i].token = Token::make_word("NOT", None);
                let space = Token::Whitespace(Whitespace::Space);
                added.entry(i + 1).or_default().push(space);
            } else {
                self.tokens[i].token = Token::make_word(NEGATED, None);
                added.entry(i + 1).or_default().push(Token::LParen);
                added.entry(last + 1).or_default().insert(0, Token::RParen);
            }
        }
        if added.is_empty() {
            return;
        }
        let old = std::mem::take(&mut self.tokens);
        let end = old.len();
        for (i, t) in old.into_iter().enumerate() {
            let span = t.span;
            let new = added.remove(&i).into_iter().flatten();
            self.tokens
                .extend(new.map(|token| TokenWithSpan { token, span }));
            self.tokens.push(t);
        }
        if let (Some(new), Some(last)) = (added.remove(&end), self.tokens.last()) {
            let span = last.span;
            self.tokens
                .extend(new.into_iter().map(|token| TokenWithSpan { token, span }));
        }
    }

    /// Rewrites parts of a SQLite schema that the parser does not know.
    pub fn simplify_sqlite(&mut self) {
        let words: Vec<(usize, String)> = self.words().collect();
        for (n, (i, word)) in words.iter().enumerate().rev() {
            let next = |k: usize| words.get(n + k).map(|w| w.1.as_str());
            let end = |k: usize| words[n + k].0;
            let put = |tokens: &mut Vec<TokenWithSpan>, to: usize, text: &[&str]| {
                let span = tokens[*i].span;
                let new = text.iter().flat_map(|t| {
                    [
                        Token::make_word(t, None),
                        Token::Whitespace(Whitespace::Space),
                    ]
                });
                let new: Vec<_> = new.map(|token| TokenWithSpan { token, span }).collect();
                tokens.splice(*i..=to, new);
            };
            match word.as_str() {
                // What to do with duplicates.
                "ON" if next(1) == Some("CONFLICT") && next(2).is_some() => {
                    self.tokens.drain(*i..=end(2));
                }
                "UNSIGNED" if next(1) == Some("BIG") && next(2) == Some("INT") => {
                    put(&mut self.tokens, end(2), &["BIGINT"]);
                }
                "LONG" if next(1) == Some("VARCHAR") => put(&mut self.tokens, end(1), &["TEXT"]),
                "VARYING" if next(1) == Some("CHARACTER") => {
                    put(&mut self.tokens, end(1), &["VARCHAR"]);
                }
                "ISNULL" => put(&mut self.tokens, *i, &["IS", "NULL"]),
                "NOTNULL" => put(&mut self.tokens, *i, &["IS", "NOT", "NULL"]),
                _ => {}
            }
        }
    }

    /// Rewrites clauses of T-SQL that the parser does not know.
    fn simplify_t_sql(&mut self) {
        // The driver of Java asks for the new key without a semicolon in between.
        let words: Vec<(usize, String)> = self.words().collect();
        let key = words
            .windows(2)
            .skip(1)
            .find(|w| w[0].1 == "SELECT" && w[1].1 == "SCOPE_IDENTITY");
        if let Some(at) = key.map(|w| w[0].0) {
            self.tokens.truncate(at);
        }
        let depths = self.depths();
        let words: Vec<(usize, String)> = self.words().collect();
        for (n, (i, word)) in words.iter().enumerate().rev() {
            // FETCH NEXT @p1 ROWS ONLY takes only a value that looks like one.
            let paging = n
                .checked_sub(1)
                .is_some_and(|m| ["NEXT", "FIRST"].contains(&words[m].1.as_str()));
            if word.starts_with('@') && paging {
                self.tokens[*i].token = Token::Placeholder(word.to_lowercase());
            }
            // OPTION (RECOMPILE) and other hints for the planner.
            if word == "OPTION"
                && depths[*i] == 0
                && let Some(open) = self.group_at(i + 1)
            {
                self.cut_group(open);
                self.tokens.remove(*i);
            }
        }
        // DELETE FROM p FROM orders p JOIN ... names the target twice.
        let words: Vec<(usize, String)> = self.words().collect();
        let froms: Vec<usize> = words
            .iter()
            .filter(|(i, w)| w == "FROM" && depths[*i] == 0)
            .map(|w| w.0)
            .collect();
        if let ([first, second, ..], true) = (froms.as_slice(), self.starts_with(&["DELETE"])) {
            let between = &self.tokens[first + 1..*second];
            let name = |t: &TokenWithSpan| {
                matches!(
                    t.token,
                    Token::Word(_) | Token::Period | Token::Whitespace(_)
                )
            };
            if between.iter().all(name) {
                self.tokens.remove(*first);
            }
        }
    }

    /// Removes the sequence options after `ADD GENERATED ... AS IDENTITY`.
    pub fn cut_identity(&mut self) {
        let words: Vec<(usize, String)> = self.words().collect();
        let end = words
            .windows(2)
            .find(|w| w[0].1 == "AS" && w[1].1 == "IDENTITY");
        let end = end.map(|w| w[1].0);
        if let Some(end) = end {
            self.tokens.truncate(end + 1);
        }
    }

    /// Removes `USING REVERSE`, which the export of Oracle puts after a key
    /// whose index has no order, and tells whether it was there.
    pub fn cut_reverse(&mut self) -> bool {
        let words: Vec<(usize, String)> = self.words().collect();
        let mut found = words
            .windows(2)
            .filter(|w| w[0].1 == "USING" && w[1].1 == "REVERSE");
        let range = found.next().map(|w| w[0].0..=w[1].0);
        range.clone().into_iter().for_each(|r| {
            self.tokens.drain(r);
        });
        range.is_some()
    }

    /// Removes `CLUSTERED` of SQL Server and tells whether it was there.
    pub fn cut_clustered(&mut self) -> bool {
        let at = self.words().find(|(_, w)| w == "CLUSTERED").map(|(i, _)| i);
        at.into_iter().for_each(|i| {
            self.tokens.remove(i);
        });
        at.is_some()
    }

    /// `CREATE TABLE s (...) ENGINE=InnoDB SEQUENCE=1`
    pub fn is_sequence(&self) -> bool {
        let depths = self.depths();
        let mut words = self
            .words()
            .filter(|(i, w)| w == "SEQUENCE" && depths[*i] == 0);
        self.starts_with(&["CREATE", "TABLE"])
            && words.any(|(i, _)| matches!(self.beside(i, false), Some((_, Token::Eq))))
    }

    /// Removes `WITH SYSTEM VERSIONING` of MariaDB from the end.
    pub fn cut_versioning(&mut self) {
        let depths = self.depths();
        let words: Vec<(usize, String)> = self.words().collect();
        let start = words.windows(3).find(|w| {
            w[0].1 == "WITH" && w[1].1 == "SYSTEM" && w[2].1 == "VERSIONING" && depths[w[0].0] == 0
        });
        if let Some(start) = start.map(|w| w[0].0) {
            self.tokens.truncate(start);
        }
    }

    /// Removes `INVISIBLE`, `IGNORED` and `VISIBLE` from index definitions and returns
    /// the names of the invisible ones, in lower case.
    pub fn cut_invisible(&mut self) -> Vec<String> {
        let depths = self.depths();
        let mut names = vec![];
        let mut cut = vec![];
        for (i, word) in self.words() {
            if depths[i] != 1 || !matches!(word.as_str(), "INVISIBLE" | "VISIBLE" | "IGNORED") {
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
            if word != "VISIBLE" {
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
    pub fn name(&self) -> Option<String> {
        let name = self.comments().find_map(|c| c.trim().strip_prefix("name:"));
        name.map(|n| n.trim().to_string())
    }

    pub fn comments(&self) -> impl Iterator<Item = &str> {
        self.tokens.iter().filter_map(|t| comment_of(&t.token))
    }

    /// From tags that a library added, or `-- from:` lines of `weir collect`.
    pub fn origins(&self) -> Vec<String> {
        let read = |c: &str| match c.trim().strip_prefix("from:") {
            Some(place) => Some(place.trim().to_string()),
            None => origin::origin(c),
        };
        self.comments().filter_map(read).collect()
    }

    /// Tells the values in the text apart from others.
    pub fn values(&self) -> u64 {
        let mut values = Values::default();
        for t in &self.tokens {
            match &t.token {
                Token::Number(text, _) => values.number(text),
                Token::SingleQuotedString(text)
                | Token::DoubleQuotedString(text)
                | Token::NationalStringLiteral(text) => values.text(text),
                _ => {}
            }
        }
        values.finish()
    }

    /// Whether it has an `IN` with more than one value.
    pub fn has_value_list(&self) -> bool {
        let tokens = self.tokens.iter().map(|t| &t.token);
        let tokens: Vec<&Token> = tokens
            .filter(|t| !matches!(t, Token::Whitespace(_)))
            .collect();
        tokens.windows(4).any(|w| {
            matches!(w[0], Token::Word(word) if word.value.eq_ignore_ascii_case("in"))
                && *w[1] == Token::LParen
                && !matches!(w[2], Token::Word(_))
                && *w[3] == Token::Comma
        })
    }

    /// From the `-- runs: 12` line that `weir collect` writes.
    pub fn runs(&self) -> Option<Runs> {
        let mut lines = self
            .comments()
            .filter_map(|c| c.trim().strip_prefix("runs:"));
        let (count, rest) = lines
            .next()
            .map(|l| l.trim().split_once(' ').unwrap_or((l.trim(), "")))?;
        Some(Runs {
            count: count.parse().ok()?,
            same: rest == "same",
        })
    }

    pub fn declared(&self) -> &str {
        let list = self
            .comments()
            .find_map(|c| c.trim().strip_prefix("params:"));
        list.unwrap_or_default()
    }

    /// Types from the `-- params: @p0 nvarchar(4000), @p1 int` line that
    /// `weir collect` writes for SQL Server.
    pub fn params(&self) -> BTreeMap<String, TypeClass> {
        let list = self.declared();
        // Commas also stand inside `decimal(10,2)`.
        let mut depth = 0;
        let parts = list.split(|c| {
            depth += i32::from(c == '(') - i32::from(c == ')');
            c == ',' && depth == 0
        });
        let class = |t: &str| {
            let wide = t.starts_with('n');
            let collation = format!("{}default", if wide { WIDE } else { "" });
            classify(t, collation)
        };
        let typed = parts.filter_map(|p| p.trim().split_once(' '));
        typed
            .map(|(name, t)| (name.to_lowercase(), class(&t.trim().to_lowercase())))
            .collect()
    }

    /// The text without comments that only carry tags.
    pub fn untagged(&self) -> String {
        let tagged = |t: &&TokenWithSpan| comment_of(&t.token).is_some_and(origin::is_tags);
        let tokens = self.tokens.iter().filter(|t| !tagged(t));
        let text: String = tokens.map(|t| spell(&t.token)).collect();
        text.trim().to_string()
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
                Token::Word(w) if matches!(w.quote_style, None | Some('`' | '[')) => {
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
                Token::SingleQuotedString(s)
                | Token::DoubleQuotedString(s)
                | Token::NationalStringLiteral(s) => {
                    // Whether a pattern starts with a wildcard decides if an index helps.
                    let joined = ["concat", "("].map(String::from);
                    let mut before = out.as_slice();
                    while let Some(rest) = before.strip_suffix(&joined) {
                        before = rest;
                    }
                    let pattern = before.last().is_some_and(|w| w == "like");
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
        without_database(out).join(" ")
    }

    /// The text without comments in front of it.
    pub fn without_heading(&self) -> String {
        let blank = |t: &&TokenWithSpan| matches!(t.token, Token::Whitespace(_));
        let tokens = self.tokens.iter().skip_while(blank);
        let text: String = tokens.map(|t| spell(&t.token)).collect();
        text.trim().to_string()
    }

    pub fn text(&self) -> String {
        self.tokens
            .iter()
            .map(|t| spell(&t.token))
            .collect::<String>()
            .trim()
            .to_string()
    }
}

/// Like `split_statements`, for a dump: a rule can hold several statements in
/// parentheses, and a function its whole body between BEGIN ATOMIC and END.
pub fn split_definitions(sql: &str, rules: &'static Rules) -> Result<Vec<Chunk>, String> {
    let mut whole: Vec<Chunk> = vec![];
    let mut open = 0;
    for chunk in split_statements(sql, rules)? {
        let places: Vec<usize> = chunk.words().map(|(i, _)| i).collect();
        let words: Vec<String> = chunk.words().map(|(_, w)| w).collect();
        // Not `END, CASE`
        let touches = |i: usize| {
            let between = &chunk.tokens[places[i - 1] + 1..places[i]];
            between
                .iter()
                .all(|t| matches!(t.token, Token::Whitespace(_)))
        };
        let continued = open > 0;
        for (i, word) in words.iter().enumerate() {
            let trigger = words.starts_with(&["CREATE".into(), "TRIGGER".into()])
                || words.starts_with(&["CREATE".into(), "TEMP".into(), "TRIGGER".into()]);
            let kinds = ["TRIGGER", "PROCEDURE", "FUNCTION", "EVENT"];
            let routine = rules.is_mysql()
                && (open > 0
                    || words[0] == "CREATE"
                        && words.iter().take(8).any(|w| kinds.contains(&w.as_str())));
            let atomic = word == "BEGIN"
                && (words.get(i + 1).is_some_and(|w| w == "ATOMIC")
                    || (rules.is_sqlite() && trigger)
                    || routine);
            // `END IF` ends no block that was counted, and `END CASE` starts none.
            let after_end = i > 0 && words[i - 1] == "END" && touches(i);
            if rules.is_mysql() && word == "CASE" && after_end {
                continue;
            }
            let other = ["IF", "LOOP", "WHILE", "REPEAT"];
            let next = words
                .get(i + 1)
                .filter(|_| i + 1 < words.len() && touches(i + 1));
            if rules.is_mysql()
                && word == "END"
                && next.is_some_and(|w| other.contains(&w.as_str()))
            {
                continue;
            }
            if atomic || (word == "CASE" && open > 0) {
                open += 1;
            } else if word == "END" && open > 0 {
                open -= 1;
            }
        }
        for t in &chunk.tokens {
            match t.token {
                Token::LParen => open += 1,
                Token::RParen => open -= 1,
                _ => {}
            }
        }
        match whole.last_mut().filter(|_| continued) {
            Some(last) => {
                // Whoever follows a procedure has to know where its statements end.
                if rules.is_mysql() {
                    last.tokens.push(TokenWithSpan::wrap(Token::SemiColon));
                }
                last.tokens.extend(chunk.tokens);
            }
            None => whole.push(chunk),
        }
    }
    Ok(whole)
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

/// Removes the database in front of table names. Some clients write it, and the
/// two sides of a comparison often have databases of different names.
fn without_database(words: Vec<String>) -> Vec<String> {
    let at = |i: usize| words.get(i).map_or("", |w| w.as_str());
    let mut names = BTreeSet::new();
    for i in 0..words.len() {
        let clause = matches!(at(i), "from" | "join" | "into" | "update");
        // Not `extract(year from o.created_at)`.
        let clause = clause && !(i >= 2 && at(i - 2) == "(");
        if clause && at(i + 2) == "." {
            names.insert(at(i + 1).to_string());
        }
        // `shop.orders.id`
        let joined = |i: usize| i < words.len() && at(i) == ".";
        if joined(i + 1) && joined(i + 3) && (i == 0 || !joined(i - 1)) {
            names.insert(at(i).to_string());
        }
    }
    let mut out = vec![];
    let mut i = 0;
    while i < words.len() {
        if names.contains(&words[i]) && at(i + 1) == "." && (i == 0 || at(i - 1) != ".") {
            i += 2;
            continue;
        }
        out.push(words[i].clone());
        i += 1;
    }
    out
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
