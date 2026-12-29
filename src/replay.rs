//! Builds the schema that a series of migrations leads to, as a script in the form
//! of a dump. Definitions are edited word by word, so that what the parser does not
//! know, such as partitions, reaches the reader of dumps unchanged. A statement that
//! could change a table and is not understood is an error: a guessed schema would
//! give wrong reports. `scripts/fuzz_replay.py` compares the result with real servers.

use crate::chunk::{
    Chunk, delimited, spell, split_definitions, without_commands, without_routines,
};
use crate::liquibase::Known;
use crate::rules::{Engine, Rules};
use crate::words::{Words, is, is_name};
use sqlparser::tokenizer::{Token, Tokenizer, Word};
use std::collections::{BTreeMap, HashSet};

mod asked;
mod blocks;
mod made;
mod views;

use asked::Variables;
use blocks::{Catch, Hidden, Procedure};
use std::cell::Cell;
use views::Reads;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Column,
    Primary,
    Unique,
    Index,
    Foreign,
    Check,
    Other,
}

/// A column, a key or a constraint of a table.
#[derive(Debug, Clone)]
struct Item {
    kind: Kind,
    /// In lower case.
    name: String,
    /// The definition without the name: `varchar(20) not null`, or `(a, b) using btree`.
    text: Vec<Token>,
    /// The table that a foreign key refers to.
    target: Option<String>,
    /// Made by MySQL for a foreign key, and gone when another index serves it.
    implied: bool,
}

#[derive(Debug, Clone)]
struct Table {
    /// The last part of the name, in lower case. A schema other than the default
    /// one stands in front of it.
    name: String,
    /// The whole name as written.
    path: Vec<Token>,
    items: Vec<Item>,
    /// What follows the columns.
    tail: Vec<Token>,
    /// The table that this one is a partition of.
    parent: Option<String>,
}

/// Something else that a script makes, such as a type.
#[derive(Debug, Clone)]
struct Other {
    /// `type`, also for a domain, `schema`, `sequence` or nothing
    kind: &'static str,
    name: String,
    sql: String,
}

/// An index that has a statement of its own.
#[derive(Debug, Clone)]
struct Index {
    name: String,
    table: String,
    unique: bool,
    /// From the method or the columns on.
    text: Vec<Token>,
}

#[derive(Clone)]
pub struct Replay {
    rules: &'static Rules,
    tables: Vec<Table>,
    indexes: Vec<Index>,
    views: Vec<(String, String)>,
    /// What each view reads.
    reads: BTreeMap<String, Reads>,
    /// Types, functions and the like, and what comes after the tables.
    before: Vec<Other>,
    after: Vec<String>,
    /// Temporary tables, which are gone in the end.
    temporary: Vec<String>,
    /// Every name that an index or a constraint has had, to know quickly that one is free.
    used: HashSet<String>,
    /// The schema or database that names without one belong to.
    current: Option<String>,
    /// Whether the constraints read now belong to one CREATE TABLE.
    creating: bool,
    /// Variables of MySQL and of the block that runs. Without a value, only a server
    /// knows it.
    variables: Variables,
    /// The texts of prepared statements.
    statements: BTreeMap<String, Option<String>>,
    /// The character set of the database, once a script changes it.
    charset: Vec<Token>,
    /// Whether the statement that runs did something under a condition that only a
    /// server can tell, and the lines of those that did.
    guessed: bool,
    procedures: BTreeMap<String, Procedure>,
    /// What to do about mistakes in the blocks that are open, the inner ones first.
    catching: Vec<Catch>,
    hidden: Vec<Hidden>,
    /// Whether an answer about the schema was only assumed.
    assumed: Cell<bool>,
    /// Tables whose columns are not known, and why. Many are dropped again.
    unknown: BTreeMap<String, String>,
    /// The line of the statement that runs.
    line: u64,
    /// Whether a script runs, and what it ran so far.
    inside: bool,
    ran: Vec<String>,
    /// How many calls are open.
    depth: usize,
    pub guesses: Vec<u64>,
}

fn word(text: &str) -> Token {
    Token::Word(Word {
        value: text.to_string(),
        quote_style: None,
        keyword: sqlparser::keywords::Keyword::NoKeyword,
    })
}

fn text(tokens: &[Token]) -> String {
    let words: Vec<String> = tokens.iter().map(spell).collect();
    words.join(" ")
}

/// Statements that leave tables, indexes and views as they are.
const IGNORED: &[&str] = &[
    "SET",
    "USE",
    "LOCK",
    "UNLOCK",
    "INSERT",
    "REPLACE",
    "UPDATE",
    "DELETE",
    "MERGE",
    "SELECT",
    "WITH",
    "BEGIN",
    "START",
    "COMMIT",
    "ROLLBACK",
    "END",
    "SAVEPOINT",
    "RELEASE",
    "GRANT",
    "REVOKE",
    "COMMENT",
    "ANALYZE",
    "OPTIMIZE",
    "VACUUM",
    "REINDEX",
    "CLUSTER",
    "REFRESH",
    "TRUNCATE",
    "CALL",
    "SHOW",
    "FLUSH",
    "COPY",
    "RESET",
    "DISCARD",
    "NOTIFY",
    "VALUES",
    "TABLE",
    "EXPLAIN",
];

/// Kinds of objects that no table depends on, for DROP and ALTER.
const OTHERS: &[&str] = &[
    "SEQUENCE",
    "FUNCTION",
    "PROCEDURE",
    "ROUTINE",
    "TRIGGER",
    "EVENT",
    "TYPE",
    "DOMAIN",
    "EXTENSION",
    "ROLE",
    "USER",
    "DATABASE",
    "POLICY",
    "RULE",
    "AGGREGATE",
    "OPERATOR",
    "CAST",
    "COLLATION",
    "DEFAULT",
    "STATISTICS",
    "PUBLICATION",
    "SUBSCRIPTION",
    "SERVER",
    "LANGUAGE",
    "TEXT",
    "SYSTEM",
    "GROUP",
    "OWNED",
    "INSTANCE",
];

/// PostgreSQL keeps 63 bytes of a name and says nothing about the rest.
fn cut_name(token: &mut Token) {
    if let Token::Word(w) = token
        && w.value.len() > 63
    {
        let end = (0..=63).rev().find(|i| w.value.is_char_boundary(*i));
        w.value.truncate(end.unwrap_or(0));
    }
}

/// How PostgreSQL calls a part of an index: `lower` for `(lower(name))`.
fn name_of_part(part: &Words) -> String {
    let mut inner = part.clone();
    while let Some(group) = inner.clone().group() {
        inner = group;
    }
    let expression = inner.left.len() != part.left.len();
    let mut rest = inner.clone();
    let name = rest.name();
    let call = rest.group().is_some();
    let whole = rest.left.is_empty() || rest.left[0] == Token::DoubleColon && !call;
    let own = name.filter(|_| !expression || whole);
    own.unwrap_or("expr".into())
}

/// A name such as `orders_user_id_idx`. The longer part gets shorter until it all fits.
fn object_name(table: &str, middle: &str, label: &str) -> String {
    let (mut first, mut second) = (table.to_string(), middle.to_string());
    let rest = label.len() + 1 + usize::from(!middle.is_empty());
    while first.len() + second.len() + rest > 63 {
        match first.len() > second.len() {
            true => first.pop(),
            false => second.pop(),
        };
    }
    match middle.is_empty() {
        true => format!("{first}_{label}"),
        false => format!("{first}_{second}_{label}"),
    }
}

/// `SELECT ... INTO name FROM ...` as `name AS SELECT ... FROM ...`
fn select_into(words: &Words) -> Option<Vec<Token>> {
    if !words.clone().eat("SELECT") {
        return None;
    }
    let at = words.position(&["INTO"])?;
    let mut rest = Words {
        left: &words.left[at + 1..],
    };
    if rest.eat_any(&["TEMPORARY", "TEMP"]) {
        return None;
    }
    rest.eat("UNLOGGED");
    rest.eat("TABLE");
    let start = rest.left;
    rest.path()?;
    let mut tokens = start[..start.len() - rest.left.len()].to_vec();
    tokens.push(word("AS"));
    tokens.extend_from_slice(&words.left[..at]);
    tokens.extend_from_slice(rest.left);
    Some(tokens)
}

/// Whether a mistake says that the statement would fail, and not that it was not understood.
pub fn is_conflict(error: &str) -> bool {
    let signs = [
        "is not known at this point",
        "is there already",
        "the script stops itself here",
        "is needed at this point",
    ];
    signs.iter().any(|s| error.contains(s))
}

impl Replay {
    pub fn new(rules: &'static Rules) -> Result<Replay, String> {
        if !rules.is_mysql() && !rules.is_postgres() {
            return Err(format!(
                "a schema from migrations is not supported for {} yet: give a dump instead",
                rules.name
            ));
        }
        Ok(Replay {
            rules,
            tables: vec![],
            indexes: vec![],
            views: vec![],
            reads: BTreeMap::new(),
            before: vec![],
            after: vec![],
            temporary: vec![],
            used: HashSet::new(),
            current: None,
            creating: false,
            variables: Variables::new(),
            statements: BTreeMap::new(),
            charset: vec![],
            guessed: false,
            procedures: BTreeMap::new(),
            catching: vec![],
            hidden: vec![],
            assumed: Cell::new(false),
            unknown: BTreeMap::new(),
            line: 0,
            inside: false,
            ran: vec![],
            depth: 0,
            guesses: vec![],
        })
    }

    /// Reads one statement. Returns what it runs if it is a script, such as a `DO` block,
    /// and whether that depends on what only a server can tell.
    pub fn follow(&mut self, sql: &str) -> Result<(Vec<String>, bool), String> {
        self.ran.clear();
        self.guesses.clear();
        self.chunks(sql, 0)?;
        Ok((std::mem::take(&mut self.ran), !self.guesses.is_empty()))
    }

    pub fn read(&mut self, sql: &str) -> Result<(), String> {
        let sql = crate::migration::without_undo(sql);
        if !self.rules.is_mysql() {
            return self.chunks(&without_commands(&sql), 0);
        }
        // The reader of dumps finds these again.
        for table in without_routines(&sql).1 {
            self.after
                .push(format!("\nDELIMITER ;;\nCREATE TRIGGER t BEFORE INSERT ON {table} FOR EACH ROW BEGIN END;;\nDELIMITER ;\n"));
        }
        for (line, part, whole) in delimited(&sql) {
            if !whole || !self.routine(&part) {
                self.chunks(&part, line as u64)?;
            }
        }
        Ok(())
    }

    /// `before` is the number of lines in front of these statements.
    fn chunks(&mut self, sql: &str, before: u64) -> Result<(), String> {
        let chunks = split_definitions(sql, self.rules)?;
        // Those that are taken back, by name
        let mut kept: Vec<(String, Replay)> = vec![];
        let undoes =
            self.rules.is_postgres() && chunks.iter().any(|c| c.starts_with(&["ROLLBACK"]));
        for chunk in chunks {
            let line = chunk.line + before;
            if undoes {
                let tokens = chunk.code();
                let mut words = Words { left: &tokens };
                if words.eat_any(&["BEGIN", "START TRANSACTION"]) {
                    kept = vec![(String::new(), self.clone())];
                } else if words.eat("SAVEPOINT") {
                    kept.push((words.name().unwrap_or_default(), self.clone()));
                } else if words.eat("ROLLBACK") {
                    words.eat_any(&["WORK", "TRANSACTION"]);
                    let to = words.eat("TO").then(|| {
                        words.eat("SAVEPOINT");
                        words.name().unwrap_or_default()
                    });
                    let to = to.unwrap_or_default();
                    if let Some((_, state)) = kept.iter().rev().find(|(n, _)| *n == to) {
                        let guesses = std::mem::take(&mut self.guesses);
                        *self = state.clone();
                        self.guesses = guesses;
                    }
                }
            }
            self.line = line;
            // What a script runs comes back here.
            let inside = self.inside;
            let before = self.ran.len();
            let done = self.statement(&chunk);
            self.inside = inside;
            done.map_err(|e| format!("line {line}: {e}"))?;
            if inside && self.ran.len() == before {
                self.ran.push(chunk.text());
            }
            if std::mem::take(&mut self.guessed) | self.assumed.take() {
                self.guesses.push(line);
            }
        }
        Ok(())
    }

    fn table(&mut self, name: &str) -> Result<&mut Table, String> {
        let table = self.tables.iter_mut().find(|t| t.name == name);
        table.ok_or(format!("table `{name}` is not known at this point"))
    }

    /// How a table is called here.
    fn key(&self, path: (Option<String>, String)) -> String {
        let (schema, name) = path;
        match schema.or(self.current.clone()) {
            Some(schema) if !self.rules.is_postgres() || schema != "public" => {
                format!("{schema}.{name}")
            }
            _ => name,
        }
    }

    /// Takes the name of a table or a view that should be there.
    fn known(&self, words: &mut Words) -> Option<String> {
        let (schema, name) = words.path()?;
        let bare = schema.is_none();
        let key = self.key((schema, name.clone()));
        let there = |k: &String| self.has(k) || self.views.iter().any(|v| v.0 == *k);
        if there(&key) {
            return Some(key);
        }
        // The database of MySQL is often left out, and a role can bring a search path.
        if (bare || self.rules.is_mysql()) && there(&name) {
            return Some(name);
        }
        if bare {
            let end = format!(".{name}");
            let names = self.tables.iter().map(|t| &t.name);
            let mut found = names
                .chain(self.views.iter().map(|v| &v.0))
                .filter(|n| n.ends_with(&end));
            if let (Some(only), None) = (found.next(), found.next()) {
                return Some(only.clone());
            }
        }
        Some(key)
    }

    /// The table that a foreign key refers to.
    fn target(&self, tokens: &[Token]) -> Option<String> {
        let at = tokens.iter().position(|t| is(t, "REFERENCES"))?;
        self.known(&mut Words {
            left: &tokens[at + 1..],
        })
    }

    /// Follows `SET search_path` and `USE`.
    fn enter(&mut self, words: &Words) {
        let mut words = words.clone();
        if words.eat("USE") {
            self.current = words.name();
            return;
        }
        words.eat("SET");
        words.eat_any(&["SESSION", "LOCAL"]);
        if !self.rules.is_postgres() || !words.eat("SEARCH_PATH") {
            return;
        }
        if !words.eat("TO") {
            words.eat_sign(&Token::Eq);
        }
        let first = words.left.iter().find_map(|t| match t {
            Token::Word(w) => Some(w.value.to_lowercase()),
            Token::SingleQuotedString(s) => Some(s.to_lowercase()),
            _ => None,
        });
        self.current = first
            .filter(|f| f != "public" && f != "default" && !f.starts_with('$') && !f.is_empty());
    }

    fn has(&self, name: &str) -> bool {
        self.tables.iter().any(|t| t.name == name)
    }

    fn statement(&mut self, chunk: &Chunk) -> Result<(), String> {
        let mut tokens = chunk.code();
        if self.rules.is_postgres() {
            tokens.iter_mut().for_each(cut_name);
        }
        let mut words = Words { left: &tokens };
        let ignored = IGNORED.iter().any(|w| words.clone().eat(w));
        let whole = chunk.text();
        if let Some(at) = whole.find("${").filter(|_| !ignored) {
            let letters = whole[at..].chars();
            let name: String = letters.take_while(|c| *c != '}' && *c != '\n').collect();
            return Err(format!(
                "the value of `{name}}}` is only known to the migration tool, so give a dump instead"
            ));
        }
        let unknown = || {
            let start: String = text(&tokens).chars().take(60).collect();
            Err(format!(
                "not understood, so the schema after it is not known: {start}"
            ))
        };
        if words.eat("DO") {
            return match self.rules.is_postgres() {
                true => self.block(&words),
                false => Ok(()),
            };
        }
        if self.rules.is_mysql() && self.prepared(&words)? {
            return Ok(());
        }
        if self.rules.is_postgres() {
            if words.eat("CALL") {
                return self.call(words);
            }
            if self.call_functions(&words)? {
                return Ok(());
            }
            if let Some(tokens) = select_into(&words) {
                return self.create_table(Words { left: &tokens }, false);
            }
            let mut made = words.clone();
            if made.eat("CREATE") {
                self.function(&made);
            }
        }
        self.enter(&words);
        if ignored {
            return Ok(());
        }
        if words.eat("CREATE") {
            return self.create(chunk, words).unwrap_or_else(unknown);
        }
        if words.eat("RENAME TABLE") {
            for mut part in words.parts() {
                let from = self.known(&mut part).ok_or("no name")?;
                part.eat("TO");
                self.rename(&from, part.left)?;
            }
            return Ok(());
        }
        if words.eat("DROP") {
            return self.drop(words).unwrap_or_else(unknown);
        }
        if words.eat("ALTER") {
            if self.rules.is_mysql() && words.clone().eat_any(&["DATABASE", "SCHEMA"]) {
                let own = ["CHARACTER", "CHARSET", "COLLATE"];
                if let Some(at) = words.position(&own) {
                    self.charset = words.left[at..].to_vec();
                }
                return Ok(());
            }
            if words.eat("INDEX") {
                words.eat("IF EXISTS");
                let (schema, old) = words.path().ok_or("no name")?;
                if words.eat("RENAME TO") {
                    let new = words.name().ok_or("no name")?;
                    let home = self.home(schema, &old);
                    self.rename_index(&home, &old, &new);
                }
                return Ok(());
            }
            let mut kind = words.clone();
            if self.rules.is_postgres()
                && kind.eat_any(&["TYPE", "DOMAIN"])
                && let Some(old) = kind.path()
            {
                let old = self.key(old);
                if kind.eat("RENAME TO")
                    && let Some(new) = kind.left.first()
                {
                    self.rename_type(&old, new);
                } else if kind.eat("SET SCHEMA")
                    && let Some(schema) = kind.name()
                {
                    self.move_type(&old, &schema);
                }
                return Ok(());
            }
            let mut view = words.clone();
            if view.eat_any(&["VIEW", "MATERIALIZED VIEW"]) {
                view.eat("IF EXISTS");
                let old = self.known(&mut view).ok_or("no name")?;
                if view.eat("RENAME TO") {
                    return self.rename_view(&old, view.left);
                }
            }
            if words.eat_any(&["VIEW", "MATERIALIZED VIEW", "SCHEMA"])
                || OTHERS.iter().any(|o| words.clone().eat(o))
            {
                // A new name for a view is the only change that counts.
                return match words.has_all("RENAME TO")
                    && !OTHERS.iter().any(|o| words.clone().eat(o))
                {
                    true => unknown(),
                    false => Ok(()),
                };
            }
            words.eat_any(&["ONLINE", "IGNORE", "FOREIGN"]);
            if !words.eat("TABLE") {
                return unknown();
            }
            let maybe = words.eat("IF EXISTS");
            words.eat("ONLY");
            let name = self.known(&mut words).ok_or("no name")?;
            words.eat_sign(&Token::Mul);
            if self.temporary.contains(&name) || maybe && !self.has(&name) {
                return Ok(());
            }
            if self.views.iter().any(|v| v.0 == name) {
                return Ok(());
            }
            return self.alter(&name, &words);
        }
        unknown()
    }

    /// `None` if this kind of object is not known.
    fn create(&mut self, chunk: &Chunk, mut words: Words) -> Option<Result<(), String>> {
        if chunk.is_create_view() {
            let name = self.key(chunk.path_after("VIEW")?);
            let replaces = words.has_all("OR REPLACE");
            if self.views.iter().any(|v| v.0 == name) && !replaces {
                return Some(match words.has_all("IF NOT EXISTS") {
                    true => Ok(()),
                    false => Err(format!("view `{name}` is there already")),
                });
            }
            let sql = chunk.text();
            if self.rules.is_postgres() {
                let reads = self.read_view(&sql);
                self.reads.insert(name.clone(), reads);
            }
            self.views.retain(|v| v.0 != name);
            self.views.push((name, sql));
            return Some(Ok(()));
        }
        words.eat("OR REPLACE");
        let mut index = words.clone();
        let temporary =
            words.eat_any(&["TEMPORARY", "TEMP", "LOCAL TEMPORARY", "GLOBAL TEMPORARY"]);
        words.eat("UNLOGGED");
        if words.eat("TABLE") {
            return Some(self.create_table(words, temporary));
        }
        let unique = index.eat("UNIQUE");
        let special = ["FULLTEXT", "SPATIAL"].into_iter().find(|w| index.eat(w));
        if index.eat("INDEX") {
            return Some(self.create_index(index, unique, special));
        }
        let trigger = words.has("TRIGGER") || words.clone().eat("RULE");
        let known = OTHERS.iter().any(|o| words.has(o)) || words.clone().eat("SCHEMA");
        if !known {
            return None;
        }
        // MySQL has no use for the rest.
        if self.rules.is_postgres() {
            match trigger {
                true => self.after.push(chunk.text()),
                false => return Some(self.create_other(chunk, words)),
            }
        }
        Some(Ok(()))
    }

    fn create_other(&mut self, chunk: &Chunk, mut words: Words) -> Result<(), String> {
        let kinds = [
            ("TYPE", "type"),
            ("DOMAIN", "type"),
            ("SCHEMA", "schema"),
            ("SEQUENCE", "sequence"),
        ];
        let kind = kinds.iter().find(|(w, _)| words.eat(w)).map_or("", |k| k.1);
        let maybe = words.eat("IF NOT EXISTS");
        let name = match kind {
            "" => String::new(),
            "schema" => words.name().unwrap_or_default(),
            _ => words.path().map_or(String::new(), |p| self.key(p)),
        };
        if !kind.is_empty() && self.other(kind, &name) {
            return match maybe {
                true => Ok(()),
                false => Err(format!("{kind} `{name}` is there already")),
            };
        }
        self.before.push(Other {
            kind,
            name,
            sql: chunk.text(),
        });
        Ok(())
    }

    fn other(&self, kind: &str, name: &str) -> bool {
        self.before.iter().any(|b| b.kind == kind && b.name == name)
    }

    fn create_table(&mut self, mut words: Words, temporary: bool) -> Result<(), String> {
        let maybe = words.eat("IF NOT EXISTS");
        let start = words.left;
        let (schema, last) = words.path().ok_or("no name")?;
        let bare = schema.is_none();
        let name = self.key((schema, last));
        let mut path = start[..start.len() - words.left.len()].to_vec();
        if bare && let Some(schema) = &self.current {
            path.splice(0..0, [self.quoted(schema), Token::Period]);
        }
        if temporary {
            self.temporary.push(name);
            return Ok(());
        }
        if self.has(&name) {
            return match maybe {
                true => Ok(()),
                false => Err(format!("table `{name}` is there already")),
            };
        }
        let mut table = Table {
            name: name.clone(),
            path,
            items: vec![],
            tail: vec![],
            parent: None,
        };
        let mut like = words.clone();
        let inside = like.group();
        let copied = match &inside {
            Some(group) if self.rules.is_mysql() => group.clone().eat("LIKE").then_some(group.left),
            _ => words.clone().eat("LIKE").then_some(words.left),
        };
        if let Some(left) = copied {
            let mut from = Words { left };
            from.eat("LIKE");
            let from = self.known(&mut from).ok_or("no name")?;
            let from = self.table(&from)?.clone();
            // Foreign keys stay behind, but not the indexes made for them, which
            // still give way to others.
            table.items = from
                .items
                .into_iter()
                .filter(|i| i.kind != Kind::Foreign)
                .collect();
            table.tail = from.tail;
            self.tables.push(table);
            return Ok(());
        }
        if words.eat("PARTITION OF") {
            return self.partition(table, words);
        }
        let after_name = words.clone();
        let inside = words.group();
        let query = ["SELECT", "AS"].iter().any(|w| words.has(w));
        let Some(inside) = inside.filter(|_| !query) else {
            if let Some(columns) = self.made_by(&after_name) {
                table.items = columns;
                self.tables.push(table);
                return Ok(());
            }
            let why = format!(
                "line {}: the columns of `{name}` are not known, since a query makes them",
                self.line
            );
            self.unknown.insert(name, why);
            self.tables.push(table);
            return Ok(());
        };
        table.tail = words.left.to_vec();
        let own = ["CHARSET", "CHARACTER SET", "COLLATE"];
        if !own.iter().any(|w| words.has_all(w)) {
            table.tail.extend(self.charset.iter().cloned());
        }
        self.tables.push(table);
        let parts = inside.parts();
        self.creating = true;
        let done = self.fill(&name, &parts);
        self.creating = false;
        done?;
        self.imply_indexes(&name, &[]);
        Ok(())
    }

    /// Reads what stands between the parentheses of CREATE TABLE.
    fn fill(&mut self, name: &str, parts: &[Words]) -> Result<(), String> {
        let postgres = self.rules.is_postgres();
        // A key can stand in front of its columns.
        let mut copied = vec![];
        for part in parts.iter().filter(|p| !is_constraint(p, postgres)) {
            let mut like = part.clone();
            match self.rules.is_postgres() && like.eat("LIKE") {
                true => copied.push(self.copy_columns(name, like)?),
                false => self.add_column(name, part.clone())?,
            }
        }
        for part in parts.iter().filter(|p| is_constraint(p, postgres)) {
            self.add_constraint(name, part.clone())?;
        }
        for (from, options) in copied {
            self.copy_keys(name, &from, &options)?;
        }
        // A table can refer to itself before its primary key is written.
        self.creating = false;
        let keys = self.table(name)?.items.clone();
        for (i, mut item) in keys.into_iter().enumerate() {
            if item.kind == Kind::Foreign {
                self.complete_reference(name, &mut item)?;
                self.table(name)?.items[i] = item;
            }
        }
        Ok(())
    }

    /// `LIKE x` of PostgreSQL takes the columns. Returns where from, and what comes along.
    fn copy_columns(
        &mut self,
        name: &str,
        mut words: Words,
    ) -> Result<(String, Vec<String>), String> {
        let from = self.known(&mut words).ok_or("no name")?;
        if let Some(why) = self.unknown.get(&from) {
            return Err(why.clone());
        }
        let mut options: Vec<String> = vec![];
        loop {
            if words.eat("INCLUDING") {
                options.extend(words.name());
            } else if words.eat("EXCLUDING") {
                let not = words.name();
                if options.iter().any(|o| o == "all") {
                    let all = [
                        "defaults",
                        "constraints",
                        "indexes",
                        "generated",
                        "identity",
                    ];
                    options = all.map(String::from).to_vec();
                }
                options.retain(|o| Some(o) != not.as_ref());
            } else {
                break;
            }
        }
        let with = |o: &str| options.iter().any(|w| w == o || w == "all");
        let columns = self.table(&from)?.items.iter();
        let mut columns: Vec<Item> = columns
            .filter(|i| i.kind == Kind::Column)
            .cloned()
            .collect();
        if !with("defaults") {
            columns.iter_mut().for_each(|c| cut_default(&mut c.text));
        }
        self.table(name)?.items.extend(columns);
        Ok((from, options))
    }

    /// The keys and indexes that LIKE takes along get new names.
    fn copy_keys(&mut self, name: &str, from: &str, options: &[String]) -> Result<(), String> {
        let with = |o: &str| options.iter().any(|w| w == o || w == "all");
        for mut item in self.table(from)?.items.clone() {
            match item.kind {
                Kind::Primary | Kind::Unique if with("indexes") => item.name = String::new(),
                Kind::Check if with("constraints") => {}
                _ => continue,
            }
            self.push(name, item)?;
        }
        let indexes = self.indexes.iter().filter(|i| i.table == from);
        for index in indexes.cloned().collect::<Vec<_>>() {
            if with("indexes") {
                let own = self.index_name(name, &index.text);
                self.add_index(Index {
                    name: own,
                    table: name.to_string(),
                    ..index
                });
            }
        }
        Ok(())
    }

    /// A partition has what its parent has.
    fn partition(&mut self, mut table: Table, mut words: Words) -> Result<(), String> {
        let parent = self.known(&mut words).ok_or("no name")?;
        let from = self.table(&parent)?.clone();
        let at = words.position(&["PARTITION"]);
        table.tail = at.map_or(vec![], |i| words.left[i..].to_vec());
        let name = table.name.clone();
        table.parent = Some(parent.clone());
        let (columns, others): (Vec<Item>, Vec<Item>) =
            from.items.into_iter().partition(|i| i.kind == Kind::Column);
        table.items = columns;
        self.tables.push(table);
        for mut item in others {
            item.name = String::new();
            self.push(&name, item)?;
        }
        let indexes: Vec<Index> = self
            .indexes
            .iter()
            .filter(|i| i.table == parent)
            .cloned()
            .collect();
        for index in indexes {
            let name = self.index_name(&name, &index.text);
            self.add_index(Index {
                name,
                table: self.tables.last().expect("just added").name.clone(),
                ..index
            });
        }
        Ok(())
    }

    /// Whether the type of a column is this one.
    fn has_type(&self, item: &Item, name: &str) -> bool {
        let Some((schema, last)) = (Words { left: &item.text }).path() else {
            return false;
        };
        let known = match &schema {
            Some(schema) if schema != "public" => format!("{schema}.{last}"),
            _ => last.clone(),
        };
        let here = self.current.as_deref() == Some(schema_part(name));
        item.kind == Kind::Column
            && (known == name || schema.is_none() && here && last == last_part(name))
    }

    /// Changes the name of a type in the columns that have it.
    fn change_type(&mut self, name: &str, change: impl Fn(&mut Vec<Token>, usize)) {
        for i in 0..self.tables.len() {
            for j in 0..self.tables[i].items.len() {
                if self.has_type(&self.tables[i].items[j], name) {
                    let text = &mut self.tables[i].items[j].text;
                    let last = if text.get(1) == Some(&Token::Period) {
                        2
                    } else {
                        0
                    };
                    change(text, last);
                }
            }
        }
    }

    fn rename_type(&mut self, old: &str, new: &Token) {
        self.change_type(old, |text, last| {
            // The default can have a cast to it.
            let own = text[last].clone();
            text.iter_mut()
                .filter(|t| **t == own)
                .for_each(|t| *t = new.clone());
        });
        let name = match new {
            Token::Word(w) => w.value.to_lowercase(),
            _ => return,
        };
        let name = match schema_part(old) {
            "" => name,
            schema => format!("{schema}.{name}"),
        };
        let dialect = self.rules.dialect;
        for other in self
            .before
            .iter_mut()
            .filter(|b| b.kind == "type" && b.name == old)
        {
            let tokens = Tokenizer::new(dialect, &other.sql)
                .with_unescape(false)
                .tokenize();
            let mut tokens = tokens.unwrap_or_default();
            if let Some(first) = tokens.iter_mut().find(|t| is_name(t, last_part(old))) {
                *first = new.clone();
                other.sql = tokens.iter().map(spell).collect();
            }
            other.name = name.clone();
        }
    }

    fn move_type(&mut self, old: &str, schema: &str) {
        let quoted = self.quoted(schema);
        self.change_type(old, |text, last| {
            text.splice(..last, [quoted.clone(), Token::Period]);
        });
        let name = self.key((Some(schema.to_string()), last_part(old).to_string()));
        for other in self
            .before
            .iter_mut()
            .filter(|b| b.kind == "type" && b.name == old)
        {
            other.name = name.clone();
        }
    }

    /// With CASCADE, the columns of a type go along.
    fn drop_type(&mut self, name: &str, cascade: bool) -> Result<(), String> {
        self.before.retain(|b| b.kind != "type" || b.name != name);
        let mut gone = vec![];
        for table in self.tables.iter().filter(|_| cascade) {
            let own = table.items.iter().filter(|i| self.has_type(i, name));
            gone.extend(own.map(|i| (table.name.clone(), i.name.clone())));
        }
        for (table, column) in gone {
            self.drop_dependent(&table, Some(&column));
            self.drop_column(&table, &column)?;
        }
        Ok(())
    }

    fn drop(&mut self, mut words: Words) -> Option<Result<(), String>> {
        words.eat_any(&["TEMPORARY"]);
        if words.eat("TABLE") {
            let maybe = words.eat("IF EXISTS");
            let cascade = self.rules.is_postgres() && words.has("CASCADE");
            let parts = words.parts().into_iter();
            let all: Option<Vec<String>> = parts.map(|mut p| self.known(&mut p)).collect();
            let all = all?;
            for mut part in words.parts() {
                let name = self.known(&mut part)?;
                // Others can only go along.
                let needed = self.tables.iter().any(|t| {
                    let mut items = t.items.iter();
                    !all.contains(&t.name) && items.any(|i| i.target.as_ref() == Some(&name))
                });
                if needed && !cascade && self.rules.is_postgres() {
                    return Some(Err(format!("table `{name}` is needed at this point")));
                }
                if self.temporary.contains(&name) && !self.has(&name) {
                    continue;
                }
                let there = self.has(&name);
                if !there && !maybe {
                    return Some(Err(format!("table `{name}` is not known at this point")));
                }
                self.unknown.remove(&name);
                let own = format!("{name}_");
                let of_it = |b: &Other| b.sql.is_empty() && b.name.starts_with(&own);
                self.before.retain(|b| !of_it(b));
                self.tables
                    .retain(|t| t.name != name && t.parent.as_deref() != Some(&name));
                let tables: Vec<String> = self.tables.iter().map(|t| t.name.clone()).collect();
                self.indexes.retain(|i| {
                    tables.contains(&i.table)
                        || i.table != name && self.views.iter().any(|v| v.0 == i.table)
                });
                // CASCADE of PostgreSQL. In MySQL such keys prevent the DROP, or stay if
                // they are not checked, as in a dump, which drops tables before it has them.
                if there && self.rules.engine == Engine::PostgreSql {
                    for table in &mut self.tables {
                        table.items.retain(|i| i.target.as_ref() != Some(&name));
                    }
                }
                if cascade {
                    self.drop_dependent(&name, None);
                }
            }
            return Some(Ok(()));
        }
        if self.rules.is_postgres() && words.eat_any(&["TYPE", "DOMAIN", "EXTENSION"]) {
            words.eat("IF EXISTS");
            let cascade = words.has("CASCADE");
            for mut part in words.parts() {
                // Extensions mostly have one type of their name.
                let name = part.path().map(|p| self.key(p))?;
                if let Err(e) = self.drop_type(&name, cascade) {
                    return Some(Err(e));
                }
            }
            return Some(Ok(()));
        }
        if self.rules.is_postgres() && words.eat("SEQUENCE") {
            words.eat("IF EXISTS");
            for mut part in words.parts() {
                let name = part.path().map(|p| self.key(p))?;
                self.before
                    .retain(|b| b.kind != "sequence" || b.name != name);
            }
            return Some(Ok(()));
        }
        if words.eat_any(&["FUNCTION", "PROCEDURE"]) {
            words.eat("IF EXISTS");
            let cascade = words.has("CASCADE");
            for mut part in words.parts() {
                if let Some(name) = part.name() {
                    // What uses it goes along, as an index on `f(id)`.
                    let calls = |text: &[Token]| {
                        let mut pairs = text.windows(2);
                        pairs.any(|p| is_name(&p[0], &name) && p[1] == Token::LParen)
                    };
                    let items = self.tables.iter().flat_map(|t| &t.items);
                    let mut texts = items
                        .map(|i| &i.text)
                        .chain(self.indexes.iter().map(|i| &i.text));
                    if cascade && texts.any(|t| calls(t)) {
                        return None;
                    }
                    self.procedures.remove(&name);
                }
            }
            return Some(Ok(()));
        }
        if words.eat_any(&["VIEW", "MATERIALIZED VIEW"]) {
            let maybe = words.eat("IF EXISTS");
            let cascade = words.has("CASCADE");
            for mut part in words.parts() {
                let name = self.known(&mut part)?;
                if !maybe && !self.views.iter().any(|v| v.0 == name) {
                    return Some(Err(format!("view `{name}` is not known at this point")));
                }
                self.drop_view(&name);
                if cascade {
                    self.drop_dependent(&name, None);
                }
            }
            return Some(Ok(()));
        }
        if words.eat("INDEX") {
            words.eat("CONCURRENTLY");
            let maybe = words.eat("IF EXISTS");
            for mut part in words.parts() {
                let (schema, name) = part.path()?;
                if part.eat("ON") {
                    let table = self.known(&mut part)?;
                    if let Err(e) = self.drop_item(
                        &table,
                        &name,
                        &[Kind::Index, Kind::Unique, Kind::Other, Kind::Primary],
                    ) {
                        return (!maybe).then_some(Err(e)).or(Some(Ok(())));
                    }
                    continue;
                }
                let before = self.indexes.len();
                let home = self.home(schema, &name);
                self.indexes
                    .retain(|i| i.name != name || schema_part(&i.table) != home);
                if self.indexes.len() == before && !maybe {
                    return Some(Err(format!("index `{name}` is not known at this point")));
                }
            }
            return Some(Ok(()));
        }
        if words.eat("SCHEMA") {
            if !self.rules.is_postgres() {
                return None;
            }
            words.eat("IF EXISTS");
            for mut part in words.parts() {
                let schema = part.name().filter(|n| n != "public").unwrap_or_default();
                let inside = |key: &str| Replay::is_in(key, &schema);
                let types = self
                    .before
                    .iter()
                    .filter(|b| b.kind == "type" && inside(&b.name));
                let types: Vec<String> = types.map(|b| b.name.clone()).collect();
                self.before.retain(|b| match b.kind {
                    "schema" => b.name != schema,
                    "sequence" => !inside(&b.name),
                    _ => true,
                });
                let tables = self.tables.iter().map(|t| &t.name).filter(|n| inside(n));
                let views = self.views.iter().map(|v| &v.0).filter(|n| inside(n));
                let gone: Vec<String> = tables.chain(views).cloned().collect();
                for name in types {
                    if let Err(e) = self.drop_type(&name, true) {
                        return Some(Err(e));
                    }
                }
                for name in gone {
                    self.unknown.remove(&name);
                    self.tables.retain(|t| t.name != name);
                    self.drop_view(&name);
                    self.drop_dependent(&name, None);
                    for table in &mut self.tables {
                        table.items.retain(|i| i.target.as_ref() != Some(&name));
                    }
                }
            }
            return Some(Ok(()));
        }
        OTHERS
            .iter()
            .any(|o| words.clone().eat(o))
            .then_some(Ok(()))
    }

    fn rename(&mut self, from: &str, to: &[Token]) -> Result<String, String> {
        let mut words = Words { left: to };
        let (schema, last) = words.path().ok_or("no new name")?;
        let mut path = to[..to.len() - words.left.len()].to_vec();
        self.table(from)?;
        // Without a schema, the table stays where it is.
        let name = match (&schema, from.rsplit_once('.')) {
            (None, Some((old, _))) => format!("{old}.{last}"),
            (None, None) => last,
            _ => {
                let schema = schema.clone();
                self.key((schema, last))
            }
        };
        let table = self.table(from)?;
        if path.len() == 1 && table.path.len() == 3 {
            path.splice(0..0, table.path[..2].iter().cloned());
        }
        (table.name, table.path) = (name.clone(), path.clone());
        if let Some(why) = self.unknown.remove(from) {
            self.unknown.insert(name.clone(), why);
        }
        self.follow_name(from, &name);
        for index in self.indexes.iter_mut().filter(|i| i.table == from) {
            index.table = name.clone();
        }
        for table in &mut self.tables {
            if table.parent.as_deref() == Some(from) {
                table.parent = Some(name.clone());
            }
            for item in table.items.iter_mut() {
                if item.target.as_deref() == Some(from)
                    && let Some(at) = item.text.iter().position(|t| is(t, "REFERENCES"))
                {
                    let mut end = at + 2;
                    while item.text.get(end) == Some(&Token::Period) {
                        end += 2;
                    }
                    item.text.splice(at + 1..end, path.iter().cloned());
                    item.target = Some(name.clone());
                }
            }
        }
        Ok(name)
    }

    /// The schema of the index with this name, empty for the default one. Names of
    /// indexes belong to a schema, like those of tables.
    fn home(&self, schema: Option<String>, name: &str) -> String {
        if let Some(schema) = schema {
            return schema_part(&self.key((Some(schema), name.to_string()))).to_string();
        }
        let own = self.indexes.iter().filter(|i| i.name == name);
        let keys = self.tables.iter().filter(|t| {
            let is_key = |i: &Item| matches!(i.kind, Kind::Primary | Kind::Unique);
            t.items.iter().any(|i| is_key(i) && i.name == name)
        });
        let homes = own.map(|i| &i.table).chain(keys.map(|t| &t.name));
        let homes: Vec<&str> = homes.map(|t| schema_part(t)).collect();
        let current = self.current.as_deref().unwrap_or_default();
        let first = [current, ""].into_iter().find(|s| homes.contains(s));
        let first = first.or(homes.first().copied());
        first.unwrap_or_default().to_string()
    }

    /// Gives a view another name, also in the statement that made it.
    fn rename_view(&mut self, old: &str, to: &[Token]) -> Result<(), String> {
        let last = to.iter().rev().find(|t| matches!(t, Token::Word(_)));
        let last = last.ok_or("no new name")?.clone();
        let new = Words { left: to }.name().ok_or("no new name")?;
        let new = match old.rsplit_once('.') {
            Some((schema, _)) => format!("{schema}.{new}"),
            None => new,
        };
        let view = self.views.iter_mut().find(|v| v.0 == old);
        let view = view.ok_or(format!("view `{old}` is not known at this point"))?;
        let chunks = split_definitions(&view.1, self.rules)?;
        let mut tokens = chunks.first().ok_or("no view")?.code();
        let at = tokens.iter().position(|t| is(t, "VIEW")).ok_or("no view")?;
        let mut end = at + 1;
        while ["IF", "NOT", "EXISTS"].iter().any(|w| is(&tokens[end], w)) {
            end += 1;
        }
        while tokens.get(end + 1) == Some(&Token::Period) {
            end += 2;
        }
        tokens[end] = last;
        *view = (new.clone(), text(&tokens));
        self.follow_name(old, &new);
        for index in self.indexes.iter_mut().filter(|i| i.table == old) {
            index.table = new.clone();
        }
        Ok(())
    }

    fn rename_index(&mut self, home: &str, old: &str, new: &str) {
        self.used.insert(new.to_string());
        for index in &mut self.indexes {
            if index.name == old && schema_part(&index.table) == home {
                index.name = new.to_string();
            }
        }
        let tables = self.tables.iter_mut();
        let tables = tables.filter(|t| schema_part(&t.name) == home);
        for item in tables.flat_map(|t| &mut t.items) {
            if matches!(item.kind, Kind::Primary | Kind::Unique) && item.name == old {
                item.name = new.to_string();
            }
        }
    }

    fn create_index(
        &mut self,
        mut words: Words,
        unique: bool,
        special: Option<&str>,
    ) -> Result<(), String> {
        words.eat("CONCURRENTLY");
        let maybe = words.eat("IF NOT EXISTS");
        let mut name = None;
        let mut method = vec![];
        if !words.clone().eat("ON") {
            name = words.name();
            let start = words.left;
            if words.eat("USING") {
                words.name();
                method = start[..2].to_vec();
            }
        }
        if !words.eat("ON") {
            return Err("this form of CREATE INDEX is not understood".into());
        }
        words.eat("ONLY");
        let table = self.known(&mut words).ok_or("no table")?;
        if self.temporary.contains(&table) {
            return Ok(());
        }
        if self.rules.is_postgres() {
            if name
                .as_ref()
                .is_some_and(|n| self.has_index(schema_part(&table), n))
            {
                return match maybe {
                    true => Ok(()),
                    false => Err(format!(
                        "index `{}` is there already",
                        name.unwrap_or_default()
                    )),
                };
            }
            if !self.has(&table) && !self.views.iter().any(|v| v.0 == table) {
                return Err(format!("table `{table}` is not known at this point"));
            }
            self.has_all(&table, words.left)?;
            let children: Vec<String> = self
                .tables
                .iter()
                .filter(|t| t.parent.as_ref() == Some(&table))
                .map(|t| t.name.clone())
                .collect();
            for (i, table) in [table].into_iter().chain(children).enumerate() {
                let given = name.clone().filter(|_| i == 0);
                let name = given.unwrap_or_else(|| self.index_name(&table, words.left));
                self.add_index(Index {
                    name,
                    table,
                    unique,
                    text: words.left.to_vec(),
                });
            }
            return Ok(());
        }
        let name = name.ok_or("an index needs a name")?;
        self.has_all(&table, words.left)?;
        if self
            .table(&table)?
            .items
            .iter()
            .any(|i| i.kind != Kind::Column && i.name == name && !i.implied)
            && maybe
        {
            return Ok(());
        }
        let columns = words.group().ok_or("no columns")?;
        let mut body = vec![Token::LParen];
        body.extend_from_slice(columns.left);
        body.push(Token::RParen);
        body.append(&mut method);
        // ALGORITHM and LOCK say how to build it.
        let end = words
            .position(&["ALGORITHM", "LOCK"])
            .unwrap_or(words.left.len());
        body.extend_from_slice(&words.left[..end]);
        let kind = match (unique, special) {
            (true, _) => Kind::Unique,
            (_, Some(_)) => Kind::Other,
            _ => Kind::Index,
        };
        if let Some(special) = special {
            body.insert(0, word(special));
        }
        let before = self.index_names(&table);
        self.push(
            &table,
            Item {
                kind,
                name,
                text: body,
                target: None,
                implied: false,
            },
        )?;
        self.imply_indexes(&table, &before);
        Ok(())
    }

    // ---- Columns and constraints ----

    /// Reads a column. Its keys and conditions become items of their own.
    fn add_column(&mut self, table: &str, mut words: Words) -> Result<(), String> {
        let name = words.name().ok_or("no column")?;
        if self
            .table(table)?
            .items
            .iter()
            .any(|i| i.kind == Kind::Column && i.name == name)
        {
            return Err(format!("column `{table}.{name}` is there already"));
        }
        let serial = [
            "SERIAL",
            "SERIAL2",
            "SERIAL4",
            "SERIAL8",
            "BIGSERIAL",
            "SMALLSERIAL",
        ];
        if self.rules.is_postgres() && serial.iter().any(|w| words.clone().eat(w)) {
            let own = object_name(last_part(table), &name, "seq");
            let own = self.key((Some(schema_part(table).to_string()), own));
            // It belongs to the table, so there is no statement for it.
            self.before.push(Other {
                kind: "sequence",
                name: own.trim_start_matches('.').to_string(),
                sql: String::new(),
            });
        }
        let (mut definition, place, others) = self.column(&name, words.left)?;
        self.binary_collation(table, &mut definition);
        let items = &mut self.table(table)?.items;
        let columns = items.iter().take_while(|i| i.kind == Kind::Column).count();
        let at = match place {
            Some(None) => 0,
            Some(Some(after)) => {
                let at = items
                    .iter()
                    .position(|i| i.kind == Kind::Column && i.name == after);
                at.ok_or(format!("column `{after}` is not known at this point"))? + 1
            }
            None => columns,
        };
        items.insert(
            at,
            Item {
                kind: Kind::Column,
                name,
                text: definition,
                target: None,
                implied: false,
            },
        );
        for item in others {
            self.push(table, item)?;
        }
        Ok(())
    }

    /// `BINARY` behind a text of MySQL stands for the collation of its character set that
    /// compares bytes.
    fn binary_collation(&self, table: &str, column: &mut Vec<Token>) {
        let texts = [
            "CHAR",
            "VARCHAR",
            "TINYTEXT",
            "TEXT",
            "MEDIUMTEXT",
            "LONGTEXT",
        ];
        if self.rules.is_postgres() || !texts.iter().any(|t| is(&column[0], t)) {
            return;
        }
        // Not `ON UPDATE` or a default behind it, but `charset latin1 binary` as well.
        let end = Words { left: column }.position(&["NOT", "NULL", "DEFAULT", "COMMENT"]);
        let end = end.unwrap_or(column.len());
        let Some(at) = column[..end].iter().position(|t| is(t, "BINARY")) else {
            return;
        };
        column.remove(at);
        let own = charset_of(&column[..end - 1]);
        let tail = self.tables.iter().find(|t| t.name == table);
        let charset = own.or_else(|| charset_of(&tail?.tail));
        let charset = charset.unwrap_or(self.rules.default_collation.to_string());
        // The name can be that of a collation.
        let charset = charset.split('_').next().unwrap_or_default().to_string();
        let new = ["COLLATE", &format!("{charset}_bin")].map(word);
        column.splice(end - 1..end - 1, new);
    }

    /// Splits a definition into that of the column, its place, and its constraints.
    #[allow(clippy::type_complexity)]
    fn column(
        &self,
        name: &str,
        tokens: &[Token],
    ) -> Result<(Vec<Token>, Option<Option<String>>, Vec<Item>), String> {
        let postgres = self.rules.is_postgres();
        let mut words = Words { left: tokens };
        let mut kept: Vec<Token> = vec![];
        let mut found = vec![];
        let mut place = None;
        let mut label = None;
        let only = |t: Token| vec![Token::LParen, t, Token::RParen];
        let own = || only(self.quoted(name));
        let serial = !postgres && tokens.first().is_some_and(|t| is(t, "SERIAL"));
        let mut item = |kind, label: &mut Option<String>, text| {
            let name = label.take().unwrap_or_default();
            found.push(Item {
                kind,
                name,
                text,
                target: None,
                implied: false,
            });
        };
        if serial {
            item(Kind::Unique, &mut label, own());
        }
        while let Some(first) = words.left.first() {
            if *first == Token::LParen {
                let start = words.left;
                words.group().ok_or("an open parenthesis")?;
                kept.extend_from_slice(&start[..start.len() - words.left.len()]);
            } else if words.eat("CONSTRAINT") {
                // In MySQL, the name can be missing.
                if !words.clone().eat("CHECK") {
                    label = words.name();
                }
            } else if words.eat("PRIMARY KEY") || !postgres && words.eat("KEY") {
                item(Kind::Primary, &mut label, own());
            } else if words.eat("UNIQUE") {
                words.eat("KEY");
                let mut text = own();
                if words.eat("NULLS NOT DISTINCT") {
                    text.splice(0..0, ["NULLS", "NOT", "DISTINCT"].map(word));
                }
                words.eat("NULLS DISTINCT");
                item(Kind::Unique, &mut label, text);
            } else if words.eat("CHECK") {
                let start = words.left;
                words.group().ok_or("no condition")?;
                let mut text = start[..start.len() - words.left.len()].to_vec();
                if self.rules.engine == Engine::MariaDb {
                    // It belongs to the column and is replaced along with it.
                    kept.push(word("CHECK"));
                    kept.append(&mut text);
                    label = None;
                } else {
                    words.eat("NO INHERIT");
                    item(Kind::Check, &mut label, text);
                }
            } else if words.clone().eat("REFERENCES") {
                let start = words.left;
                words.eat("REFERENCES");
                words.name();
                words.group();
                loop {
                    let action = words.eat_any(&["ON DELETE", "ON UPDATE"]);
                    let done = words.eat_any(&[
                        "NO ACTION",
                        "RESTRICT",
                        "CASCADE",
                        "SET NULL",
                        "SET DEFAULT",
                        "MATCH FULL",
                        "MATCH SIMPLE",
                        "NOT DEFERRABLE",
                        "DEFERRABLE",
                        "INITIALLY DEFERRED",
                        "INITIALLY IMMEDIATE",
                    ]);
                    if !action && !done {
                        break;
                    }
                }
                let mut text = own();
                text.extend_from_slice(&start[..start.len() - words.left.len()]);
                // MySQL reads such a clause and forgets it.
                if self.rules.engine != Engine::MySql {
                    item(Kind::Foreign, &mut label, text);
                }
            } else if !postgres && words.eat("FIRST") {
                place = Some(None);
            } else if !postgres && words.eat("AFTER") {
                place = Some(words.name());
            } else {
                kept.push(first.clone());
                words.left = &words.left[1..];
            }
        }
        Ok((self.plain_type(name, kept), place, found))
    }

    /// The names that dumps use for types with several.
    fn plain_type(&self, column: &str, mut tokens: Vec<Token>) -> Vec<Token> {
        let postgres = self.rules.is_postgres();
        if tokens.first().is_some_and(|t| is_name(t, "pg_catalog")) && tokens.len() > 2 {
            tokens.drain(..2);
            // `"varchar"` is the same there.
            if let Token::Word(w) = &mut tokens[0]
                && w.value != "char"
            {
                w.quote_style = None;
            }
        }
        let mut words = Words { left: &tokens };
        let names: &[(&str, &str)] = match postgres {
            true => &[
                ("INT", "integer"),
                ("INT4", "integer"),
                ("INT8", "bigint"),
                ("INT2", "smallint"),
                ("VARCHAR", "character varying"),
                ("CHAR", "character"),
                ("DECIMAL", "numeric"),
                ("BOOL", "boolean"),
                ("FLOAT8", "double precision"),
                ("FLOAT4", "real"),
                ("TIMESTAMPTZ", "timestamp with time zone"),
                ("TIMETZ", "time with time zone"),
                ("TIMESTAMP", "timestamp without time zone"),
                ("TIME", "time without time zone"),
                ("SERIAL", "integer NOT NULL DEFAULT 0"),
                ("SERIAL4", "integer NOT NULL DEFAULT 0"),
                ("BIGSERIAL", "bigint NOT NULL DEFAULT 0"),
                ("SERIAL8", "bigint NOT NULL DEFAULT 0"),
                ("SMALLSERIAL", "smallint NOT NULL DEFAULT 0"),
                ("SERIAL2", "smallint NOT NULL DEFAULT 0"),
            ],
            false => &[
                ("INTEGER", "int"),
                ("BOOL", "tinyint(1)"),
                ("BOOLEAN", "tinyint(1)"),
                ("NUMERIC", "decimal"),
                ("DEC", "decimal"),
                ("CHARACTER VARYING", "varchar"),
                ("CHARACTER", "char"),
                ("REAL", "double"),
                ("DOUBLE PRECISION", "double"),
                ("SERIAL", "bigint unsigned NOT NULL AUTO_INCREMENT"),
            ],
        };
        for (from, to) in names {
            if !words.eat(from) {
                continue;
            }
            let mut rest = words.left.to_vec();
            // `timestamp(3) with time zone`
            let mut zone = words.clone();
            zone.group();
            if to.ends_with("time zone") && zone.eat_any(&["WITH TIME ZONE", "WITHOUT TIME ZONE"]) {
                if from.ends_with("TZ") || rest.is_empty() {
                    break;
                }
                rest = tokens[1..].to_vec();
                tokens = [word(&from.to_lowercase())]
                    .into_iter()
                    .chain(rest)
                    .collect();
                break;
            }
            let mut new: Vec<Token> = vec![];
            for part in to.split(' ') {
                match part.strip_suffix("(1)") {
                    Some(name) => {
                        new.extend([
                            word(name),
                            Token::LParen,
                            Token::Number("1".into(), false),
                            Token::RParen,
                        ]);
                    }
                    None => new.push(word(part)),
                }
            }
            // `timestamptz(3)` is `timestamp(3) with time zone`.
            if new.len() == 4 && rest.first() == Some(&Token::LParen) && to.ends_with("time zone") {
                let zone = new.split_off(1);
                new.extend(rest[..3].iter().cloned());
                new.extend(zone);
                new.extend(rest[3..].iter().cloned());
            } else {
                new.extend(rest);
            }
            tokens = new;
            break;
        }
        match postgres {
            true => postgres_type(&mut tokens),
            false => mysql_type(&mut tokens, self.rules.engine == Engine::MariaDb),
        }
        if self.rules.engine == Engine::MariaDb {
            show_width(&mut tokens);
            // JSON is a name for a text with a condition.
            if tokens.first().is_some_and(|t| is(t, "JSON")) {
                let valid = [
                    Token::LParen,
                    word("json_valid"),
                    Token::LParen,
                    self.quoted(column),
                    Token::RParen,
                    Token::RParen,
                ];
                let own = [
                    "longtext",
                    "CHARACTER",
                    "SET",
                    "utf8mb4",
                    "COLLATE",
                    "utf8mb4_bin",
                ]
                .map(word);
                tokens.splice(..1, own);
                tokens.push(word("CHECK"));
                tokens.extend(valid);
            }
        }
        tokens
    }

    fn quoted(&self, name: &str) -> Token {
        Token::Word(Word {
            value: name.to_string(),
            quote_style: Some(if self.rules.is_postgres() { '"' } else { '`' }),
            keyword: sqlparser::keywords::Keyword::NoKeyword,
        })
    }

    fn add_constraint(&mut self, table: &str, mut words: Words) -> Result<(), String> {
        let mut name = None;
        if words.eat("CONSTRAINT") && !is_constraint(&words, self.rules.is_postgres()) {
            name = words.name();
        }
        let postgres = self.rules.is_postgres();
        let mut kind = Kind::Other;
        let mut lead = vec![];
        if words.eat("PRIMARY KEY") {
            kind = Kind::Primary;
        } else if words.eat("UNIQUE") {
            words.eat_any(&["INDEX", "KEY"]);
            kind = Kind::Unique;
            if words.eat("NULLS NOT DISTINCT") {
                lead = ["NULLS", "NOT", "DISTINCT"].map(word).to_vec();
            }
            words.eat("NULLS DISTINCT");
        } else if words.eat("FOREIGN KEY") {
            kind = Kind::Foreign;
        } else if words.eat("CHECK") {
            kind = Kind::Check;
        } else if words.eat_any(&["INDEX", "KEY"]) {
            kind = Kind::Index;
        } else if let Some(special) = ["FULLTEXT", "SPATIAL"].into_iter().find(|w| words.eat(w)) {
            words.eat_any(&["INDEX", "KEY"]);
            lead = vec![word(special)];
        } else if words.eat("EXCLUDE") {
            lead = vec![word("EXCLUDE")];
        } else {
            return Err(format!("constraint is not understood: {}", words.text()));
        }
        if postgres && words.eat("USING INDEX") {
            let index = words.name().ok_or("no index")?;
            let home = schema_part(table);
            let same = |i: &Index| i.name == index && schema_part(&i.table) == home;
            let at = self.indexes.iter().position(same);
            let index = self
                .indexes
                .remove(at.ok_or(format!("index `{index}` is not known at this point"))?);
            let mut columns = Words { left: &index.text };
            if columns.eat("USING") {
                columns.name();
            }
            let text = columns.left.to_vec();
            return self.push(
                table,
                Item {
                    kind,
                    name: name.unwrap_or(index.name),
                    text,
                    target: None,
                    implied: false,
                },
            );
        }
        let mut method = vec![];
        if !postgres && words.left.first() != Some(&Token::LParen) {
            words.eat("IF NOT EXISTS");
            if !words.clone().eat("USING") {
                let index = words.name();
                // A foreign key goes by the name of the constraint.
                name = name.or(index);
            }
            if words.clone().eat("USING") {
                method = words.left.iter().take(2).cloned().collect();
                words.left = &words.left[2..];
            }
        }
        let mut text = lead;
        text.extend_from_slice(words.left);
        text.extend(method);
        if postgres && kind == Kind::Check || kind == Kind::Foreign {
            for ending in [&["NOT", "VALID"][..], &["NO", "INHERIT"]] {
                let n = text.len();
                if n > 2 && is(&text[n - 2], ending[0]) && is(&text[n - 1], ending[1]) {
                    text.truncate(n - 2);
                }
            }
        }
        self.push(
            table,
            Item {
                kind,
                name: name.unwrap_or_default(),
                text,
                target: None,
                implied: false,
            },
        )
    }

    /// Adds a key or a constraint, with the name that the server would choose.
    fn push(&mut self, table: &str, mut item: Item) -> Result<(), String> {
        let postgres = self.rules.is_postgres();
        if item.kind == Kind::Foreign {
            self.complete_reference(table, &mut item)?;
            item.target = self.target(&item.text);
        }
        if item.kind == Kind::Primary && !postgres {
            item.name = "primary".into();
        }
        if self.creating && postgres && matches!(item.kind, Kind::Primary | Kind::Unique) {
            // PostgreSQL makes one index of two equal keys, and prefers a name that was given.
            let columns = columns_of(&item.text).join("_");
            let made_up = object_name(last_part(table), &columns, "key");
            let items = &mut self.table(table)?.items;
            let same = |i: &Item| {
                matches!(i.kind, Kind::Primary | Kind::Unique)
                    && columns_of(&i.text) == columns_of(&item.text)
                    && i.text.first() == item.text.first()
            };
            if let Some(at) = items.iter().position(same) {
                let old = items[at].clone();
                if item.kind == Kind::Unique && old.kind == Kind::Primary || old.kind == item.kind {
                    if old.name == made_up && !item.name.is_empty() {
                        items[at].name = item.name;
                    }
                    return Ok(());
                }
                // The primary key takes the place of the other.
                items.remove(at);
                if item.name.is_empty() && old.name != made_up {
                    item.name = old.name;
                }
            }
        }
        if item.name.is_empty() {
            item.name = match (postgres, item.kind) {
                (true, Kind::Primary) => self.free_name(table, "", "pkey"),
                (true, kind) => {
                    let mut columns = match kind {
                        Kind::Check => self.columns_in(table, &item.text),
                        _ => columns_of(&item.text),
                    };
                    if kind == Kind::Check && columns.len() > 1 {
                        columns.clear();
                    }
                    let end = match kind {
                        Kind::Unique => "key",
                        Kind::Foreign => "fkey",
                        Kind::Check => "check",
                        _ => "excl",
                    };
                    self.free_name(table, &columns.join("_"), end)
                }
                (false, Kind::Foreign) => self.numbered(table, "ibfk_"),
                (false, Kind::Check) => match self.rules.engine {
                    Engine::MariaDb => self.numbered("constraint", ""),
                    _ => self.numbered(table, "chk_"),
                },
                (false, _) => {
                    let first = columns_of(&item.text).into_iter().next();
                    let first = first.unwrap_or("functional_index".into());
                    let items = &self.table(table)?.items;
                    let taken = |n: &String| {
                        items
                            .iter()
                            .any(|i| i.kind != Kind::Column && !i.implied && i.name == *n)
                    };
                    let names = [first.clone()]
                        .into_iter()
                        .chain((2..).map(|n| format!("{first}_{n}")));
                    names.into_iter().find(|n| !taken(n)).expect("endless")
                }
            };
        }
        let items = &mut self.table(table)?.items;
        let same = |i: &Item| i.kind != Kind::Column && i.name == item.name;
        // Foreign keys and conditions have names of their own in MySQL.
        let space = |k: Kind| match k {
            Kind::Foreign | Kind::Check => k,
            _ => Kind::Index,
        };
        let clash = |i: &Item| same(i) && (postgres || space(i.kind) == space(item.kind));
        if items.iter().any(|i| clash(i) && !i.implied) {
            return Err(format!("`{}` is there already on `{table}`", item.name));
        }
        items.retain(|i| !(clash(i) && i.implied));
        // The columns stay so when the key is dropped.
        if item.kind == Kind::Primary {
            let columns = columns_of(&item.text);
            let of_key = |i: &&mut Item| i.kind == Kind::Column && columns.contains(&i.name);
            items
                .iter_mut()
                .filter(of_key)
                .for_each(|i| require(&mut i.text));
        }
        let name = item.name.clone();
        items.push(item);
        self.used.insert(name);
        Ok(())
    }

    /// `REFERENCES p` means its primary key.
    fn complete_reference(&mut self, table: &str, item: &mut Item) -> Result<(), String> {
        let at = item
            .text
            .iter()
            .position(|t| is(t, "REFERENCES"))
            .ok_or("no REFERENCES")?;
        let mut words = Words {
            left: &item.text[at + 1..],
        };
        let target = self.known(&mut words).ok_or("no table")?;
        if words.left.first() == Some(&Token::LParen) || self.creating && target == table {
            return Ok(());
        }
        let place = item.text.len() - words.left.len();
        if self.rules.is_mysql() {
            // MariaDB takes columns of the same name instead.
            let own = item
                .text
                .iter()
                .position(|t| *t == Token::RParen)
                .ok_or("no columns")?;
            let columns = item.text[..=own].to_vec();
            item.text.splice(place..place, columns);
            return Ok(());
        }
        let known = self
            .table(&target)
            .map_err(|e| format!("{e}, and `{table}` refers to it"))?;
        let key = known.items.iter().find(|i| i.kind == Kind::Primary);
        let key = key
            .ok_or(format!("`{target}` has no primary key"))?
            .text
            .clone();
        let group = Words { left: &key }.group().ok_or("no key")?.left.to_vec();
        let columns = [Token::LParen]
            .into_iter()
            .chain(group)
            .chain([Token::RParen]);
        item.text.splice(place..place, columns);
        Ok(())
    }

    fn columns_in(&mut self, table: &str, tokens: &[Token]) -> Vec<String> {
        let Ok(table) = self.table(table) else {
            return vec![];
        };
        let mut found: Vec<String> = vec![];
        for item in table.items.iter().filter(|i| i.kind == Kind::Column) {
            if tokens.iter().any(|t| is_name(t, &item.name)) {
                found.push(item.name.clone());
            }
        }
        found
    }

    /// PostgreSQL puts a number behind a name that is taken.
    fn free_name(&self, table: &str, middle: &str, label: &str) -> String {
        let home = schema_part(table);
        let taken = |n: &String| {
            let has = |t: &Table| {
                schema_part(&t.name) == home
                    && t.items
                        .iter()
                        .any(|i| i.kind != Kind::Column && i.name == *n)
            };
            self.used.contains(n) && (self.has_index(home, n) || self.tables.iter().any(has))
        };
        let table = last_part(table);
        let ends = [label.to_string()].into_iter();
        let ends = ends.chain((1..).map(|n| format!("{label}{n}")));
        let names = ends.map(|end| object_name(table, middle, &end));
        names.into_iter().find(|n| !taken(n)).expect("endless")
    }

    fn has_index(&self, home: &str, name: &str) -> bool {
        let same = |i: &Index| i.name == name && schema_part(&i.table) == home;
        self.used.contains(name) && self.indexes.iter().any(same)
    }

    /// Whether the table has the columns of an index.
    fn has_all(&self, table: &str, index: &[Token]) -> Result<(), String> {
        let Some(own) = self.tables.iter().find(|t| t.name == table) else {
            return Ok(());
        };
        if self.unknown.contains_key(table) {
            return Ok(());
        }
        let has = |c: &String| {
            let mut items = own.items.iter();
            items.any(|i| i.kind == Kind::Column && i.name == *c)
        };
        // `lower(name)` is a function, but on MySQL `name(20)` is a part of a column.
        let open = index.iter().position(|t| *t == Token::LParen);
        let left = &index[open.unwrap_or(index.len())..];
        let group = Words { left }.group();
        let parts = group.map_or(vec![], |g| g.parts()).into_iter();
        let columns: Vec<String> = parts
            .filter_map(|mut p| {
                let name = p.name()?;
                let call = p.left.first() == Some(&Token::LParen);
                (!call || !self.rules.is_postgres()).then_some(name)
            })
            .collect();
        match columns.iter().find(|c| !has(c)) {
            Some(c) => Err(format!("column `{table}.{c}` is not known at this point")),
            None => Ok(()),
        }
    }

    fn add_index(&mut self, index: Index) {
        self.used.insert(index.name.clone());
        self.indexes.push(index);
    }

    fn index_name(&self, table: &str, tokens: &[Token]) -> String {
        let open = tokens.iter().position(|t| *t == Token::LParen);
        let left = &tokens[open.unwrap_or(tokens.len())..];
        let group = Words { left }.group();
        let mut rest = Words { left };
        rest.group();
        let more = rest.eat("INCLUDE").then(|| rest.group()).flatten();
        let mut names: Vec<String> = vec![];
        let parts = group.into_iter().chain(more).flat_map(|g| g.parts());
        for part in parts {
            let name = name_of_part(&part);
            // A second one of the same name gets a number.
            let own = [name.clone()].into_iter();
            let mut own = own.chain((1..).map(|n| format!("{name}{n}")));
            names.extend(own.find(|n| !names.contains(n)));
        }
        self.free_name(table, &names.join("_"), "idx")
    }

    /// Names such as `orders_ibfk_1`, one above the highest.
    fn numbered(&self, table: &str, kind: &str) -> String {
        let start = format!("{}_{kind}", last_part(table));
        let items = self.tables.iter().flat_map(|t| &t.items);
        let numbers = items.filter_map(|i| i.name.strip_prefix(&start)?.parse::<u32>().ok());
        format!("{start}{}", numbers.max().unwrap_or(0) + 1)
    }

    /// MySQL makes an index for a foreign key that has none, and drops it once
    /// another one serves.
    /// `before` names the indexes that were there already.
    fn imply_indexes(&mut self, name: &str, before: &[String]) {
        let maria = self.rules.engine == Engine::MariaDb;
        if self.rules.is_postgres() {
            return;
        }
        let Ok(table) = self.table(name) else {
            return;
        };
        let texts: Vec<String> = table
            .items
            .iter()
            .filter(|i| i.kind == Kind::Column && is_long(&i.text))
            .map(|i| i.name.clone())
            .collect();
        let serves = |i: &Item, columns: &[String]| {
            // MariaDB keeps only a hash of a unique key with a text.
            let hashed = maria
                && i.kind == Kind::Unique
                && whole_columns(&i.text, true)
                    .iter()
                    .any(|c| texts.contains(c));
            matches!(i.kind, Kind::Primary | Kind::Unique | Kind::Index)
                && !hashed
                && whole_columns(&i.text, maria)
                    .get(..columns.len())
                    .is_some_and(|c| c == columns)
        };
        let keys: Vec<(String, Vec<Token>)> = table
            .items
            .iter()
            .filter(|i| i.kind == Kind::Foreign)
            .map(|i| (i.name.clone(), i.text.clone()))
            .collect();
        let implied: Vec<Item> = table.items.iter().filter(|i| i.implied).cloned().collect();
        for old in implied {
            let columns = columns_of(&old.text);
            if table
                .items
                .iter()
                .any(|i| !i.implied && !before.contains(&i.name) && serves(i, &columns))
            {
                table.items.retain(|i| !(i.implied && i.name == old.name));
            }
        }
        for (key, text) in keys {
            let columns = columns_of(&text);
            if let Some(at) = table.items.iter().position(|i| serves(i, &columns)) {
                // An index made for an earlier key gives way to that of a new one.
                let new = !before.contains(&format!("foreign key {key}"));
                let given = |i: &Item| !i.implied && serves(i, &columns);
                let longer = columns_of(&table.items[at].text).len() > columns.len();
                if !new || longer || table.items.iter().any(given) {
                    continue;
                }
                table.items.remove(at);
            }
            // A name that MySQL made up is not passed on.
            let made_up = key.starts_with(&format!("{}_ibfk_", last_part(name)));
            let first = if made_up { columns[0].clone() } else { key };
            let taken = |n: &String| {
                table.items.iter().any(|i| {
                    i.name == *n && !matches!(i.kind, Kind::Column | Kind::Foreign | Kind::Check)
                })
            };
            let names = [first.clone()]
                .into_iter()
                .chain((2..).map(|n| format!("{first}_{n}")));
            let index = names.into_iter().find(|n| !taken(n)).expect("endless");
            let end = text
                .iter()
                .position(|t| *t == Token::RParen)
                .map_or(0, |i| i + 1);
            table.items.push(Item {
                kind: Kind::Index,
                name: index,
                text: text[..end].to_vec(),
                target: None,
                implied: true,
            });
        }
    }

    /// Names of the indexes and foreign keys of a table.
    fn index_names(&self, table: &str) -> Vec<String> {
        let tables = self.tables.iter().filter(|t| t.name == table);
        let names = tables.flat_map(|t| &t.items).filter_map(|i| match i.kind {
            Kind::Foreign => Some(format!("foreign key {}", i.name)),
            Kind::Primary | Kind::Unique | Kind::Index if !i.implied => Some(i.name.clone()),
            _ => None,
        });
        names.collect()
    }

    fn drop_item(&mut self, table: &str, name: &str, kinds: &[Kind]) -> Result<(), String> {
        let items = &mut self.table(table)?.items;
        let before = items.len();
        items.retain(|i| !(kinds.contains(&i.kind) && i.name == name));
        match items.len() == before {
            true => Err(format!("`{name}` is not known at this point on `{table}`")),
            false => Ok(()),
        }
    }

    fn drop_column(&mut self, table: &str, name: &str) -> Result<(), String> {
        self.drop_item(table, name, &[Kind::Column])?;
        let postgres = self.rules.is_postgres();
        let items = &mut self.table(table)?.items;
        items.retain_mut(|i| match i.kind {
            Kind::Column => true,
            // MySQL takes the column out of its indexes.
            Kind::Primary | Kind::Unique | Kind::Index | Kind::Other if !postgres => {
                without_column(&mut i.text, name)
            }
            Kind::Check => !i.text.iter().any(|t| is_name(t, name)),
            _ => !columns_of(&i.text).iter().any(|c| c == name),
        });
        if postgres {
            self.indexes
                .retain(|i| i.table != table || !i.text.iter().any(|t| is_name(t, name)));
        }
        Ok(())
    }

    fn rename_column(&mut self, table: &str, old: &str, new: &str) -> Result<(), String> {
        self.follow_column(table, old, new);
        let quoted = self.quoted(new);
        let change = |tokens: &mut [Token]| {
            for t in tokens.iter_mut().filter(|t| is_name(t, old)) {
                *t = quoted.clone();
            }
        };
        let items = &mut self.table(table)?.items;
        let column = items
            .iter_mut()
            .find(|i| i.kind == Kind::Column && i.name == old);
        column
            .ok_or(format!("column `{table}.{old}` is not known at this point"))?
            .name = new.to_string();
        for item in items {
            match item.kind {
                // Only an expression can name a column.
                Kind::Column => {
                    let at = item.text.iter().position(|t| is(t, "AS"));
                    if let Some(at) = at {
                        change(&mut item.text[at..]);
                    }
                }
                Kind::Foreign => {
                    let end = item
                        .text
                        .iter()
                        .position(|t| is(t, "REFERENCES"))
                        .unwrap_or(0);
                    change(&mut item.text[..end]);
                }
                _ => change(&mut item.text),
            }
        }
        for other in &mut self.tables {
            for item in other.items.iter_mut().filter(|i| i.kind == Kind::Foreign) {
                if item.target.as_deref() == Some(table)
                    && let Some(at) = item.text.iter().position(|t| is(t, "REFERENCES"))
                {
                    let open = item.text[at..].iter().position(|t| *t == Token::LParen);
                    change(&mut item.text[at + open.unwrap_or(0)..]);
                }
            }
        }
        for index in self.indexes.iter_mut().filter(|i| i.table == table) {
            change(&mut index.text);
        }
        Ok(())
    }

    // ---- ALTER TABLE ----

    fn alter(&mut self, name: &str, words: &Words) -> Result<(), String> {
        self.table(name)?;
        if self.unknown.contains_key(name) {
            let mut words = words.clone();
            return match words.eat("RENAME TO") {
                true => self.rename(name, words.left).map(|_| ()),
                false => Ok(()),
            };
        }
        let mut name = name.to_string();
        let before = self.index_names(&name);
        let mut parts = words.parts();
        parts.sort_by_key(|p| pass(p, self.rules.is_postgres()));
        for part in parts {
            let shown: String = part.text().chars().take(60).collect();
            let children: Vec<String> = match changes_column(&part) {
                true => self.partitions_of(&name),
                false => vec![],
            };
            let done = self.change(&mut name, part.clone())?;
            for mut child in children {
                self.change(&mut child, part.clone())?;
            }
            if !done {
                return Err(format!(
                    "change to `{name}` is not understood, so the schema after it is not known: {shown}"
                ));
            }
        }
        self.imply_indexes(&name, &before);
        Ok(())
    }

    /// The partitions of a table, and those of its partitions.
    fn partitions_of(&self, name: &str) -> Vec<String> {
        let own = self
            .tables
            .iter()
            .filter(|t| t.parent.as_deref() == Some(name));
        let own: Vec<String> = own.map(|t| t.name.clone()).collect();
        let deeper: Vec<String> = own.iter().flat_map(|t| self.partitions_of(t)).collect();
        own.into_iter().chain(deeper).collect()
    }

    /// False if the change is not understood.
    fn change(&mut self, table: &mut String, mut words: Words) -> Result<bool, String> {
        let postgres = self.rules.is_postgres();
        let name = table.clone();
        if words.eat("ADD") {
            if words.eat("PARTITION") {
                return Ok(true);
            }
            if is_constraint(&words, self.rules.is_postgres()) {
                self.add_constraint(&name, words)?;
                return Ok(true);
            }
            words.eat("COLUMN");
            let maybe = words.eat("IF NOT EXISTS");
            let several = words.clone().group().filter(|_| !postgres);
            let columns = several.map_or(vec![words.clone()], |g| g.parts());
            for column in columns {
                if is_constraint(&column, self.rules.is_postgres()) {
                    self.add_constraint(&name, column)?;
                    continue;
                }
                let new = column.clone().name().unwrap_or_default();
                let there = self
                    .table(&name)?
                    .items
                    .iter()
                    .any(|i| i.kind == Kind::Column && i.name == new);
                if !(maybe && there) {
                    self.add_column(&name, column)?;
                }
            }
            return Ok(true);
        }
        if words.eat("DROP") {
            if words.eat("PRIMARY KEY") {
                self.drop_item(&name, "primary", &[Kind::Primary])?;
                return Ok(true);
            }
            if words.eat("PARTITION") {
                return Ok(true);
            }
            let kinds: &[Kind] = if words.eat_any(&["INDEX", "KEY"]) {
                &[Kind::Index, Kind::Unique, Kind::Primary, Kind::Other]
            } else if words.eat("FOREIGN KEY") {
                &[Kind::Foreign]
            } else if words.eat("CHECK") {
                &[Kind::Check]
            } else if words.eat("CONSTRAINT") {
                &[
                    Kind::Foreign,
                    Kind::Check,
                    Kind::Unique,
                    Kind::Primary,
                    Kind::Other,
                ]
            } else {
                &[]
            };
            words.eat("COLUMN");
            let maybe = words.eat("IF EXISTS");
            let item = words.name().ok_or("no name")?;
            if self.rules.is_postgres() && words.has("CASCADE") {
                let items = &self.table(&name)?.items;
                let key = items
                    .iter()
                    .find(|i| i.name == item && kinds.contains(&i.kind));
                let key = key.filter(|i| matches!(i.kind, Kind::Primary | Kind::Unique));
                let columns = key.map(|i| columns_of(&i.text));
                let points = |i: &Item| {
                    let at = i.text.iter().position(|t| is(t, "REFERENCES"));
                    let to = at.map_or(vec![], |at| columns_of(&i.text[at..]));
                    i.target.as_ref() == Some(&name) && Some(to) == columns
                };
                for table in self.tables.iter_mut().filter(|_| columns.is_some()) {
                    table.items.retain(|i| !points(i));
                }
            }
            let result = match kinds.is_empty() {
                true => {
                    if self.rules.is_postgres() && words.has("CASCADE") {
                        self.drop_dependent(&name, Some(&item));
                    } else if self.is_used(&name, &item) {
                        return Err(format!("column `{name}.{item}` is needed at this point"));
                    }
                    self.drop_column(&name, &item)
                }
                false => self.drop_item(&name, &item, kinds),
            };
            return if maybe {
                Ok(true)
            } else {
                result.map(|_| true)
            };
        }
        if words.eat("RENAME") {
            let constraint = words.eat("CONSTRAINT");
            if constraint || words.eat_any(&["INDEX", "KEY"]) {
                let old = words.name().ok_or("no name")?;
                words.eat("TO");
                let new = words.name().ok_or("no name")?;
                let items = &mut self.table(&name)?.items;
                let item = items
                    .iter_mut()
                    .filter(|i| i.kind != Kind::Column)
                    // A foreign key of MySQL and its index can have the same name.
                    .filter(|i| constraint || !matches!(i.kind, Kind::Foreign | Kind::Check))
                    .find(|i| i.name == old);
                let item = item.ok_or(format!("`{old}` is not known at this point on `{name}`"))?;
                item.name = new.clone();
                // It belongs to the user from now on.
                item.implied = false;
                self.used.insert(new);
                return Ok(true);
            }
            let column = words.eat("COLUMN");
            let mut rest = words.clone();
            let old = rest.name();
            if column || postgres && !words.clone().eat("TO") {
                let old = old.ok_or("no name")?;
                rest.eat("TO");
                let new = rest.name().ok_or("no name")?;
                self.rename_column(&name, &old, &new)?;
                return Ok(true);
            }
            words.eat_any(&["TO", "AS"]);
            *table = self.rename(&name, words.left)?;
            return Ok(true);
        }
        match postgres {
            true => self.change_postgres(&name, words),
            false => self.change_mysql(&name, words),
        }
    }

    fn change_mysql(&mut self, table: &str, mut words: Words) -> Result<bool, String> {
        let change = words.eat("CHANGE");
        if change || words.eat("MODIFY") {
            words.eat("COLUMN");
            let maybe = words.eat("IF EXISTS");
            let old = words.name().ok_or("no column")?;
            let there = self
                .table(table)?
                .items
                .iter()
                .any(|i| i.kind == Kind::Column && i.name == old);
            if maybe && !there {
                return Ok(true);
            }
            if change {
                let new = words.name().ok_or("no new name")?;
                if new != old {
                    self.rename_column(table, &old, &new)?;
                }
                return self.modify(table, &new, words.left);
            }
            return self.modify(table, &old, words.left);
        }
        if words.eat("ALTER") {
            if words.eat_any(&["INDEX", "KEY"]) {
                let index = words.name().ok_or("no index")?;
                let items = &mut self.table(table)?.items;
                let item = items
                    .iter_mut()
                    .find(|i| i.kind != Kind::Column && i.name == index);
                let item = item.ok_or(format!("index `{index}` is not known at this point"))?;
                item.text.retain(|t| {
                    !["VISIBLE", "INVISIBLE", "IGNORED", "NOT"]
                        .iter()
                        .any(|w| is(t, w))
                });
                item.text.extend_from_slice(words.left);
                return Ok(true);
            }
            if words.eat_any(&["CHECK", "CONSTRAINT"]) {
                return Ok(true);
            }
            words.eat("COLUMN");
            let column = words.name().ok_or("no column")?;
            return self.set_default(table, &column, words);
        }
        if words.eat("CONVERT TO") {
            words.eat_any(&["CHARACTER SET", "CHARSET"]);
            let charset = words.name().ok_or("no character set")?;
            let collation = words.eat("COLLATE").then(|| words.name()).flatten();
            let default = self.rules.default_collation;
            let t = self.table(table)?;
            let before = charset_of(&t.tail).unwrap_or(default.to_string());
            for item in t.items.iter_mut().filter(|i| i.kind == Kind::Column) {
                // A text that could get longer in bytes gets the next larger type.
                let old = charset_of(&item.text).unwrap_or(before.clone());
                let sizes = ["TINYTEXT", "TEXT", "MEDIUMTEXT", "LONGTEXT"];
                let size = sizes.iter().position(|s| is(&item.text[0], s));
                if let Some(larger) = size.and_then(|s| sizes.get(s + 1))
                    && width_of(&charset) > width_of(&old)
                {
                    item.text[0] = word(&larger.to_lowercase());
                }
                cut_charset(&mut item.text);
            }
            self.set_charset(table, Some(charset), collation)?;
            return Ok(true);
        }
        let mut charset = words.clone();
        charset.eat("DEFAULT");
        let named = charset.eat_any(&["CHARACTER SET", "CHARSET"]);
        if named || charset.eat("COLLATE") {
            charset.eat_sign(&Token::Eq);
            let first = charset.name();
            charset.eat("DEFAULT");
            let collation = match named {
                true => charset
                    .eat("COLLATE")
                    .then(|| {
                        charset.eat_sign(&Token::Eq);
                        charset.name()
                    })
                    .flatten(),
                false => first.clone(),
            };
            self.keep_charset(table)?;
            self.set_charset(table, first.filter(|_| named), collation)?;
            return Ok(true);
        }
        if words.clone().eat("ENGINE") {
            let tail = &mut self.table(table)?.tail;
            if let Some(at) = tail.iter().position(|t| is(t, "ENGINE")) {
                let end = (at + 1 + usize::from(tail.get(at + 1) == Some(&Token::Eq)) + 1)
                    .min(tail.len());
                tail.drain(at..end);
            }
            tail.splice(0..0, words.left.iter().cloned());
            return Ok(true);
        }
        if words.clone().eat("PARTITION BY") {
            let tail = &mut self.table(table)?.tail;
            let end = tail
                .iter()
                .position(|t| is(t, "PARTITION"))
                .unwrap_or(tail.len());
            tail.truncate(end);
            tail.extend_from_slice(words.left);
            return Ok(true);
        }
        if words.eat("REMOVE PARTITIONING") {
            let tail = &mut self.table(table)?.tail;
            let end = tail
                .iter()
                .position(|t| is(t, "PARTITION"))
                .unwrap_or(tail.len());
            tail.truncate(end);
            return Ok(true);
        }
        let harmless = [
            "ALGORITHM",
            "LOCK",
            "FORCE",
            "AUTO_INCREMENT",
            "COMMENT",
            "ROW_FORMAT",
            "ORDER",
            "KEY_BLOCK_SIZE",
            "STATS_PERSISTENT",
            "STATS_AUTO_RECALC",
            "STATS_SAMPLE_PAGES",
            "ENABLE",
            "DISABLE",
            "WITH",
            "WITHOUT",
            "REORGANIZE",
            "TRUNCATE",
            "ANALYZE",
            "OPTIMIZE",
            "REBUILD",
            "COALESCE",
            "CHECK",
            "COMPRESSION",
            "ENCRYPTION",
            "MAX_ROWS",
            "MIN_ROWS",
            "AVG_ROW_LENGTH",
            "PACK_KEYS",
            "CHECKSUM",
            "TABLESPACE",
            "PAGE_COMPRESSED",
            "NOWAIT",
            "WAIT",
        ];
        Ok(words.left.is_empty() || harmless.iter().any(|w| words.eat(w)))
    }

    fn modify(&mut self, table: &str, name: &str, definition: &[Token]) -> Result<bool, String> {
        let (mut text, place, others) = self.column(name, definition)?;
        self.binary_collation(table, &mut text);
        let items = &mut self.table(table)?.items;
        let at = items
            .iter()
            .position(|i| i.kind == Kind::Column && i.name == name);
        let at = at.ok_or(format!(
            "column `{table}.{name}` is not known at this point"
        ))?;
        items[at].text = text;
        let key = items.iter().find(|i| i.kind == Kind::Primary);
        if key.is_some_and(|k| columns_of(&k.text).iter().any(|c| c == name)) {
            require(&mut items[at].text);
        }
        if let Some(place) = place {
            let item = items.remove(at);
            let to = match place {
                None => 0,
                Some(after) => {
                    let to = items
                        .iter()
                        .position(|i| i.kind == Kind::Column && i.name == after);
                    to.ok_or(format!("column `{after}` is not known at this point"))? + 1
                }
            };
            items.insert(to, item);
        }
        for item in others {
            self.push(table, item)?;
        }
        Ok(true)
    }

    /// `SET DEFAULT x` and `DROP DEFAULT`.
    fn set_default(&mut self, table: &str, column: &str, mut words: Words) -> Result<bool, String> {
        let set = words.eat("SET DEFAULT");
        if !set && !words.eat("DROP DEFAULT") {
            return Ok(false);
        }
        let item = self.column_mut(table, column)?;
        cut_default(&mut item.text);
        if set {
            item.text.push(word("DEFAULT"));
            // The parser wants an expression in parentheses.
            item.text.extend_from_slice(words.left);
        }
        Ok(true)
    }

    fn column_mut(&mut self, table: &str, column: &str) -> Result<&mut Item, String> {
        let items = &mut self.table(table)?.items;
        let item = items
            .iter_mut()
            .find(|i| i.kind == Kind::Column && i.name == column);
        item.ok_or(format!(
            "column `{table}.{column}` is not known at this point"
        ))
    }

    fn set_charset(
        &mut self,
        table: &str,
        charset: Option<String>,
        collation: Option<String>,
    ) -> Result<(), String> {
        let tail = &mut self.table(table)?.tail;
        // A collation alone brings its character set along.
        cut_charset(tail);
        let mut new = vec![];
        if let Some(charset) = charset {
            new.extend([word("DEFAULT"), word("CHARSET"), Token::Eq, word(&charset)]);
        }
        if let Some(collation) = collation {
            new.extend([word("COLLATE"), Token::Eq, word(&collation)]);
        }
        tail.splice(0..0, new);
        Ok(())
    }

    /// Writes the character set of the table to its columns, which keep it when
    /// the table gets another one.
    fn keep_charset(&mut self, table: &str) -> Result<(), String> {
        let default = self.rules.default_collation;
        let table = self.table(table)?;
        let words = Words { left: &table.tail };
        let after = |names: &[&str]| {
            let at = words.position(names)?;
            let mut rest = Words {
                left: &words.left[at + 1..],
            };
            rest.eat("SET");
            rest.eat_sign(&Token::Eq);
            rest.name()
        };
        let mut own = vec![];
        if let Some(collation) = after(&["COLLATE"]) {
            own.extend([word("COLLATE"), word(&collation)]);
        } else if let Some(charset) = after(&["CHARSET", "CHARACTER"]) {
            own.extend([word("CHARACTER"), word("SET"), word(&charset)]);
        } else {
            own.extend([word("COLLATE"), word(default)]);
        }
        let texts = [
            "CHAR",
            "VARCHAR",
            "TEXT",
            "TINYTEXT",
            "MEDIUMTEXT",
            "LONGTEXT",
            "ENUM",
            "SET",
        ];
        for item in table.items.iter_mut().filter(|i| i.kind == Kind::Column) {
            let is_text = texts
                .iter()
                .any(|t| item.text.first().is_some_and(|f| is(f, t)));
            let set = Words { left: &item.text }
                .position(&["COLLATE", "CHARSET", "CHARACTER"])
                .is_some();
            if is_text && !set {
                let mut words = Words {
                    left: &item.text[1..],
                };
                words.group();
                let at = item.text.len() - words.left.len();
                item.text.splice(at..at, own.clone());
            }
        }
        Ok(())
    }

    fn change_postgres(&mut self, table: &str, mut words: Words) -> Result<bool, String> {
        if words.eat("ALTER") {
            if words.eat("CONSTRAINT") {
                return Ok(true);
            }
            words.eat("COLUMN");
            let column = words.name().ok_or("no column")?;
            if words.eat("SET NOT NULL") {
                let item = self.column_mut(table, &column)?;
                cut_words(&mut item.text, &["NOT", "NULL"]);
                item.text.extend([word("NOT"), word("NULL")]);
                return Ok(true);
            }
            if words.eat("DROP NOT NULL") {
                cut_words(&mut self.column_mut(table, &column)?.text, &["NOT", "NULL"]);
                return Ok(true);
            }
            if words.clone().eat_any(&["SET DEFAULT", "DROP DEFAULT"]) {
                return self.set_default(table, &column, words);
            }
            if words.eat_any(&["SET DATA TYPE", "TYPE"]) {
                let end = words.position(&["USING"]).unwrap_or(words.left.len());
                let new = self.plain_type(&column, words.left[..end].to_vec());
                let item = self.column_mut(table, &column)?;
                let at =
                    Words { left: &item.text }.position(&["NOT", "NULL", "DEFAULT", "GENERATED"]);
                let rest = item.text.split_off(at.unwrap_or(item.text.len()));
                item.text = new;
                item.text.extend(rest);
                return Ok(true);
            }
            if words.eat("ADD GENERATED") {
                let item = self.column_mut(table, &column)?;
                item.text.push(word("GENERATED"));
                // The parser does not know all options of the sequence, such as its name.
                let end = words.left.iter().position(|t| *t == Token::LParen);
                let end = end.unwrap_or(words.left.len());
                item.text.extend_from_slice(&words.left[..end]);
                return Ok(true);
            }
            if words.eat_any(&["DROP IDENTITY", "DROP EXPRESSION"]) {
                let item = self.column_mut(table, &column)?;
                let at = item
                    .text
                    .iter()
                    .position(|t| is(t, "GENERATED"))
                    .unwrap_or(item.text.len());
                let required = Words {
                    left: &item.text[at..],
                }
                .has_all("NOT NULL");
                item.text.truncate(at);
                if required {
                    item.text.extend([word("NOT"), word("NULL")]);
                }
                return Ok(true);
            }
            // Storage, statistics, and options of an identity.
            return Ok(words.eat_any(&[
                "SET STATISTICS",
                "SET STORAGE",
                "SET COMPRESSION",
                "RESTART",
                "RESET",
                "SET GENERATED",
                "SET",
            ]));
        }
        if words.eat("SET SCHEMA") {
            let schema = words.left.first().cloned().ok_or("no schema")?;
            let last = self.table(table)?.path.last().cloned().ok_or("no name")?;
            self.rename(table, &[schema, Token::Period, last])?;
            return Ok(true);
        }
        if words.eat("ATTACH PARTITION") {
            let child = self.known(&mut words).ok_or("no partition")?;
            self.table(&child)?.parent = Some(table.to_string());
            // Indexes and keys that the child lacks are made.
            let from = self.table(table)?.clone();
            for item in from
                .items
                .into_iter()
                .filter(|i| !matches!(i.kind, Kind::Column | Kind::Check))
            {
                let there = |i: &Item| i.kind == item.kind && text(&i.text) == text(&item.text);
                if !self.table(&child)?.items.iter().any(there) {
                    self.push(
                        &child,
                        Item {
                            name: String::new(),
                            ..item
                        },
                    )?;
                }
            }
            let same = |i: &&Index| i.table == table;
            for index in self
                .indexes
                .iter()
                .filter(same)
                .cloned()
                .collect::<Vec<_>>()
            {
                let there = |i: &Index| {
                    i.table == child
                        && text(&i.text) == text(&index.text)
                        && i.unique >= index.unique
                };
                if !self.indexes.iter().any(there) {
                    let name = self.index_name(&child, &index.text);
                    self.add_index(Index {
                        name,
                        table: child.clone(),
                        ..index
                    });
                }
            }
            return Ok(true);
        }
        if words.eat("DETACH PARTITION") {
            let child = self.known(&mut words).ok_or("no partition")?;
            self.table(&child)?.parent = None;
            return Ok(true);
        }
        Ok(words.eat_any(&[
            "OWNER",
            "ENABLE",
            "DISABLE",
            "FORCE",
            "NO FORCE",
            "REPLICA",
            "CLUSTER",
            "SET WITHOUT",
            "SET LOGGED",
            "SET UNLOGGED",
            "SET TABLESPACE",
            "RESET",
            "VALIDATE",
        ]) || words.eat("SET") && words.left.first() == Some(&Token::LParen))
    }

    // ---- The result ----

    /// The schema as a script that `Catalog::read` takes.
    /// The schema as a dump, unless a table is left whose columns are not known.
    pub fn script(&self) -> Result<String, String> {
        if let Some(why) = self.unknown.values().next() {
            return Err(why.clone());
        }
        let mut out = String::new();
        let mut add = |line: String| {
            out.push_str(&crate::chunk::terminated(&line));
            out.push('\n');
        };
        let written = self.before.iter().filter(|b| !b.sql.is_empty());
        written.for_each(|b| add(b.sql.clone()));
        let postgres = self.rules.is_postgres();
        for table in &self.tables {
            let path = text(&table.path);
            let inside = |i: &&Item| i.kind == Kind::Column || !postgres;
            let shown = |i: &Item| match i.kind {
                Kind::Primary | Kind::Unique | Kind::Index if !postgres => {
                    self.line(&self.with_prefixes(i, &table.items))
                }
                _ => self.line(i),
            };
            let items: Vec<String> = table.items.iter().filter(inside).map(shown).collect();
            add(format!(
                "CREATE TABLE {path} (\n  {}\n) {}",
                items.join(",\n  "),
                text(&table.tail)
            ));
        }
        // Keys can refer to tables that come later.
        for table in self.tables.iter().filter(|_| postgres) {
            // A partition has the foreign keys of its parent without a word.
            let shown = |i: &&Item| match i.kind {
                Kind::Column => false,
                Kind::Foreign => table.parent.is_none(),
                _ => true,
            };
            for item in table.items.iter().filter(shown) {
                add(format!(
                    "ALTER TABLE {} ADD {}",
                    text(&table.path),
                    self.line(item)
                ));
            }
        }
        for table in self.tables.iter().filter(|_| postgres) {
            let parent = self
                .tables
                .iter()
                .find(|t| Some(&t.name) == table.parent.as_ref());
            if let Some(parent) = parent {
                let (parent, child) = (text(&parent.path), text(&table.path));
                add(format!(
                    "ALTER TABLE {parent} ATTACH PARTITION {child} DEFAULT"
                ));
            }
        }
        let materialized = |v: &&(String, String)| v.1.to_uppercase().contains("MATERIALIZED");
        self.views.iter().for_each(|v| add(v.1.clone()));
        for index in &self.indexes {
            let path = self
                .tables
                .iter()
                .find(|t| t.name == index.table)
                .map(|t| text(&t.path));
            let view = self
                .views
                .iter()
                .filter(materialized)
                .find(|v| v.0 == index.table);
            let Some(path) = path.or(view.map(|v| self.view_path(&v.0))) else {
                continue;
            };
            let unique = if index.unique { "UNIQUE " } else { "" };
            let name = spell(&self.quoted(&index.name));
            add(format!(
                "CREATE {unique}INDEX {name} ON {path} {}",
                text(&index.text)
            ));
        }
        self.after.iter().for_each(|a| add(a.clone()));
        Ok(out)
    }

    fn view_path(&self, name: &str) -> String {
        let parts = name.split('.').map(|p| spell(&self.quoted(p)));
        parts.collect::<Vec<_>>().join(".")
    }

    /// An index can hold the start of a text. That goes with the type of the column.
    fn with_prefixes(&self, index: &Item, items: &[Item]) -> Item {
        let Some(group) = (Words { left: &index.text }).group() else {
            return index.clone();
        };
        let mut parts: Vec<Vec<Token>> = vec![];
        for part in group.parts() {
            let mut rest = part.clone();
            let column = rest
                .name()
                .and_then(|n| items.iter().find(|i| i.kind == Kind::Column && i.name == n));
            let mut new = part.left.to_vec();
            if let Some(column) = column {
                let long = is_long(&column.text);
                let short = ["CHAR", "VARCHAR", "BINARY", "VARBINARY"]
                    .iter()
                    .any(|t| is(&column.text[0], t));
                let at = part.left.len() - rest.left.len();
                let number = |tokens: &[Token]| match tokens {
                    [Token::LParen, Token::Number(n, _), Token::RParen, ..] => {
                        n.parse::<u32>().ok()
                    }
                    _ => None,
                };
                let prefix = number(rest.left);
                let whole = short
                    && number(&column.text[1..])
                        .zip(prefix)
                        .is_some_and(|(size, prefix)| prefix >= size);
                if prefix.is_some() && (!long && !short || whole) {
                    new.drain(at..at + 3);
                } else if prefix.is_none() && long && index.kind == Kind::Index {
                    // MariaDB takes as much as fits into 3072 bytes. A unique index
                    // holds a hash of the whole text instead.
                    let size = [
                        Token::LParen,
                        Token::Number("768".into(), false),
                        Token::RParen,
                    ];
                    new.splice(at..at, size);
                }
            }
            parts.push(new);
        }
        let end = index.text.len() - {
            let mut words = Words { left: &index.text };
            words.group();
            words.left.len()
        };
        let mut text = vec![Token::LParen];
        text.extend(parts.join(&Token::Comma));
        text.push(Token::RParen);
        text.extend_from_slice(&index.text[end..]);
        Item {
            text,
            ..index.clone()
        }
    }

    fn line(&self, item: &Item) -> String {
        let name = spell(&self.quoted(&item.name));
        let body = text(&item.text);
        let mysql = self.rules.is_mysql();
        match item.kind {
            Kind::Column => format!("{name} {body}"),
            Kind::Primary if mysql => format!("PRIMARY KEY {body}"),
            Kind::Primary => format!("CONSTRAINT {name} PRIMARY KEY {body}"),
            Kind::Unique if mysql => format!("UNIQUE KEY {name} {body}"),
            Kind::Unique => format!("CONSTRAINT {name} UNIQUE {body}"),
            Kind::Index => format!("KEY {name} {body}"),
            Kind::Foreign => format!("CONSTRAINT {name} FOREIGN KEY {body}"),
            Kind::Check => format!("CONSTRAINT {name} CHECK {body}"),
            Kind::Other if mysql => {
                let (kind, rest) = item.text.split_at(1);
                format!("{} KEY {name} {}", text(kind), text(rest))
            }
            Kind::Other => format!("CONSTRAINT {name} {body}"),
        }
    }
}

/// The number in the parentheses behind a type of one word, and how many tokens that takes.
fn length_of(tokens: &[Token]) -> (Option<u64>, usize) {
    match tokens {
        [_, Token::LParen, Token::Number(n, _), Token::RParen, ..] => (n.parse().ok(), 3),
        _ => (None, 0),
    }
}

/// Replaces a type of several words, and returns whether it was there.
fn replace_type(tokens: &mut Vec<Token>, names: &[(&str, &str)]) {
    for (from, to) in names {
        let mut words = Words { left: tokens };
        if words.eat(from) {
            let mut new: Vec<Token> = to.split(' ').map(word).collect();
            new.extend_from_slice(words.left);
            *tokens = new;
            return;
        }
    }
}

fn with_length(tokens: &mut Vec<Token>, sizes: &str) {
    let mut own = vec![Token::LParen];
    for (i, size) in sizes.split(',').enumerate() {
        if i > 0 {
            own.push(Token::Comma);
        }
        own.push(Token::Number(size.to_string(), false));
    }
    own.push(Token::RParen);
    let (_, old) = length_of(tokens);
    tokens.splice(1..1 + old, own);
}

/// What `pg_dump` writes for a type.
fn postgres_type(tokens: &mut Vec<Token>) {
    if tokens.first().is_some_and(|t| is_name(t, "bpchar")) && length_of(tokens).0.is_some() {
        tokens[0] = word("character");
    }
    let array = Words { left: tokens }.position(&["ARRAY"]);
    if let Some(at) = array.filter(|at| *at > 0) {
        tokens.splice(at..=at, [Token::LBracket, Token::RBracket]);
    }
    // Sizes and further dimensions are forgotten.
    if let Some(at) = tokens.iter().position(|t| *t == Token::LBracket) {
        let number = |t: &Token| matches!(t, Token::Number(..));
        let sign = |t: &Token| [Token::LBracket, Token::RBracket].contains(t);
        let end = tokens[at..].iter().position(|t| !number(t) && !sign(t));
        let end = end.map_or(tokens.len(), |n| at + n);
        tokens.splice(at..end, [Token::LBracket, Token::RBracket]);
    }
    let names = [
        ("NATIONAL CHARACTER VARYING", "character varying"),
        ("NATIONAL CHAR VARYING", "character varying"),
        ("CHARACTER VARYING", "character varying"),
        ("CHARACTER CHARACTER", "character"),
        ("CHAR VARYING", "character varying"),
        ("NATIONAL CHARACTER", "character"),
        ("NATIONAL CHAR", "character"),
        ("NCHAR", "character"),
        ("VARBIT", "bit varying"),
        ("DEC", "numeric"),
    ];
    replace_type(tokens, &names);
    let Some(first) = tokens.first() else {
        return;
    };
    let bare = tokens.get(1) != Some(&Token::LParen);
    let varying = tokens.get(1).is_some_and(|t| is(t, "VARYING"));
    match length_of(tokens) {
        (size, length) if is(first, "FLOAT") => {
            let new: &[&str] = match size {
                Some(1..=24) => &["real"],
                _ => &["double", "precision"],
            };
            tokens.splice(..=length, new.iter().map(|w| word(w)));
        }
        (Some(size), _) if is(first, "NUMERIC") => with_length(tokens, &format!("{size},0")),
        _ if (is(first, "CHARACTER") || is(first, "BIT")) && bare && !varying => {
            with_length(tokens, "1");
        }
        _ => {}
    }
}

/// What `SHOW CREATE TABLE` writes for a type.
fn mysql_type(tokens: &mut Vec<Token>, maria: bool) {
    let national = ["NATIONAL", "NCHAR", "NVARCHAR"];
    let national = tokens
        .first()
        .is_some_and(|t| national.iter().any(|n| is(t, n)));
    let names = [
        ("NATIONAL CHARACTER VARYING", "varchar"),
        ("NATIONAL CHAR VARYING", "varchar"),
        ("NATIONAL VARCHAR", "varchar"),
        ("NATIONAL CHARACTER", "char"),
        ("NATIONAL CHAR", "char"),
        ("NCHAR VARYING", "varchar"),
        ("NCHAR VARCHAR", "varchar"),
        ("NVARCHAR", "varchar"),
        ("NCHAR", "char"),
        ("CHAR VARYING", "varchar"),
        ("VARCHARACTER", "varchar"),
        ("LONG VARBINARY", "mediumblob"),
        ("LONG VARCHAR", "mediumtext"),
        ("LONG", "mediumtext"),
        ("FIXED", "decimal"),
        ("FLOAT4", "float"),
        ("FLOAT8", "double"),
        ("DOUBLE PRECISION", "double"),
        ("INT1", "tinyint"),
        ("INT2", "smallint"),
        ("INT3", "mediumint"),
        ("MIDDLEINT", "mediumint"),
        ("INT4", "int"),
        ("INT8", "bigint"),
    ];
    replace_type(tokens, &names);
    // The parser knows only one of the two ways to write it.
    if let Some(at) = tokens.iter().position(|t| is(t, "CHARSET")) {
        tokens.splice(at..=at, ["CHARACTER", "SET"].map(word));
    }
    if let Some(at) = tokens.iter().position(|t| is(t, "ASCII")) {
        tokens.splice(at..=at, ["CHARACTER", "SET", "latin1"].map(word));
    }
    let Some(first) = tokens.first().cloned() else {
        return;
    };
    let any = |names: &[&str]| names.iter().any(|n| is(&first, n));
    let bare = tokens.get(1) != Some(&Token::LParen);
    let (size, length) = length_of(tokens);
    // A size picks the smallest type that holds it.
    let fitting = |bytes: u64| match bytes {
        0..=255 => "tiny",
        256..=65_535 => "",
        65_536..=16_777_215 => "medium",
        _ => "long",
    };
    if any(&["DECIMAL"]) {
        match size {
            Some(0) => with_length(tokens, "10,0"),
            Some(size) => with_length(tokens, &format!("{size},0")),
            None if bare => with_length(tokens, "10,0"),
            None => {}
        }
    } else if any(&["CHAR", "BINARY", "BIT"]) && bare {
        with_length(tokens, "1");
    } else if any(&["DATETIME", "TIMESTAMP", "TIME"]) && size == Some(0) || any(&["YEAR"]) && !maria
    {
        tokens.drain(1..=length);
    } else if any(&["FLOAT"]) && size.is_some() {
        let name = if size > Some(24) { "double" } else { "float" };
        tokens.splice(..=length, [word(name)]);
    } else if any(&["TEXT", "BLOB"])
        && let Some(size) = size
    {
        let charset = charset_of(tokens).unwrap_or("utf8mb4".into());
        let letters = if any(&["TEXT"]) {
            width_of(&charset) as u64
        } else {
            1
        };
        let kind = if any(&["TEXT"]) { "text" } else { "blob" };
        let name = format!("{}{kind}", fitting(size * letters));
        tokens.splice(..=length, [word(&name)]);
    } else if any(&["TINYINT", "SMALLINT", "MEDIUMINT", "INT", "BIGINT"]) && !maria {
        let has = |w: &str| tokens.iter().any(|t| is(t, w));
        if has("ZEROFILL") {
            let widths = [
                ("TINYINT", 3),
                ("SMALLINT", 5),
                ("MEDIUMINT", 8),
                ("INT", 10),
                ("BIGINT", 20),
            ];
            let width = widths.iter().find(|(n, _)| any(&[n])).map_or(10, |w| w.1);
            let unsigned = has("UNSIGNED");
            if size.is_none() {
                with_length(tokens, &width.to_string());
            }
            if !unsigned {
                tokens.insert(4, word("unsigned"));
            }
        } else if size.is_some() && !(any(&["TINYINT"]) && size == Some(1) && !has("UNSIGNED")) {
            // `tinyint(1)` is the only width that is still shown.
            tokens.drain(1..=length);
        }
    }
    let text = [
        "CHAR",
        "VARCHAR",
        "TINYTEXT",
        "TEXT",
        "MEDIUMTEXT",
        "LONGTEXT",
    ];
    if !text.iter().any(|n| is(&tokens[0], n)) {
        return;
    }
    // Attributes stand right behind the type.
    let at = 1 + length_of(tokens).1;
    if national {
        tokens.splice(at..at, ["CHARACTER", "SET", "utf8mb3"].map(word));
    }
    if tokens.get(at).is_some_and(|t| is(t, "BYTE")) {
        tokens.remove(at);
        let binary = match tokens[0].to_string().to_uppercase().as_str() {
            "CHAR" => "binary",
            "VARCHAR" => "varbinary",
            "TINYTEXT" => "tinyblob",
            "TEXT" => "blob",
            "MEDIUMTEXT" => "mediumblob",
            _ => "longblob",
        };
        tokens[0] = word(binary);
    }
}

/// MariaDB still shows how wide an integer is.
fn show_width(tokens: &mut Vec<Token>) {
    let widths = [
        ("TINYINT", 4),
        ("SMALLINT", 6),
        ("MEDIUMINT", 9),
        ("INT", 11),
        ("BIGINT", 20),
    ];
    let Some((name, width)) = widths
        .iter()
        .find(|(n, _)| tokens.first().is_some_and(|t| is(t, n)))
    else {
        return;
    };
    if tokens.get(1) == Some(&Token::LParen) {
        return;
    }
    let unsigned = tokens
        .iter()
        .any(|t| is(t, "UNSIGNED") || is(t, "ZEROFILL"));
    let width = width - i32::from(unsigned && *name != "BIGINT");
    let shown = [
        Token::LParen,
        Token::Number(width.to_string(), false),
        Token::RParen,
    ];
    tokens.splice(1..1, shown);
}

/// Finds a name whatever its case, with or without a schema.
fn goes_by(own: &str, name: &str) -> bool {
    last_part(own).eq_ignore_ascii_case(last_part(name))
}

impl Known for Replay {
    fn answer(&self, sql: &str) -> Option<String> {
        self.asked_for(sql)
    }

    fn has_table(&self, name: &str) -> bool {
        self.tables.iter().any(|t| goes_by(&t.name, name))
    }

    fn has_view(&self, name: &str) -> bool {
        self.views.iter().any(|v| goes_by(&v.0, name))
    }

    fn has_column(&self, table: &str, column: &str) -> bool {
        let tables = self.tables.iter().filter(|t| goes_by(&t.name, table));
        let mut items = tables.flat_map(|t| &t.items);
        items.any(|i| i.kind == Kind::Column && i.name.eq_ignore_ascii_case(column))
    }

    fn has_key(&self, table: Option<&str>, name: &str) -> bool {
        let of = |own: &str| table.is_none_or(|t| goes_by(own, t));
        let tables = self.tables.iter().filter(|t| of(&t.name));
        let mut items = tables.flat_map(|t| &t.items);
        items.any(|i| i.kind != Kind::Column && i.name.eq_ignore_ascii_case(name))
            || self
                .indexes
                .iter()
                .any(|i| of(&i.table) && i.name.eq_ignore_ascii_case(name))
    }

    fn has_index_on(&self, table: &str, columns: &[String]) -> bool {
        let on = |text: &[Token]| {
            let own = columns_of(text);
            own.len() == columns.len()
                && own
                    .iter()
                    .zip(columns)
                    .all(|(a, b)| a.eq_ignore_ascii_case(b))
        };
        let tables = self.tables.iter().filter(|t| goes_by(&t.name, table));
        let mut items = tables.flat_map(|t| &t.items);
        let keys = [Kind::Primary, Kind::Unique, Kind::Index];
        items.any(|i| keys.contains(&i.kind) && on(&i.text))
            || self
                .indexes
                .iter()
                .any(|i| goes_by(&i.table, table) && on(&i.text))
    }

    fn primary_key(&self, table: &str) -> Option<String> {
        let tables = self.tables.iter().filter(|t| goes_by(&t.name, table));
        let mut items = tables.flat_map(|t| &t.items);
        let key = items.find(|i| i.kind == Kind::Primary);
        key.map(|i| i.name.clone())
    }

    fn foreign_keys(&self, table: &str) -> Vec<String> {
        let tables = self.tables.iter().filter(|t| goes_by(&t.name, table));
        let items = tables.flat_map(|t| &t.items);
        let keys = items.filter(|i| i.kind == Kind::Foreign);
        keys.map(|i| i.name.clone()).collect()
    }
}

/// Servers do not follow the order in a statement: what goes makes room for what
/// comes, and a new column is there before its default changes.
fn pass(words: &Words, postgres: bool) -> u8 {
    let mut words = words.clone();
    if words.eat("DROP") {
        return 0;
    }
    if words.eat("ADD") {
        return if is_constraint(&words, postgres) {
            5
        } else {
            3
        };
    }
    if !words.eat("ALTER") {
        // The character set of the table counts for the columns that come along.
        let sets = ["DEFAULT", "CHARACTER", "CHARSET", "COLLATE", "CONVERT"];
        if words.eat_any(&sets) {
            return 1;
        }
        // Columns that get a place get it in the order of the statement.
        let moves = words.position(&["FIRST", "AFTER"]).is_some();
        return if moves { 3 } else { 2 };
    }
    words.eat("COLUMN");
    words.name();
    match postgres {
        true if words.eat("DROP") => 0,
        true if words.eat_any(&["TYPE", "SET DATA TYPE"]) => 1,
        _ => 4,
    }
}

/// Whether a column is of a type that an index holds only the start of.
fn is_long(tokens: &[Token]) -> bool {
    let types = [
        "TEXT",
        "TINYTEXT",
        "MEDIUMTEXT",
        "LONGTEXT",
        "BLOB",
        "TINYBLOB",
        "MEDIUMBLOB",
        "LONGBLOB",
    ];
    types
        .iter()
        .any(|t| tokens.first().is_some_and(|f| is(f, t)))
}

/// Whether a change concerns a column or a key, which partitions share.
fn changes_column(words: &Words) -> bool {
    let mut words = words.clone();
    if words.eat("RENAME") {
        return !words.clone().eat("TO") && !words.eat("CONSTRAINT");
    }
    if words.eat("ADD") {
        words.eat("CONSTRAINT");
        return true;
    }
    if words.eat("DROP") {
        return !words.eat("CONSTRAINT");
    }
    words.eat("ALTER") && !words.eat("CONSTRAINT")
}

/// Bytes that a character can take.
fn width_of(charset: &str) -> u32 {
    match charset.split('_').next().unwrap_or_default() {
        "utf8mb4" | "utf16" | "utf16le" | "utf32" | "gb18030" => 4,
        "utf8" | "utf8mb3" | "ujis" | "eucjpms" => 3,
        "ucs2" | "gbk" | "big5" | "sjis" | "cp932" | "euckr" | "gb2312" => 2,
        _ => 1,
    }
}

/// The character set or the collation that options name.
fn charset_of(tokens: &[Token]) -> Option<String> {
    let words = Words { left: tokens };
    let at = words.position(&["CHARSET", "CHARACTER", "COLLATE"])?;
    let mut rest = Words {
        left: &tokens[at + 1..],
    };
    rest.eat("SET");
    rest.eat_sign(&Token::Eq);
    rest.name()
}

/// Whether a part of CREATE TABLE is no column.
fn is_constraint(words: &Words, postgres: bool) -> bool {
    let starts = [
        "CONSTRAINT",
        "PRIMARY KEY",
        "UNIQUE",
        "FOREIGN KEY",
        "CHECK",
        "EXCLUDE",
    ];
    // Elsewhere these are names of columns, which `pg_dump` does not quote.
    let mysql = ["INDEX", "KEY", "FULLTEXT", "SPATIAL"];
    let mut words = words.clone();
    starts.iter().any(|s| words.eat(s)) || !postgres && words.eat_any(&mysql)
}

/// The schema in front of the name of a table, or nothing for the default one.
fn schema_part(name: &str) -> &str {
    name.rsplit_once('.').map_or("", |(schema, _)| schema)
}

/// The name of a table without its schema.
fn last_part(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

/// The columns in the first parentheses. Expressions are left out.
fn columns_of(tokens: &[Token]) -> Vec<String> {
    let Some(open) = tokens.iter().position(|t| *t == Token::LParen) else {
        return vec![];
    };
    let group = Words {
        left: &tokens[open..],
    }
    .group();
    group.map_or(vec![], |g| g.columns())
}

/// Leading columns that are in the index as a whole.
/// Those in descending order serve a foreign key only in MariaDB.
fn whole_columns(tokens: &[Token], descending: bool) -> Vec<String> {
    let group = Words { left: tokens }.group();
    let parts = group.map_or(vec![], |g| g.parts());
    let plain = parts.into_iter().map_while(|mut p| {
        let name = p.name()?;
        let whole = p.left.first() != Some(&Token::LParen);
        (whole && (descending || !p.has("DESC"))).then_some(name)
    });
    plain.collect()
}

/// Takes a column out of a list. False if nothing is left.
fn without_column(tokens: &mut Vec<Token>, column: &str) -> bool {
    let Some(open) = tokens.iter().position(|t| *t == Token::LParen) else {
        return true;
    };
    let mut words = Words {
        left: &tokens[open..],
    };
    let Some(group) = words.group() else {
        return true;
    };
    let kept: Vec<&[Token]> = group
        .parts()
        .iter()
        .filter(|p| Words { left: p.left }.name().as_deref() != Some(column))
        .map(|p| p.left)
        .collect();
    if kept.is_empty() {
        return false;
    }
    let mut new = tokens[..=open].to_vec();
    new.extend(kept.join(&Token::Comma));
    new.push(Token::RParen);
    new.extend_from_slice(words.left);
    *tokens = new;
    true
}

/// Makes a column NOT NULL.
fn require(tokens: &mut Vec<Token>) {
    if !(Words { left: tokens }).has_all("NOT NULL") {
        cut_words(tokens, &["NULL"]);
        tokens.extend([word("NOT"), word("NULL")]);
    }
}

fn cut_words(tokens: &mut Vec<Token>, wanted: &[&str]) {
    let at = tokens
        .windows(wanted.len())
        .position(|w| w.iter().zip(wanted).all(|(t, w)| is(t, w)));
    if let Some(at) = at {
        tokens.drain(at..at + wanted.len());
    }
}

/// Cuts `DEFAULT x`, up to the next option of the column.
fn cut_default(tokens: &mut Vec<Token>) {
    let Some(at) = (Words { left: tokens }).position(&["DEFAULT"]) else {
        return;
    };
    let rest = Words {
        left: &tokens[at + 2..],
    };
    let next = [
        "NOT",
        "NULL",
        "COMMENT",
        "GENERATED",
        "COLLATE",
        "ON",
        "AUTO_INCREMENT",
        "CHECK",
        "INVISIBLE",
    ];
    let end = rest.position(&next).map_or(tokens.len(), |n| at + 2 + n);
    tokens.drain(at..end);
}

/// Cuts the character set and the collation from a column or from table options.
fn cut_charset(tokens: &mut Vec<Token>) {
    while let Some(at) = (Words { left: tokens }).position(&["CHARSET", "CHARACTER", "COLLATE"]) {
        let mut words = Words {
            left: &tokens[at + 1..],
        };
        words.eat("SET");
        words.eat_sign(&Token::Eq);
        words.name();
        let end = tokens.len() - words.left.len();
        let start = at - usize::from(at > 0 && is(&tokens[at - 1], "DEFAULT"));
        tokens.drain(start..end);
    }
}
