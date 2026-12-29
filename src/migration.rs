//! What a migration does to a database in use: which statements keep others from
//! writing to a table or reading it, and for how long, as far as that depends on
//! the number of rows. The rules are those of InnoDB and PostgreSQL, as seen in
//! `scripts/fuzz_migration.py`, which compares them with real servers.

use crate::analyze::{Diagnostic, Severity};
use crate::catalog::{Catalog, Column, Index, Table, TypeClass, read_table};
use crate::chunk::{
    Chunk, delimited, spell, split_definitions, without_commands, without_routines,
};
use crate::ignore::Ignores;
use crate::liquibase::Known;
use crate::plan::Loc;
use crate::replay::Replay;
use crate::rules::{Engine, Rules};
use crate::suggest;
use crate::words::{Words, is, is_name};
use serde::Serialize;
use sqlparser::ast::Statement;
use sqlparser::tokenizer::Token;
use std::collections::{BTreeSet, HashMap};

#[derive(Debug, Clone, Serialize)]
pub struct Finding {
    pub loc: Loc,
    pub sql: String,
    pub problems: Vec<Diagnostic>,
}

/// What others can still do while a statement works through all rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    /// Everything. The table is rebuilt, though.
    Rebuild,
    /// Only reading.
    Read,
    Nothing,
}

struct Effect {
    level: Level,
    /// Such as "while it is copied".
    during: &'static str,
    why: String,
    advice: Option<String>,
    /// Another table that is held as well.
    also: Option<String>,
}

const COPIED: &str = "while it is copied";
const REWRITTEN: &str = "while it is rewritten";
const CHECKED: &str = "while all rows are checked";
const INDEXED: &str = "while the index is built";

fn effect(level: Level, during: &'static str, why: impl Into<String>) -> Effect {
    Effect {
        level,
        during,
        why: why.into(),
        advice: None,
        also: None,
    }
}

impl Effect {
    fn advice(self, advice: impl Into<String>) -> Effect {
        Effect {
            advice: Some(advice.into()),
            ..self
        }
    }
}

/// Follows a schema through its migrations.
pub struct Migrations<'a> {
    schema: Catalog,
    ignores: &'a Ignores,
    /// Made by these migrations, so nobody uses them and they are empty.
    fresh: BTreeSet<String>,
    /// `foreign_key_checks` of MySQL.
    checks_keys: bool,
    /// Whether writes go on while a table is copied, as in MariaDB from 11.2 on.
    copies_online: bool,
    /// The same schema, to follow what scripts do inside, once there are some.
    replay: Option<Replay>,
    /// Statements that wait for everyone who uses their table, without a limit.
    waiting: Vec<Finding>,
    /// The file that is read, and whether it has set a limit.
    limited: (String, bool),
    /// How often each statement has run before.
    known: HashMap<String, usize>,
}

/// Whether a statement sets the time to wait for a lock, and if so whether it is limited.
fn limit_in(tokens: &[Token], name: &str) -> Option<bool> {
    let mut words = Words { left: tokens };
    let sets = words.eat_any(&["SET", "RESET", "SELECT", "ALTER ROLE", "ALTER DATABASE"]);
    let text = words.text().to_lowercase();
    let after = text.split(name).nth(1).filter(|_| sets)?;
    let value = after.trim_start_matches(|c: char| !c.is_alphanumeric() && c != '-');
    let value = value.strip_prefix("to ").unwrap_or(value);
    let digits: String = value
        .trim_start_matches('\'')
        .trim()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    // Zero is no limit in PostgreSQL. A variable can be anything, so it counts as one.
    let none = value.is_empty() || value.starts_with("default") || digits.parse() == Ok(0);
    Some(!none)
}

/// Whether a statement can run others.
fn is_script(chunk: &Chunk) -> bool {
    let starts = ["DO", "CALL", "EXECUTE", "SELECT"];
    starts.iter().any(|w| chunk.starts_with(&[w]))
}

/// The text without names of databases, which differ between two test runs.
fn plain_text(chunk: &Chunk) -> String {
    let code = chunk.code();
    let mut words: Vec<String> = vec![];
    let mut tokens = code.iter().peekable();
    while let Some(token) = tokens.next() {
        if matches!(token, Token::Word(_)) && tokens.next_if(|t| **t == Token::Period).is_some() {
            continue;
        }
        words.push(match token {
            Token::Word(w) => w.value.to_lowercase(),
            other => other.to_string(),
        });
    }
    words.join(" ")
}

/// Whether the server that wrote this dump copies tables without blocking writes.
fn copies_online(dump: &str, rules: &Rules) -> bool {
    if rules.engine != Engine::MariaDb {
        return false;
    }
    // `-- Server version	11.4.2-MariaDB-ubu2404`
    let line = dump
        .lines()
        .take(50)
        .find_map(|l| l.strip_prefix("-- Server version"));
    let mut numbers = line.unwrap_or_default().trim().split('.');
    let mut next = || numbers.next()?.parse::<u32>().ok();
    match (next(), next()) {
        (Some(major), Some(minor)) => (major, minor) >= (11, 2),
        _ => true,
    }
}

impl<'a> Migrations<'a> {
    /// `dump` is the schema before the migrations.
    pub fn new(
        dump: &str,
        rules: &'static Rules,
        ignores: &'a Ignores,
    ) -> Result<Migrations<'a>, String> {
        Migrations::from(dump, Catalog::read(dump, rules)?, ignores)
    }

    /// Like `new`, with the dump as it was read.
    pub fn from(
        dump: &str,
        schema: Catalog,
        ignores: &'a Ignores,
    ) -> Result<Migrations<'a>, String> {
        let rules = schema.rules;
        if rules.is_sqlite() {
            return Err(format!(
                "migrations of {} are not supported yet",
                rules.name
            ));
        }
        Ok(Migrations {
            schema,
            ignores,
            fresh: BTreeSet::new(),
            checks_keys: true,
            copies_online: copies_online(dump, rules),
            replay: None,
            waiting: vec![],
            limited: (String::new(), false),
            known: HashMap::new(),
        })
    }

    /// Notes statements that the schema has gone through already, as a log shows them.
    pub fn know(&mut self, sql: &str) -> Result<(), String> {
        for chunk in split_definitions(sql, self.schema.rules)? {
            *self.known.entry(plain_text(&chunk)).or_default() += 1;
        }
        Ok(())
    }

    /// Whether one of these texts has scripts that decide what to do, such as `DO` blocks.
    pub fn has_scripts(sql: &str) -> bool {
        let sql = sql.to_lowercase();
        let signs = [
            "do $",
            "do '",
            "do language",
            "procedure",
            "function",
            "prepare ",
            "execute",
        ];
        signs.iter().any(|w| sql.contains(w))
    }

    /// Checks what scripts do inside as well. `dump` is the schema before the migrations.
    pub fn follow(&mut self, dump: &str) -> Result<(), String> {
        let mut replay = Replay::new(self.schema.rules)?;
        replay.read(dump)?;
        self.replay = Some(replay);
        Ok(())
    }

    /// Reads the next migration and returns its statements that are a problem.
    pub fn read(&mut self, sql: &str, file: &str) -> Result<Vec<Finding>, String> {
        let mut found = vec![];
        let mut sql = without_undo(sql);
        if self.schema.rules.is_postgres() {
            sql = without_commands(&sql);
        } else if self.schema.rules.is_mysql() && self.replay.is_none() {
            sql = without_routines(&sql).0;
        } else if self.schema.rules.is_mysql() {
            for (line, part, whole) in delimited(&sql) {
                let replay = self.replay.as_mut().filter(|_| whole);
                if !replay.is_some_and(|r| r.routine(&part)) {
                    self.chunks(&part, line as u64, file, &mut found)?;
                }
            }
            return Ok(found);
        } else if self.schema.rules.is_oracle() {
            sql = without_blocks(&sql);
        } else if self.schema.rules.is_sqlserver() {
            sql = with_semicolons(&sql);
        }
        self.chunks(&sql, 0, file, &mut found)?;
        Ok(found)
    }

    /// `before` is the number of lines in front of these statements.
    fn chunks(
        &mut self,
        sql: &str,
        before: u64,
        file: &str,
        found: &mut Vec<Finding>,
    ) -> Result<(), String> {
        for chunk in split_definitions(sql, self.schema.rules)? {
            if chunk.starts_with(&["SET"]) {
                // A setting holds each time.
            } else if let Some(count) = self.known.get_mut(&plain_text(&chunk))
                && *count > 0
            {
                *count -= 1;
                continue;
            }
            let loc = Loc {
                file: file.to_string(),
                line: chunk.line + before,
            };
            self.note_wait(&chunk, &loc);
            let problems = self.statement(&chunk);
            self.keep(&chunk, &loc, problems, found);
            let Some(replay) = &mut self.replay else {
                continue;
            };
            match replay.follow(&chunk.text()) {
                Ok((ran, guessed)) => {
                    for sql in ran {
                        for inner in split_definitions(&sql, self.schema.rules)? {
                            self.note_wait(&inner, &loc);
                            let mut problems = self.statement(&inner);
                            for problem in problems.iter_mut().filter(|_| guessed) {
                                let note = "it depends on what only a server can tell";
                                problem.notes.push(note.into());
                            }
                            self.keep(&inner, &loc, problems, found);
                        }
                    }
                }
                Err(e) if is_script(&chunk) => {
                    let why = e.strip_prefix("line 1: ").unwrap_or(&e).to_string();
                    let unclear = Diagnostic {
                        severity: Severity::Unknown,
                        code: "unclear-script",
                        message: "what this script does to tables is not checked".into(),
                        notes: vec![why],
                        tables: BTreeSet::new(),
                        ignored: None,
                        suggestion: None,
                    };
                    self.keep(&chunk, &loc, vec![unclear], found);
                }
                // Others were checked already.
                Err(_) => {}
            }
        }
        Ok(())
    }

    /// The first statement that can make all queries on its table wait, if nothing limits
    /// that. A limit can also come with the connection, so this is only worth one note.
    pub fn waiting(&self) -> Option<Finding> {
        let mut open = self
            .waiting
            .iter()
            .filter(|f| f.problems[0].ignored.is_none());
        let mut first = open.next().or(self.waiting.first())?.clone();
        let more = open.count();
        if more > 0 {
            let note = match more {
                1 => "one more statement here waits like this".to_string(),
                n => format!("{n} more statements here wait like this"),
            };
            first.problems[0].notes.push(note);
        }
        Some(first)
    }

    fn note_wait(&mut self, chunk: &Chunk, loc: &Loc) {
        if self.limited.0 != loc.file {
            self.limited = (loc.file.clone(), false);
        }
        let postgres = self.rules().is_postgres();
        if !postgres && !self.rules().is_mysql() {
            return;
        }
        let name = if postgres {
            "lock_timeout"
        } else {
            "lock_wait_timeout"
        };
        let tokens = chunk.code();
        if let Some(limit) = limit_in(&tokens, name) {
            self.limited.1 = limit;
            return;
        }
        let own = ["NOWAIT", "WAIT"];
        let own = tokens.iter().any(|t| own.iter().any(|w| is(t, w)));
        let Some(table) = self
            .stops_readers(&tokens)
            .filter(|_| !self.limited.1 && !own)
        else {
            return;
        };
        // What is new or not known has no users yet.
        if self.fresh.contains(&table) || self.schema.table(&table).is_none() {
            return;
        }
        let set = match postgres {
            true => "put SET lock_timeout = '5s' in front of it, and run it again if it gives up",
            false => {
                "put SET SESSION lock_wait_timeout = 5 in front of it, and run it again if it gives up"
            }
        };
        let mut problems = vec![Diagnostic {
            severity: Severity::Info,
            code: "waits-for-lock",
            message: format!("queries on `{table}` can pile up behind this"),
            notes: vec![
                format!(
                    "it waits for every open transaction that has read `{table}`, and all later queries wait behind it"
                ),
                set.into(),
            ],
            tables: BTreeSet::from([table]),
            ignored: None,
            suggestion: None,
        }];
        // MariaDB gives up after a day.
        if self.rules().engine == Engine::MySql {
            problems[0].notes.insert(
                1,
                "it only gives up after a year if nobody changed that".into(),
            );
        }
        self.ignores
            .mark_text(None, &chunk.fingerprint(), &mut problems);
        self.waiting.push(Finding {
            loc: loc.clone(),
            sql: chunk.without_heading(),
            problems,
        });
    }

    /// The table that nobody can read while the statement waits for its turn. Measured with
    /// an open transaction that had read the table.
    fn stops_readers(&self, tokens: &[Token]) -> Option<String> {
        let postgres = self.rules().is_postgres();
        let mut words = Words { left: tokens };
        if words.eat("DROP INDEX") {
            if words.eat("CONCURRENTLY") {
                return None;
            }
            words.eat("IF EXISTS");
            let (schema, index) = words.path()?;
            return match words.eat("ON") {
                true => self.table_name(&mut words),
                false => self.table_of_index(schema.as_deref(), &index),
            };
        }
        if words.eat("TRUNCATE") {
            words.eat("TABLE");
            words.eat("ONLY");
            return self.table_name(&mut words);
        }
        if !postgres {
            let mut index = words.clone();
            if index.eat("CREATE") {
                index.eat_any(&["UNIQUE", "FULLTEXT", "SPATIAL"]);
                let trigger = index.has("TRIGGER");
                if !trigger && !index.eat("INDEX") {
                    return None;
                }
                let at = index.position(&["ON"])?;
                index.left = &index.left[at + 1..];
                return self.table_name(&mut index);
            }
            if words.eat("RENAME TABLE") {
                return self.table_name(&mut words);
            }
        }
        if !words.eat("ALTER") {
            return None;
        }
        words.eat_any(&["ONLINE", "IGNORE"]);
        if !words.eat("TABLE") {
            return None;
        }
        words.eat("IF EXISTS");
        words.eat("ONLY");
        let table = self.table_name(&mut words)?;
        words.eat_sign(&Token::Mul);
        // These have a weaker lock, which readers do not notice.
        let quiet = |part: &Words| {
            let mut part = part.clone();
            if part.eat_any(&[
                "VALIDATE",
                "RESET",
                "ATTACH",
                "CLUSTER ON",
                "ENABLE TRIGGER",
                "DISABLE TRIGGER",
            ]) {
                return true;
            }
            if part.left.len() > 1 && is(&part.left[0], "SET") && part.left[1] == Token::LParen {
                return true;
            }
            part.eat("ADD") && part.has_all("FOREIGN KEY") || part.has_all("SET STATISTICS")
        };
        let parts = words.parts();
        (!postgres || !parts.iter().all(quiet)).then_some(table)
    }

    fn keep(
        &self,
        chunk: &Chunk,
        loc: &Loc,
        mut problems: Vec<Diagnostic>,
        found: &mut Vec<Finding>,
    ) {
        if problems.is_empty() {
            return;
        }
        self.ignores
            .mark_text(None, &chunk.fingerprint(), &mut problems);
        found.push(Finding {
            loc: loc.clone(),
            sql: chunk.without_heading(),
            problems,
        });
    }

    fn rules(&self) -> &'static Rules {
        self.schema.rules
    }

    /// Takes the name of a table and returns its key in the schema.
    fn table_name(&self, words: &mut Words) -> Option<String> {
        let (schema, name) = words.path()?;
        let key = self.schema.table_key(schema.as_deref(), &name);
        // What stands in front of a name is never a database in PostgreSQL.
        let other = |k: &String| {
            let found = self.schema.table(k).and_then(|t| t.schema.as_ref());
            self.rules().is_postgres()
                && schema.is_some()
                && found.is_some()
                && found != schema.as_ref()
        };
        if key.as_ref().is_some_and(other) {
            return Some(format!("{}.{name}", schema.unwrap_or_default()));
        }
        Some(key.unwrap_or_else(|| match schema {
            Some(schema) if !self.schema.schemas_with(&name).is_empty() => {
                format!("{schema}.{name}")
            }
            _ => name,
        }))
    }

    /// Whether a table can hold rows and have users.
    fn in_use(&self, table: &str) -> bool {
        !self.fresh.contains(table)
    }

    fn statement(&mut self, chunk: &Chunk) -> Vec<Diagnostic> {
        let tokens = chunk.code();
        // SQL*Plus ends a block with a slash on a line of its own.
        let start = tokens.iter().take_while(|t| **t == Token::Div).count();
        let tokens = &tokens[start..];
        let mut words = Words { left: tokens };
        if self.rules().is_sqlserver()
            && let Some(found) = self.statement_t_sql(&mut words)
        {
            return found;
        }
        if words.eat("SET") {
            for part in words.parts() {
                let text = part.text().to_lowercase().replace([' ', '`'], "");
                let Some((key, value)) = text.split_once('=') else {
                    continue;
                };
                let key = key.trim_start_matches('@').trim_end_matches(':');
                let key = key
                    .trim_start_matches("session")
                    .trim_start_matches("local");
                if key.trim_start_matches('.') == "foreign_key_checks" {
                    self.checks_keys = !matches!(value, "0" | "off" | "false");
                }
            }
            return vec![];
        }
        if words.eat("CREATE") {
            words.eat("OR REPLACE");
            let index = words.clone();
            if words.eat_any(&["TEMPORARY TABLE", "TEMP TABLE", "UNLOGGED TABLE", "TABLE"]) {
                words.eat("IF NOT EXISTS");
                // If the schema has it, this ran before, and it can have rows by now.
                if let Some(name) = self.table_name(&mut words)
                    && self.schema.table(&name).is_none()
                {
                    self.fresh.insert(name);
                }
                return vec![];
            }
            return self.create_index(index);
        }
        if words.eat("DROP TABLE") {
            words.eat("IF EXISTS");
            for mut part in words.parts() {
                if let Some(name) = self.table_name(&mut part) {
                    self.schema.remove(&name);
                    self.fresh.remove(&name);
                }
            }
            return vec![];
        }
        if words.eat("DROP INDEX") {
            words.eat("CONCURRENTLY");
            words.eat("IF EXISTS");
            if let Some((schema, name)) = words.path() {
                self.drop_index(schema.as_deref(), &name);
            }
            return vec![];
        }
        if words.eat("RENAME TABLE") {
            for mut part in words.parts() {
                let from = self.table_name(&mut part);
                part.eat("TO");
                if let (Some(from), Some(to)) = (from, part.name()) {
                    self.rename(&from, &to);
                }
            }
            return vec![];
        }
        if words.eat_any(&["ALTER TABLE", "ALTER ONLINE TABLE", "ALTER IGNORE TABLE"]) {
            words.eat("IF EXISTS");
            words.eat("ONLY");
            let Some(table) = self.table_name(&mut words) else {
                return vec![];
            };
            words.eat_sign(&Token::Mul);
            if words.eat("ATTACH PARTITION") {
                let child = self.table_name(&mut words);
                return child.map_or(vec![], |t| self.attach(&t));
            }
            return self.alter(&table, &words);
        }
        if words.eat_any(&["UPDATE", "DELETE FROM"]) {
            return self.write(tokens, words);
        }
        if self.rules().is_postgres() {
            return self.maintain(words);
        }
        if self.rules().is_oracle() {
            return self.maintain_oracle(words);
        }
        if words.eat("OPTIMIZE") {
            words.eat_any(&["NO_WRITE_TO_BINLOG", "LOCAL"]);
            words.eat("TABLE");
            let tables = words
                .parts()
                .into_iter()
                .filter_map(|mut p| self.table_name(&mut p));
            let rebuilt = |t: String| {
                let effects = vec![effect(Level::Rebuild, COPIED, "OPTIMIZE TABLE rebuilds it")];
                self.report(&t, effects)
            };
            return tables.flat_map(rebuilt).collect();
        }
        vec![]
    }

    /// A write to every row, as when a new column is filled.
    fn write(&self, tokens: &[Token], mut words: Words) -> Vec<Diagnostic> {
        words.eat("ONLY");
        let Some(table) = self.table_name(&mut words) else {
            return vec![];
        };
        let narrowed = ["WHERE", "LIMIT", "JOIN", "FROM", "USING"];
        let known = self.schema.table(&table).is_some() && self.in_use(&table);
        if !known
            || words.position(&narrowed).is_some()
            || words.parts()[0].left.first() == Some(&Token::Comma)
        {
            return vec![];
        }
        let what = match is(&tokens[0], "UPDATE") {
            true => "updated",
            false => "deleted",
        };
        vec![Diagnostic {
            severity: Severity::Warning,
            code: "writes-every-row",
            message: format!("every row of `{table}` is {what} at once"),
            notes: vec![
                "each row stays locked until the last one is done".into(),
                "go through the table in batches, each in a transaction of its own".into(),
            ],
            tables: BTreeSet::from([table]),
            ignored: None,
            suggestion: None,
        }]
    }

    /// A table that becomes a partition. A CHECK can prove that its rows fit.
    fn attach(&self, table: &str) -> Vec<Diagnostic> {
        let known = self.schema.table(table);
        if known.is_none_or(|t| !t.checked.is_empty()) {
            return vec![];
        }
        let why = "every row is checked against the bounds of the partition";
        let advice = "add a CHECK with the same bounds as NOT VALID and validate it first";
        self.report(
            table,
            vec![effect(Level::Nothing, CHECKED, why).advice(advice)],
        )
    }

    /// Commands of PostgreSQL that rebuild what is there.
    fn maintain(&self, mut words: Words) -> Vec<Diagnostic> {
        if words.eat("REINDEX") {
            let options = words.group().is_some_and(|g| g.has("CONCURRENTLY"));
            let index = words.eat("INDEX");
            if !index && !words.eat("TABLE") || options || words.eat("CONCURRENTLY") {
                return vec![];
            }
            let table = match index {
                true => words
                    .path()
                    .and_then(|(s, n)| self.table_of_index(s.as_deref(), &n)),
                false => self.table_name(&mut words),
            };
            let why = "REINDEX without CONCURRENTLY";
            let effect = effect(Level::Read, INDEXED, why).advice("use REINDEX CONCURRENTLY");
            return table.map_or(vec![], |t| self.report(&t, vec![effect]));
        }
        let full = if words.eat("VACUUM") {
            words.eat("FULL") || words.group().is_some_and(|g| g.has("FULL"))
        } else if words.eat("CLUSTER") {
            words.group();
            true
        } else {
            false
        };
        if !full {
            return vec![];
        }
        words.eat_any(&["FREEZE", "VERBOSE", "ANALYZE"]);
        let effect = effect(Level::Nothing, REWRITTEN, "the whole table is written anew")
            .advice("pg_repack does this while the table is in use");
        self.table_name(&mut words)
            .map_or(vec![], |t| self.report(&t, vec![effect]))
    }

    /// Problems of one statement, by the strongest effect on a table.
    fn report(&self, table: &str, effects: Vec<Effect>) -> Vec<Diagnostic> {
        let Some(level) = effects.iter().map(|e| e.level).max() else {
            return vec![];
        };
        if !self.in_use(table) {
            return vec![];
        }
        let mut effects: Vec<Effect> = effects.into_iter().filter(|e| e.level == level).collect();
        let also: BTreeSet<String> = effects.iter_mut().filter_map(|e| e.also.take()).collect();
        let also: BTreeSet<String> = also
            .into_iter()
            .filter(|t| t != table && self.in_use(t))
            .collect();
        let names: Vec<String> = [table.to_string()]
            .iter()
            .chain(&also)
            .map(|t| format!("`{t}`"))
            .collect();
        let (names, during) = (names.join(" and "), effects[0].during);
        let (severity, code, message) = match level {
            Level::Nothing => (
                Severity::Warning,
                "blocks-table",
                format!("{names} can be neither read nor written {during}"),
            ),
            Level::Read => (
                Severity::Warning,
                "blocks-writes",
                format!("{names} cannot be written to {during}"),
            ),
            Level::Rebuild => (
                Severity::Info,
                "rebuilds-table",
                format!("{names} is rebuilt, which takes time and disk space"),
            ),
        };
        let mut notes: Vec<String> = vec![];
        for e in &effects {
            for note in [Some(&e.why), e.advice.as_ref()].into_iter().flatten() {
                if !notes.contains(note) {
                    notes.push(note.clone());
                }
            }
        }
        if level == Level::Rebuild {
            notes.push("reads and writes go on, but replicas can fall behind".into());
        }
        // Advice comes after all reasons.
        notes.sort_by_key(|n| effects.iter().any(|e| e.advice.as_ref() == Some(n)));
        vec![Diagnostic {
            severity,
            code,
            message,
            notes,
            tables: also.into_iter().chain([table.to_string()]).collect(),
            ignored: None,
            suggestion: None,
        }]
    }

    /// The table with this index. Without a schema, that of the default one comes first.
    fn table_of_index(&self, schema: Option<&str>, index: &str) -> Option<String> {
        let has = |t: &Table| t.indexes.iter().any(|i| i.name.eq_ignore_ascii_case(index));
        let tables = || self.schema.tables().filter(|(_, t)| has(t));
        let default = |t: &Table| matches!(t.schema.as_deref(), None | Some("public"));
        let own = tables().find(|(_, t)| match schema {
            Some(_) => t.schema.as_deref() == schema,
            None => default(t),
        });
        let found = own.or_else(|| tables().next());
        found.map(|(name, _)| name.clone())
    }

    fn drop_index(&mut self, schema: Option<&str>, index: &str) {
        if let Some(table) = self
            .table_of_index(schema, index)
            .and_then(|t| self.schema.table_mut(&t))
        {
            table
                .indexes
                .retain(|i| !i.name.eq_ignore_ascii_case(index));
        }
    }

    fn rename(&mut self, from: &str, to: &str) {
        let mut key = to.to_string();
        if let Some(table) = self.schema.remove(from) {
            let schema = table.schema.clone();
            self.schema.place(to, table);
            key = self.schema.table_key(schema.as_deref(), to).unwrap_or(key);
        }
        if self.fresh.remove(from) {
            self.fresh.insert(key);
        } else {
            self.fresh.remove(&key);
        }
    }

    fn create_index(&mut self, mut words: Words) -> Vec<Diagnostic> {
        let unique = words.eat("UNIQUE");
        let special = words.eat_any(&["FULLTEXT", "SPATIAL", "BITMAP"]);
        if !words.eat("INDEX") {
            return vec![];
        }
        let concurrent = words.eat("CONCURRENTLY");
        let maybe = words.eat("IF NOT EXISTS");
        let name = match words.eat("ON") {
            true => None,
            false => {
                let name = words.name();
                // MySQL can have the kind of index in front of the table.
                if words.eat("USING") {
                    words.name();
                }
                words.eat("ON");
                name
            }
        };
        // That of a partitioned table alone holds nothing yet.
        let only = words.eat("ONLY");
        let Some(table) = self.table_name(&mut words) else {
            return vec![];
        };
        if maybe
            && name.as_ref().is_some_and(|n| {
                let schema = self.schema.table(&table).and_then(|t| t.schema.as_deref());
                let found = self.table_of_index(schema, n);
                let found = found.and_then(|t| self.schema.table(&t));
                found.is_some_and(|t| t.schema.as_deref() == schema)
            })
        {
            return vec![];
        }
        if words.eat("USING") {
            words.name();
        }
        let Some(columns) = words.group() else {
            return vec![];
        };
        let effects = match self.rules().is_postgres() {
            true if concurrent || only => vec![],
            true => vec![
                effect(Level::Read, INDEXED, "CREATE INDEX without CONCURRENTLY")
                    .advice("use CREATE INDEX CONCURRENTLY, outside of a transaction"),
            ],
            false if self.rules().is_oracle() => {
                let later = words.has("ONLINE") || words.has("UNUSABLE");
                let build = effect(Level::Read, INDEXED, "CREATE INDEX without ONLINE");
                match later {
                    true => vec![],
                    false => vec![build.advice(ONLINE)],
                }
            }
            false => index_effects(special, &columns),
        };
        // Oracle also logs the index that it makes for a key, under a name that differs
        // between two databases. The statement with the key is the one to report.
        let own = self.rules().is_oracle() && name.as_ref().is_some_and(|n| n.starts_with("sys_c"));
        self.add_index(&table, name, unique, &columns);
        if own {
            return vec![];
        }
        self.report(&table, effects)
    }

    fn add_index(&mut self, table: &str, name: Option<String>, unique: bool, columns: &Words) {
        let nulls_last = self.rules().nulls_last;
        if let Some(table) = self.schema.table_mut(table) {
            let columns = columns.columns().into_iter().map(|c| (c, false)).collect();
            let index = suggest::index(&columns, nulls_last);
            table.indexes.push(Index {
                name: name
                    .unwrap_or_else(|| columns.first().map_or(String::new(), |c| c.0.clone())),
                unique,
                ..index
            });
        }
    }

    fn alter(&mut self, table: &str, words: &Words) -> Vec<Diagnostic> {
        let mut effects = vec![];
        let mut found = vec![];
        let mut parts = match self.rules().engine {
            Engine::Oracle => clauses(words),
            // What stands in front of the first change, or behind it, is about all.
            Engine::SqlServer => vec![words.clone()],
            _ => words.parts(),
        };
        // The first is about the columns from before, and the second holds for new ones.
        let order = |p: &Words| {
            let sets = [
                "DEFAULT CHARACTER",
                "DEFAULT CHARSET",
                "DEFAULT COLLATE",
                "CHARACTER",
                "CHARSET",
                "COLLATE",
            ];
            match p.clone().eat("CONVERT") {
                true => 0,
                false if p.clone().eat_any(&sets) => 1,
                false => 2,
            }
        };
        parts.sort_by_key(order);
        effects.extend(self.mixed(table, &parts));
        for part in &parts {
            let result = match self.rules().engine {
                Engine::PostgreSql => self.alter_postgres(table, part.clone(), &mut found),
                Engine::Oracle => self.alter_oracle(table, part.clone(), &mut found),
                Engine::SqlServer => self.alter_sqlserver(table, part.clone(), &mut found),
                _ => self.alter_mysql(table, part.clone(), &parts, &mut found),
            };
            match result {
                Ok(new) => effects.extend(new),
                Err(what) => found.push(Diagnostic {
                    severity: Severity::Unknown,
                    code: "not-understood",
                    message: format!("what this does to `{table}` is not known: {what}"),
                    notes: vec![],
                    tables: BTreeSet::from([table.to_string()]),
                    ignored: None,
                    suggestion: None,
                }),
            }
        }
        if !self.in_use(table) {
            found.clear();
        }
        // The table can have a new name by now.
        let renamed = parts.iter().find_map(|p| {
            let mut p = p.clone();
            p.eat("RENAME").then_some(())?;
            if p.clone().eat_any(&["COLUMN", "INDEX", "KEY", "CONSTRAINT"]) {
                return None;
            }
            // `RENAME a TO b` is a column of PostgreSQL.
            p.eat_any(&["TO", "AS"]);
            (p.left.len() == 1 || p.left.contains(&Token::Period)).then(|| p.name())?
        });
        found.extend(self.report(table, effects));
        if let Some(to) = renamed {
            self.rename(table, &to);
        }
        found
    }

    /// Changes of MySQL that are quick alone, but not in one statement.
    fn mixed(&self, table: &str, parts: &[Words]) -> Option<Effect> {
        if self.rules().engine != Engine::MySql || parts.len() < 2 {
            return None;
        }
        let known = self.schema.table(table)?;
        // Columns that come or go, those that are computed when read, and the rest.
        let (mut plain, mut computed, mut dropped) = (false, false, false);
        let (mut indexes, mut others) = (false, false);
        for part in parts {
            let mut words = part.clone();
            let add = words.eat("ADD");
            if words.eat("ALTER") || words.eat_any(&["ALGORITHM", "LOCK"]) {
                continue;
            }
            if !add && !words.eat("DROP") {
                let same = words.eat("MODIFY") && {
                    words.eat("COLUMN");
                    let name = words.name()?;
                    let old = known.column(&name)?;
                    self.column(table, &name, &words).is_ok_and(|new| {
                        let moved = self.moves(table, &name, &words);
                        !moved
                            && self.modified(table, old, &new, false, false).is_empty()
                            && plain_type(&old.data_type) == plain_type(&new.data_type)
                            && old.class == new.class
                    })
                };
                others |= !same;
                continue;
            }
            let start = words.clone();
            if words.eat_any(&["INDEX", "KEY"]) {
                indexes = true;
            } else if [
                "UNIQUE",
                "PRIMARY",
                "CONSTRAINT",
                "FOREIGN",
                "CHECK",
                "FULLTEXT",
                "SPATIAL",
            ]
            .iter()
            .any(|w| start.clone().eat(w))
            {
                others = true;
            } else if add {
                match words.has("AS") && !words.has("STORED") {
                    true => computed = true,
                    false => plain = true,
                }
            } else {
                words.eat("COLUMN");
                let name = words.name()?;
                match known.column(&name).is_some_and(|c| c.computed) {
                    true => dropped = true,
                    false => plain = true,
                }
            }
        }
        if (computed || dropped) && others || dropped && plain {
            let why = "a computed column changes along with something else";
            return Some(self.copy(why).advice("change it in a statement of its own"));
        }
        if plain && (indexes || others) {
            let why = "columns change along with something else";
            let advice = "two statements would do without the rebuild";
            return Some(effect(Level::Rebuild, COPIED, why).advice(advice));
        }
        None
    }

    /// Reads the definition of a column as if it stood in a table of its own.
    fn column(&self, table: &str, name: &str, definition: &Words) -> Result<Column, String> {
        let rules = self.rules();
        let quote = if rules.is_mysql() { '`' } else { '"' };
        let collation = self.schema.table(table).map(|t| t.collation.as_str());
        let options = match collation.filter(|c| rules.is_mysql() && !c.is_empty()) {
            Some(collation) => format!(" collate={collation}"),
            None => String::new(),
        };
        let mut definition = definition.clone();
        // The parser does not know where a column goes, or that it is hidden.
        if let Some(end) = definition.position(&["FIRST", "AFTER", "INVISIBLE", "USING"]) {
            definition.left = &definition.left[..end];
        }
        // The parser only knows single quotes for a comment.
        let words = definition.left.iter().map(|t| match t {
            Token::DoubleQuotedString(s) => format!("'{}'", s.replace('\'', "''")),
            other => spell(other),
        });
        let text = words.collect::<Vec<_>>().join(" ");
        let sql = format!("create table t ({quote}{name}{quote} {text}){options}");
        let mut chunks = split_definitions(&sql, rules)?;
        let chunk = chunks.pop().ok_or("nothing is left")?;
        let Statement::CreateTable(create) = chunk.parse()? else {
            return Err("this is no column".into());
        };
        let found = read_table(&create, rules)?.columns.into_iter().next();
        let mut column = found.ok_or("no column")?;
        // Names for other types
        match column.data_type.as_str() {
            "bool" | "boolean" if rules.is_mysql() => {
                column.data_type = "tinyint(1)".into();
                column.class = TypeClass::Integer;
            }
            "json" if rules.engine == Engine::MariaDb => {
                column.data_type = "longtext".into();
                column.class = TypeClass::String("utf8mb4_bin".into());
            }
            _ => {}
        }
        Ok(column)
    }

    fn set_column(&mut self, table: &str, old: &str, new: Column) {
        let Some(table) = self.schema.table_mut(table) else {
            return;
        };
        if old != new.name {
            rename_column(table, old, &new.name);
        }
        match table.columns.iter_mut().find(|c| c.name == new.name) {
            Some(column) => *column = new,
            None => table.columns.push(new),
        }
    }

    /// The place that `FIRST` or `AFTER x` asks for, if it is another one.
    fn new_place(&self, table: &str, column: &str, words: &Words) -> Option<(usize, usize)> {
        let at = words.position(&["FIRST", "AFTER"])?;
        let names = &self.schema.table(table)?.columns;
        let find = |name: &str| names.iter().position(|c| c.name == name);
        let from = find(column)?;
        let to = match is(&words.left[at], "FIRST") {
            true => 0,
            false => {
                let mut after = Words {
                    left: &words.left[at + 1..],
                };
                let after = find(&after.name()?)?;
                after + usize::from(after < from)
            }
        };
        (from != to).then_some((from, to))
    }

    fn moves(&self, table: &str, column: &str, words: &Words) -> bool {
        self.new_place(table, column, words).is_some()
    }

    fn place(&mut self, table: &str, column: &str, words: &Words) {
        if let Some((from, to)) = self.new_place(table, column, words)
            && let Some(t) = self.schema.table_mut(table)
        {
            let column = t.columns.remove(from);
            t.columns.insert(to, column);
        }
    }

    fn drop_column(&mut self, table: &str, name: &str) {
        if let Some(table) = self.schema.table_mut(table) {
            table.columns.retain(|c| c.name != name);
            table
                .indexes
                .retain(|i| !i.seek.iter().any(|s| s.key == name));
        }
    }

    /// Whether the column that comes next is there already.
    fn has_column(&self, table: &str, words: &Words) -> bool {
        let name = words.clone().name().unwrap_or_default();
        let table = self.schema.table(table);
        table.is_some_and(|t| t.column(&name).is_some())
    }

    fn is_indexed(&self, table: &str, column: &str) -> bool {
        let indexes = self
            .schema
            .table(table)
            .into_iter()
            .flat_map(|t| &t.indexes);
        let mut parts = indexes.flat_map(|i| &i.seek);
        parts.any(|s| {
            s.key
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|w| w == column)
        })
    }

    /// Copies block writes, except in recent versions of MariaDB.
    fn copy(&self, why: impl Into<String>) -> Effect {
        if self.copies_online {
            return effect(Level::Rebuild, COPIED, why);
        }
        effect(Level::Read, COPIED, why)
            .advice("gh-ost or pt-online-schema-change can do this while the table is written to")
    }

    fn alter_mysql(
        &mut self,
        table: &str,
        mut words: Words,
        all: &[Words],
        failing: &mut Vec<Diagnostic>,
    ) -> Result<Vec<Effect>, String> {
        let maria = self.rules().engine == Engine::MariaDb;
        let rebuild = |why: &str| effect(Level::Rebuild, COPIED, why);
        if words.eat("ADD") {
            return self.add_mysql(table, words, all, failing);
        }
        if words.eat("DROP") {
            if words.eat("PRIMARY KEY") {
                if let Some(t) = self.schema.table_mut(table) {
                    t.indexes.retain(|i| !i.primary);
                }
                let again = all.iter().any(|p| p.has_all("ADD PRIMARY KEY"));
                return Ok(match again || maria {
                    true => vec![rebuild(
                        "the rows are stored in the order of the primary key",
                    )],
                    false => vec![self.copy("the primary key is dropped, and no new one is added")],
                });
            }
            if words.eat_any(&["INDEX", "KEY", "CONSTRAINT"]) {
                words.eat("IF EXISTS");
                let name = words.name().unwrap_or_default();
                if let Some(t) = self.schema.table_mut(table) {
                    t.indexes.retain(|i| !i.name.eq_ignore_ascii_case(&name));
                }
                return Ok(vec![]);
            }
            if words.eat_any(&["FOREIGN KEY", "CHECK", "PARTITION"]) {
                return Ok(vec![]);
            }
            words.eat("COLUMN");
            words.eat("IF EXISTS");
            let name = words.name().unwrap_or_default();
            let indexed = self.is_indexed(table, &name);
            self.drop_column(table, &name);
            return Ok(match indexed && !maria {
                true => vec![rebuild(
                    "the column is part of an index, which is dropped as well",
                )],
                false => vec![],
            });
        }
        let change = words.eat("CHANGE");
        if change || words.eat("MODIFY") {
            words.eat("COLUMN");
            words.eat("IF EXISTS");
            let old = words.name().ok_or("no column")?;
            let new = match change {
                true => words.name().ok_or("no new name")?,
                false => old.clone(),
            };
            let column = self.column(table, &new, &words)?;
            let known = self
                .schema
                .table(table)
                .and_then(|t| t.column(&old))
                .cloned();
            let known = known.ok_or(format!("column `{old}` is not in the schema"))?;
            let moved = self.moves(table, &old, &words);
            let stored = words.has("STORED") || words.has("PERSISTENT");
            let mut found = self.modified(table, &known, &column, moved, stored);
            // JSON of MariaDB is a text with a condition, which comes and goes with it.
            let json = words.left.first().is_some_and(|t| is(t, "JSON"));
            let table_of = self.schema.table(table);
            let had = table_of.is_some_and(|t| t.checked.contains(&old));
            if maria && had != json && found.is_empty() {
                found.push(self.copy(format!("the condition on `{old}` changes")));
            }
            self.set_column(table, &old, column);
            self.place(table, &new, &words);
            return Ok(found);
        }
        if words.eat("RENAME") {
            if words.eat("COLUMN") {
                let old = words.name();
                words.eat("TO");
                if let (Some(old), Some(new), Some(t)) =
                    (old, words.name(), self.schema.table_mut(table))
                {
                    rename_column(t, &old, &new);
                }
            }
            return Ok(vec![]);
        }
        if words.eat("CONVERT TO") {
            return Ok(self.convert(table, words));
        }
        if words.eat("ALTER") {
            let check = words.eat("CHECK") || words.eat("CONSTRAINT");
            return Ok(
                match check && words.has("ENFORCED") && !words.has_all("NOT ENFORCED") {
                    true => vec![self.copy("every row is checked against the condition")],
                    false => vec![],
                },
            );
        }
        if words.eat("ALGORITHM") {
            words.eat_sign(&Token::Eq);
            return Ok(match words.eat("COPY") {
                true => vec![self.copy("ALGORITHM=COPY asks for it")],
                false => vec![],
            });
        }
        if words.eat("LOCK") {
            words.eat_sign(&Token::Eq);
            return Ok(match (words.eat("SHARED"), words.eat("EXCLUSIVE")) {
                (true, _) => vec![effect(
                    Level::Read,
                    "while it is changed",
                    "LOCK=SHARED asks for it",
                )],
                (_, true) => vec![effect(
                    Level::Nothing,
                    "while it is changed",
                    "LOCK=EXCLUSIVE asks for it",
                )],
                _ => vec![],
            });
        }
        if words.eat("ORDER BY") {
            return Ok(vec![self.copy("ORDER BY sorts the stored rows")]);
        }
        if words.eat("PARTITION BY") || words.eat("REMOVE PARTITIONING") {
            let copied = effect(Level::Read, COPIED, "every row moves to its new partition");
            return Ok(vec![copied]);
        }
        let moves = [
            "REORGANIZE PARTITION",
            "REBUILD PARTITION",
            "COALESCE PARTITION",
        ];
        if words.eat_any(&moves) {
            let why = "the rows of these partitions are copied";
            return Ok(vec![effect(Level::Read, COPIED, why)]);
        }
        if words.eat("FORCE") {
            return Ok(vec![rebuild("FORCE asks for it")]);
        }
        // Options of the table, with or without commas between them.
        let mut found = vec![];
        if let Some(at) = words.position(&["ENGINE"]) {
            let same = words.left[at..].iter().any(|t| is(t, "InnoDB"));
            found.push(match same {
                true => rebuild("setting the engine rebuilds the table, even to the same one"),
                false => self.copy("the table moves to another engine"),
            });
        }
        if words.position(&["ROW_FORMAT", "KEY_BLOCK_SIZE"]).is_some() {
            found.push(rebuild("the rows get another format"));
        }
        if let Some(collation) = self.collation(&words)
            && let Some(t) = self.schema.table_mut(table)
        {
            t.collation = collation;
        }
        Ok(found)
    }

    /// The collation that `CHARACTER SET x COLLATE y` stands for.
    fn collation(&self, words: &Words) -> Option<String> {
        words.position(&["CHARACTER", "CHARSET", "COLLATE"])?;
        let sql = format!("create table t (a int) {}", words.text());
        let chunk = split_definitions(&sql, self.rules()).ok()?.pop()?;
        match chunk.parse() {
            Ok(Statement::CreateTable(create)) => {
                Some(read_table(&create, self.rules()).ok()?.collation)
            }
            _ => None,
        }
    }

    fn convert(&mut self, table: &str, words: Words) -> Vec<Effect> {
        let Some(new) = self.collation(&words) else {
            return vec![];
        };
        let Some(old) = self.schema.table(table).cloned() else {
            return vec![];
        };
        let mut found = vec![];
        for column in &old.columns {
            let text = matches!(&column.class, TypeClass::String(c) if *c != new);
            if text {
                let mut other = column.clone();
                other.class = TypeClass::String(new.clone());
                let mut effects = self.modified(table, column, &other, false, false);
                let kind = plain_type(&column.data_type);
                let long = base(&kind) == "char" || kind.ends_with("text");
                if effects.is_empty() && long && self.rules().engine == Engine::MySql {
                    let why = format!("the values of `{}` are written anew", column.name);
                    effects.push(effect(Level::Read, COPIED, why));
                }
                found.extend(effects);
                self.set_column(table, &column.name, other);
            } else if base(&column.data_type) == "set"
                && old.collation != new
                && self.rules().engine == Engine::MariaDb
            {
                found.push(self.copy(format!("`{}` is converted to {new}", column.name)));
            }
        }
        if let Some(t) = self.schema.table_mut(table) {
            t.collation = new;
        }
        found
    }

    fn add_mysql(
        &mut self,
        table: &str,
        mut words: Words,
        all: &[Words],
        failing: &mut Vec<Diagnostic>,
    ) -> Result<Vec<Effect>, String> {
        let maria = self.rules().engine == Engine::MariaDb;
        if words.eat("CONSTRAINT") {
            let kinds = ["PRIMARY", "UNIQUE", "FOREIGN", "CHECK"];
            if !kinds.iter().any(|k| words.clone().eat(k)) {
                words.name();
            }
        }
        if words.eat("PRIMARY KEY") {
            words.position(&["USING"]);
            let why = "the rows are stored in the order of the primary key";
            return Ok(vec![effect(Level::Rebuild, COPIED, why)]);
        }
        if words.eat("FOREIGN KEY") {
            return Ok(match self.checks_keys {
                true => vec![self.copy("every row is checked against the new foreign key")],
                false => vec![],
            });
        }
        if words.eat("CHECK") {
            if words.has_all("NOT ENFORCED") {
                return Ok(vec![]);
            }
            return Ok(vec![
                self.copy("every row is checked against the new condition"),
            ]);
        }
        if words.eat("PARTITION") {
            return Ok(vec![]);
        }
        let unique = words.eat("UNIQUE");
        let special = words.eat_any(&["FULLTEXT", "SPATIAL"]);
        if words.eat_any(&["INDEX", "KEY"]) || unique || special {
            words.eat("IF NOT EXISTS");
            let name = match words.left.first() {
                Some(Token::LParen) => None,
                _ => words.name(),
            };
            if words.eat("USING") {
                words.name();
            }
            let Some(columns) = words.group() else {
                return Err("an index without columns".into());
            };
            self.add_index(table, name, unique, &columns);
            let mut found = index_effects(special, &columns);
            // A computed column and its index in one go.
            let computed = all
                .iter()
                .filter(|p| p.has("AS") && !p.has("STORED") && !p.has("RENAME"))
                .filter_map(|p| {
                    let mut p = p.clone();
                    p.eat("ADD");
                    p.eat("COLUMN");
                    p.eat("IF NOT EXISTS");
                    p.name()
                })
                .any(|c| columns.columns().contains(&c));
            if computed && !maria && found.is_empty() {
                let why = "a computed column and its index are added in one statement";
                found.push(
                    effect(Level::Read, INDEXED, why)
                        .advice("add the column first and the index in a second statement"),
                );
            }
            return Ok(found);
        }
        words.eat("COLUMN");
        if words.eat("IF NOT EXISTS") && self.has_column(table, &words) {
            return Ok(vec![]);
        }
        let list = match words.group() {
            Some(inside) => inside.parts(),
            None => vec![words],
        };
        let mut found = vec![];
        for mut column in list {
            let name = column.name().ok_or("a column without a name")?;
            if column.has("STORED") || column.has("PERSISTENT") {
                found.push(self.copy(format!("`{name}` is computed for every row")));
            } else if column.has("AUTO_INCREMENT") {
                let why = format!("`{name}` numbers all rows");
                found.push(effect(Level::Read, COPIED, why));
            } else if column.has("CHECK") && !maria && !column.has_all("NOT ENFORCED") {
                found.push(self.copy(format!(
                    "every row is checked against the condition of `{name}`"
                )));
            } else if column.has("REFERENCES") && maria && self.checks_keys {
                found.push(self.copy("every row is checked against the new foreign key"));
            } else if column.has("UNIQUE") || column.has("PRIMARY") {
                let why = format!("`{name}` comes with an index");
                found.push(effect(Level::Rebuild, COPIED, why));
            }
            let definition = self.column(table, &name, &column)?;
            let kind = plain_type(&definition.data_type);
            let required = !definition.nullable && !definition.has_default;
            let spatial = ["geometry", "point", "linestring", "polygon"].contains(&base(&kind));
            if required && !maria && (["date", "datetime"].contains(&base(&kind)) || spatial) {
                let why = "MySQL has no value to give it in the rows that are there, and rejects this \
                           if there are any, unlike in the empty table of a test";
                failing.push(fails_on_rows(table, &name, why));
                let why = format!("`{name}` is looked at in every row");
                found.push(effect(Level::Rebuild, COPIED, why));
            }
            self.set_column(table, &name, definition);
            self.place(table, &name, &column);
        }
        Ok(found)
    }

    /// What a new definition of a column of MySQL means for the stored rows.
    fn modified(
        &self,
        table: &str,
        old: &Column,
        new: &Column,
        moved: bool,
        stored: bool,
    ) -> Vec<Effect> {
        let maria = self.rules().engine == Engine::MariaDb;
        let name = &old.name;
        if stored {
            return vec![self.copy(format!("`{name}` is computed for every row"))];
        }
        let (from, to) = (plain_type(&old.data_type), plain_type(&new.data_type));
        let (sets, orders) = (charset(&old.class), charset(&new.class));
        let recoded = sets != orders;
        let changed = format!(
            "`{name}` changes from {} to {}",
            shown(old, new),
            shown(new, old)
        );
        // Longer characters can be too much for these, which become the next larger type.
        let short = ["tinytext", "text", "mediumtext"].contains(&from.as_str());
        let widened = sets == "utf8mb3" && orders == "utf8mb4";
        if let (Some((a, before)), Some((b, after))) = (length(&from), length(&to))
            && a == b
            && matches!(a, "varchar" | "varbinary")
        {
            let (w, v) = match a {
                "varbinary" => (1, 1),
                _ => (width(&sets), width(&orders)),
            };
            let wider = widened && (after >= before || !maria);
            let long = |bytes: usize| bytes > 255;
            let (before, bytes) = (before * w, after * v);
            if recoded && !wider || bytes < before {
                return vec![self.copy(changed)];
            }
            // MariaDB can tell one byte of length from two while that has a bit to spare.
            if long(before) != long(bytes) && !(maria && before <= 127) {
                let fits = 255 / v;
                let note = match a {
                    "varchar" => format!(
                        "a length of up to {fits} would need no copy, since its values take at most 255 bytes"
                    ),
                    _ => "a length of up to 255 would need no copy".to_string(),
                };
                return vec![self.copy(changed), self.copy(note)];
            }
        } else if from != to {
            let appended = members(&from, &to);
            if !appended {
                return vec![self.copy(changed)];
            }
        } else if ["enum", "set"].contains(&base(&from)) {
            // MySQL stores numbers for these, whatever the character set.
            if maria && old.class != new.class {
                return vec![self.copy(changed)];
            }
        } else if recoded && !(maria && widened && !short) {
            return vec![self.copy(changed)];
        }
        // Its order in an index is another one.
        let number = ["enum", "set"].contains(&base(&from));
        if old.class != new.class && self.is_indexed(table, name) && !maria && !number {
            return vec![self.copy(format!("{changed}, and an index has to follow"))];
        }
        if old.auto_increment != new.auto_increment && !(maria && old.auto_increment) {
            let why = format!("AUTO_INCREMENT of `{name}` changes");
            return vec![Effect {
                level: Level::Read,
                ..self.copy(why)
            }];
        }
        if old.nullable && !new.nullable {
            let why = format!("`{name}` becomes NOT NULL, which fails if a row holds NULL");
            return vec![effect(Level::Rebuild, COPIED, why)];
        }
        if !old.nullable && new.nullable {
            let why = format!("`{name}` allows NULL now");
            return vec![effect(Level::Rebuild, COPIED, why)];
        }
        if moved && (!maria || old.class != new.class && self.is_indexed(table, name)) {
            let why = format!("`{name}` moves to another place");
            return vec![effect(Level::Rebuild, COPIED, why)];
        }
        vec![]
    }

    fn alter_postgres(
        &mut self,
        table: &str,
        mut words: Words,
        found: &mut Vec<Diagnostic>,
    ) -> Result<Vec<Effect>, String> {
        if words.eat("ADD") {
            let mut constraint = words.clone();
            if constraint.eat("CONSTRAINT") {
                let name = constraint.name();
                return Ok(self.add_constraint(table, name, constraint));
            }
            let kinds = ["PRIMARY KEY", "UNIQUE", "FOREIGN KEY", "CHECK", "EXCLUDE"];
            if kinds.iter().any(|k| constraint.clone().eat(k)) {
                return Ok(self.add_constraint(table, None, constraint));
            }
            words.eat("COLUMN");
            if words.eat("IF NOT EXISTS") && self.has_column(table, &words) {
                return Ok(vec![]);
            }
            return self.add_postgres(table, words, found);
        }
        if words.eat("DROP") {
            if words.eat("CONSTRAINT") {
                words.eat("IF EXISTS");
                let name = words.name().unwrap_or_default();
                if let Some(t) = self.schema.table_mut(table) {
                    t.indexes.retain(|i| !i.name.eq_ignore_ascii_case(&name));
                }
                return Ok(vec![]);
            }
            words.eat("COLUMN");
            words.eat("IF EXISTS");
            let name = words.name().unwrap_or_default();
            self.drop_column(table, &name);
            return Ok(vec![]);
        }
        if words.eat("RENAME") {
            if words.eat("CONSTRAINT") || words.clone().eat("TO") {
                return Ok(vec![]);
            }
            words.eat("COLUMN");
            let old = words.name();
            words.eat("TO");
            if let (Some(old), Some(new), Some(t)) =
                (old, words.name(), self.schema.table_mut(table))
            {
                rename_column(t, &old, &new);
            }
            return Ok(vec![]);
        }
        if words.eat("SET UNLOGGED") || words.eat("SET LOGGED") {
            let effect = effect(Level::Nothing, REWRITTEN, "the whole table is written anew");
            return Ok(vec![effect]);
        }
        if words.eat("VALIDATE CONSTRAINT") {
            let name = words.name().unwrap_or_default();
            if let Some(t) = self.schema.table_mut(table)
                && let Some(column) = t.unproven.remove(&name)
            {
                t.proven.insert(column);
            }
            return Ok(vec![]);
        }
        if !words.eat("ALTER") {
            return Ok(vec![]);
        }
        words.eat("COLUMN");
        let name = words.name().ok_or("no column")?;
        let known = self
            .schema
            .table(table)
            .and_then(|t| t.column(&name))
            .cloned();
        if words.eat("SET NOT NULL") {
            let t = self.schema.table_mut(table);
            let proven = t.as_ref().is_some_and(|t| t.proven.contains(&name));
            let column = t.and_then(|t| t.columns.iter_mut().find(|c| c.name == name));
            let nullable = column.as_ref().is_none_or(|c| c.nullable);
            column.into_iter().for_each(|c| c.nullable = false);
            if proven || !nullable {
                return Ok(vec![]);
            }
            let why = format!("`{name}` becomes NOT NULL, so all rows are searched for NULL");
            return Ok(vec![effect(Level::Nothing, CHECKED, why).advice(format!(
                "add CHECK ({name} IS NOT NULL) NOT VALID, validate it in a second transaction, and SET NOT NULL then trusts it"
            ))]);
        }
        if words.eat("DROP NOT NULL") {
            let t = self.schema.table_mut(table);
            let column = t.and_then(|t| t.columns.iter_mut().find(|c| c.name == name));
            column.into_iter().for_each(|c| c.nullable = true);
            return Ok(vec![]);
        }
        if !words.eat("TYPE") && !words.eat("SET DATA TYPE") {
            return Ok(vec![]);
        }
        let old = known.ok_or(format!("column `{name}` is not in the schema"))?;
        let using = words.position(&["USING"]).map(|at| Words {
            left: &words.left[at + 1..],
        });
        let new = self.column(table, &name, &words)?;
        let (from, to) = (plain_type(&old.data_type), plain_type(&new.data_type));
        let casts = using.is_some_and(|u| !is_cast(&u, &name, &from, &to));
        let mut found = vec![];
        let change = format!("`{name}` changes from {from} to {to}");
        let zones = |a: &str, b: &str| {
            let kinds = (base(a), base(b));
            matches!(
                kinds,
                ("timestamp", "timestamptz") | ("timestamptz", "timestamp")
            )
        };
        let slowly = "add a new column, fill it in batches, and switch to it in a later release";
        if casts || !stays(&from, &to) {
            let change = match zones(&from, &to) {
                true => format!("{change}, which is only quick if the session runs in UTC"),
                false => change,
            };
            found.push(effect(Level::Nothing, REWRITTEN, change).advice(slowly));
        } else if (old.collation() != new.collation() || from != to && base(&to) == "timestamptz")
            && self.is_indexed(table, &name)
        {
            found.push(effect(
                Level::Nothing,
                INDEXED,
                format!("an index on `{name}` is built anew"),
            ));
        } else if self
            .schema
            .table(table)
            .is_some_and(|t| t.checked.contains(&name))
        {
            let why = format!("a condition on `{name}` is checked again for every row");
            found.push(effect(Level::Nothing, CHECKED, why));
        }
        let column = Column {
            nullable: old.nullable,
            has_default: old.has_default,
            generated: old.generated,
            ..new
        };
        self.set_column(table, &name, column);
        Ok(found)
    }

    fn add_constraint(
        &mut self,
        table: &str,
        name: Option<String>,
        mut words: Words,
    ) -> Vec<Effect> {
        let valid = !words.has_all("NOT VALID");
        if words.eat("FOREIGN KEY") {
            words.group();
            words.eat("REFERENCES");
            let parent = self.table_name(&mut words);
            if !valid {
                return vec![];
            }
            return vec![Effect {
                also: parent,
                ..effect(
                    Level::Read,
                    CHECKED,
                    "every row is checked against the new foreign key",
                )
                .advice("add it as NOT VALID, and VALIDATE CONSTRAINT in a second transaction")
            }];
        }
        if words.eat("CHECK") {
            let condition = words.group();
            if let (Some(condition), Some(t)) = (&condition, self.schema.table_mut(table)) {
                let names = t.columns.iter().map(|c| c.name.clone());
                let read = names.filter(|c| condition.left.iter().any(|w| is_name(w, c)));
                let read: Vec<String> = read.collect();
                t.checked.extend(read);
            }
            let column = condition.and_then(|g| not_null(&g));
            if let (Some(column), Some(t)) = (column, self.schema.table_mut(table)) {
                match name {
                    Some(name) if !valid => drop(t.unproven.insert(name, column)),
                    _ if valid => drop(t.proven.insert(column)),
                    _ => {}
                }
            }
            if !valid {
                return vec![];
            }
            return vec![
                effect(
                    Level::Nothing,
                    CHECKED,
                    "every row is checked against the new condition",
                )
                .advice("add it as NOT VALID, and VALIDATE CONSTRAINT in a second transaction"),
            ];
        }
        let primary = words.eat("PRIMARY KEY");
        if primary || words.eat("UNIQUE") {
            words.eat("NULLS DISTINCT");
            words.eat("NULLS NOT DISTINCT");
            if words.eat("USING INDEX") {
                return vec![];
            }
            if let Some(columns) = words.group() {
                self.add_index(table, name, true, &columns);
            }
            let kind = if primary { "PRIMARY KEY" } else { "UNIQUE" };
            return vec![
                effect(Level::Nothing, INDEXED, format!("{kind} builds an index")).advice(format!(
                    "build it with CREATE UNIQUE INDEX CONCURRENTLY, then add {kind} USING INDEX"
                )),
            ];
        }
        if words.eat("EXCLUDE") {
            return vec![effect(Level::Nothing, INDEXED, "EXCLUDE builds an index")];
        }
        vec![]
    }

    fn add_postgres(
        &mut self,
        table: &str,
        mut words: Words,
        found: &mut Vec<Diagnostic>,
    ) -> Result<Vec<Effect>, String> {
        let name = words.name().ok_or("a column without a name")?;
        let mut effects = vec![];
        let kind = words.left.first().map(|t| t.to_string().to_lowercase());
        let serial = kind.is_some_and(|k| k.contains("serial"));
        let default = words.position(&["DEFAULT"]).map(|at| {
            let rest = Words {
                left: &words.left[at + 1..],
            };
            let ends = [
                "NOT",
                "CHECK",
                "UNIQUE",
                "PRIMARY",
                "REFERENCES",
                "CONSTRAINT",
                "GENERATED",
            ];
            let end = rest.position(&ends).unwrap_or(rest.left.len());
            Words {
                left: &rest.left[..end],
            }
        });
        let default = default.filter(|d| !(d.left.len() == 1 && is(&d.left[0], "NULL")));
        let numbered = words.has_all("AS IDENTITY");
        let batches =
            "add the column without it, fill it in batches, and set the default for new rows";
        if serial || numbered {
            let why = format!("`{name}` numbers all rows");
            effects.push(effect(Level::Nothing, REWRITTEN, why));
        } else if words.has("STORED") {
            let why = format!("`{name}` is computed for every row");
            effects.push(effect(Level::Nothing, REWRITTEN, why));
        } else if let Some(call) = default.as_ref().and_then(volatile) {
            let why = format!("{call}() gives every row its own value of `{name}`");
            effects.push(effect(Level::Nothing, REWRITTEN, why).advice(batches));
        }
        if words.has("UNIQUE") || words.has("PRIMARY") {
            let why = format!("`{name}` comes with an index");
            effects.push(effect(Level::Nothing, INDEXED, why).advice(
                "add the column first, then build its index with CREATE UNIQUE INDEX CONCURRENTLY",
            ));
        }
        if words.has("CHECK") {
            let why = format!("every row is checked against the condition of `{name}`");
            effects.push(
                effect(Level::Nothing, CHECKED, why)
                    .advice("add the condition on its own, as NOT VALID, and validate it later"),
            );
        }
        if words.has("REFERENCES") && default.is_some() {
            let why = "every row is checked against the new foreign key";
            effects.push(
                effect(Level::Nothing, CHECKED, why)
                    .advice("add the foreign key on its own, as NOT VALID, and validate it later"),
            );
        }
        let filled = default.is_some() || serial || numbered || words.has("GENERATED");
        let required = words.has_all("NOT NULL") || words.has("PRIMARY");
        if required && !filled {
            let why =
                "PostgreSQL rejects this if the table has any row, unlike the empty one of a test";
            found.push(fails_on_rows(table, &name, why));
        }
        let column = self.column(table, &name, &words)?;
        self.set_column(table, &name, column);
        Ok(effects)
    }
}

fn fails_on_rows(table: &str, column: &str, why: &str) -> Diagnostic {
    let message = format!("`{table}.{column}` is NOT NULL without a default");
    fails(table, message, why)
}

fn fails(table: &str, message: String, why: &str) -> Diagnostic {
    Diagnostic {
        severity: Severity::Warning,
        code: "fails-on-rows",
        message,
        notes: vec![why.into()],
        tables: BTreeSet::from([table.to_string()]),
        ignored: None,
        suggestion: None,
    }
}

fn index_effects(special: bool, columns: &Words) -> Vec<Effect> {
    if special {
        let why = "FULLTEXT and SPATIAL indexes are built without writes";
        return vec![effect(Level::Read, INDEXED, why)];
    }
    // `((a + 1))`
    let expression = columns
        .parts()
        .iter()
        .any(|p| p.left.first() == Some(&Token::LParen));
    match expression {
        true => {
            let why = "it is on an expression, which adds a hidden column as well";
            vec![effect(Level::Read, INDEXED, why)]
        }
        false => vec![],
    }
}

fn rename_column(table: &mut Table, old: &str, new: &str) {
    for c in table.columns.iter_mut().filter(|c| c.name == old) {
        c.name = new.to_string();
    }
    for index in &mut table.indexes {
        for part in index.parts.iter_mut().filter(|p| p.column == old) {
            part.column = new.to_string();
        }
        for part in index.seek.iter_mut().filter(|p| p.key == old) {
            part.key = new.to_string();
        }
    }
}

/// The column of `a IS NOT NULL`.
fn not_null(condition: &Words) -> Option<String> {
    let mut words = condition.clone();
    while let Some(inside) = words.group() {
        if !words.left.is_empty() {
            return None;
        }
        words = inside;
    }
    let name = words.name()?;
    (words.eat("IS NOT NULL") && words.left.is_empty()).then_some(name)
}

/// A function in a default that gives another value for each row.
fn volatile(default: &Words) -> Option<String> {
    let known = [
        "random",
        "random_normal",
        "gen_random_uuid",
        "gen_random_bytes",
        "uuidv4",
        "uuidv7",
        "clock_timestamp",
        "timeofday",
        "nextval",
    ];
    let calls = default.left.windows(2).filter(|w| w[1] == Token::LParen);
    let mut names = calls.map(|w| w[0].to_string().to_lowercase());
    names.find(|n| known.contains(&n.as_str()) || n.starts_with("uuid_generate_"))
}

/// Whether a USING clause only names the column or converts it to its new type,
/// and the stored values stay as they are.
fn is_cast(using: &Words, column: &str, from: &str, to: &str) -> bool {
    let mut words = using.clone();
    while words.left.first() == Some(&Token::LParen) {
        let inside = words.group().filter(|_| words.left.is_empty());
        let Some(inside) = inside else {
            return false;
        };
        words = inside;
    }
    if words.eat("CAST") {
        let Some(inside) = words.group() else {
            return false;
        };
        words = inside;
        return words.name().as_deref() == Some(column)
            && words.eat("AS")
            && plain_type(&words.text()) == to;
    }
    if words.name().as_deref() != Some(column) {
        return false;
    }
    let mut now = from.to_string();
    let casts = words.left.split(|t| *t == Token::DoubleColon).skip(1);
    for left in casts {
        let next = plain_type(&Words { left }.text());
        if !stays(&now, &next) {
            return false;
        }
        now = next;
    }
    now == to || words.left.is_empty()
}

/// One spelling for each type.
fn plain_type(data_type: &str) -> String {
    let text = data_type.to_lowercase().replace(['"', '`'], "");
    // `int [ ]`, from single tokens
    let text = text.replace(" [", "[").replace("[ ", "[");
    let text = text.strip_prefix("pg_catalog.").unwrap_or(&text);
    if let Some(one) = text.strip_suffix("[]") {
        return plain_type(one.trim()) + "[]";
    }
    // `varchar ( 20 )` and `numeric(10, 2)`
    let (head, rest) = match text.split_once('(') {
        Some((head, rest)) => {
            let (inside, after) = rest.rsplit_once(')').unwrap_or((rest, ""));
            let inside: Vec<&str> = inside.split(',').map(str::trim).collect();
            (
                format!("{} {}", head.trim(), after.trim()),
                inside.join(","),
            )
        }
        None => (text.to_string(), String::new()),
    };
    let head: Vec<&str> = head.split_whitespace().collect();
    let unsigned = head.contains(&"unsigned");
    let head: Vec<&str> = head
        .into_iter()
        .filter(|w| !["unsigned", "zerofill", "signed"].contains(w))
        .collect();
    let head = head.join(" ");
    let head = match head.as_str() {
        "integer" | "int4" => "int",
        "int8" => "bigint",
        "int2" => "smallint",
        "bool" => "boolean",
        "character varying" => "varchar",
        "character" | "bpchar" => "char",
        "decimal" | "dec" | "fixed" => "numeric",
        "double precision" | "float8" | "real" if head != "real" => "double",
        "float4" => "real",
        "timestamp without time zone" => "timestamp",
        "timestamp with time zone" => "timestamptz",
        "time without time zone" => "time",
        "time with time zone" => "timetz",
        "bit varying" => "varbit",
        other => other,
    };
    // The width of an integer is only for display.
    let whole = ["tinyint", "smallint", "mediumint", "int", "bigint", "year"].contains(&head);
    let rest = match (head, rest.as_str()) {
        _ if whole => "",
        ("numeric", "") => "",
        ("numeric", r) if !r.contains(',') => return format!("numeric({r},0)"),
        ("char", "") => "1",
        (_, r) => r,
    };
    let rest = match rest {
        "" => String::new(),
        rest => format!("({rest})"),
    };
    format!("{head}{rest}{}", if unsigned { " unsigned" } else { "" })
}

fn base(plain: &str) -> &str {
    plain.split(['(', ' ']).next().unwrap_or_default()
}

/// A type with one length, such as `varchar(20)`.
fn length(plain: &str) -> Option<(&str, usize)> {
    let (kind, rest) = plain.split_once('(')?;
    Some((kind, rest.strip_suffix(')')?.parse().ok()?))
}

/// Whether PostgreSQL can keep the stored values.
fn stays(from: &str, to: &str) -> bool {
    if from == to {
        return true;
    }
    let numbers = |t: &str| -> Vec<u32> {
        let inside = t.split_once('(').map_or("", |(_, r)| r);
        let parts = inside.trim_end_matches(')').split(',');
        parts.filter_map(|p| p.parse().ok()).collect()
    };
    let (a, b) = (numbers(from), numbers(to));
    match (base(from), base(to)) {
        ("varchar" | "text", "text") => true,
        ("varchar", "varchar") | ("varbit", "varbit") => match (a.first(), b.first()) {
            (_, None) => true,
            (Some(a), Some(b)) => b >= a,
            (None, Some(_)) => false,
        },
        ("text", "varchar") => b.is_empty(),
        ("numeric", "numeric") => match (a.as_slice(), b.as_slice()) {
            (_, []) => true,
            ([p, s], [q, t]) => q >= p && s == t,
            _ => false,
        },
        ("timestamp", "timestamp") | ("timestamptz", "timestamptz") | ("time", "time") => {
            b.first().unwrap_or(&6) >= a.first().unwrap_or(&6)
        }
        ("cidr", "inet") | ("varchar" | "text", "citext") | ("citext", "text") => true,
        _ => false,
    }
}

/// Whether an ENUM or SET only gets new members at the end, and needs no more
/// bytes for them.
fn members(from: &str, to: &str) -> bool {
    let list = |t: &str| -> Option<(String, Vec<String>)> {
        let (kind, rest) = t.split_once('(')?;
        let members = rest.strip_suffix(')')?.split(',').map(String::from);
        Some((kind.to_string(), members.collect()))
    };
    let (Some((a, old)), Some((b, new))) = (list(from), list(to)) else {
        return false;
    };
    let bytes = |n: usize| match a.as_str() {
        "enum" => usize::from(n > 255),
        _ => match n.div_ceil(8) {
            5.. => 8,
            n => n,
        },
    };
    a == b
        && ["enum", "set"].contains(&a.as_str())
        && new.starts_with(&old)
        && bytes(old.len()) == bytes(new.len())
}

/// The character set of a column of MySQL.
fn charset(class: &TypeClass) -> String {
    match class {
        TypeClass::String(collation) => {
            let set = collation.split('_').next().unwrap_or_default();
            if set == "utf8" { "utf8mb3" } else { set }.to_string()
        }
        _ => String::new(),
    }
}

/// The most bytes that a character takes.
fn width(charset: &str) -> usize {
    match charset {
        "utf8mb4" | "utf16" | "utf16le" | "utf32" | "gb18030" => 4,
        "utf8mb3" | "ujis" | "eucjpms" => 3,
        "ucs2" | "big5" | "gbk" | "sjis" | "cp932" | "euckr" | "gb2312" => 2,
        _ => 1,
    }
}

/// A type, with its collation if that is what tells it from the other.
fn shown(column: &Column, other: &Column) -> String {
    match column.collation() {
        Some(collation) if column.class != other.class && other.collation().is_some() => {
            format!("{} {collation}", column.data_type)
        }
        _ => column.data_type.clone(),
    }
}

/// Leaves out what takes a migration back, which some tools keep in the same file.
pub fn without_undo(sql: &str) -> String {
    // Drizzle splits its files at this mark, which MySQL takes for no comment.
    let sql = &sql.replace("--> statement-breakpoint", "-- statement-breakpoint");
    let marks = [
        "-- +goose down",
        "-- +migrate down",
        "-- migrate:down",
        "--//@undo",
        "-- //@undo",
    ];
    let undo = |l: &&str| {
        let line = l.trim().to_lowercase();
        marks.iter().any(|m| line.starts_with(m))
    };
    let lines: Vec<&str> = sql.lines().take_while(|l| !undo(l)).collect();
    lines.join("\n")
}

impl Migrations<'_> {
    /// Tables of this name, in any schema.
    fn called<'b>(&'b self, name: &'b str) -> impl Iterator<Item = &'b Table> {
        let last = |n: &str| n.rsplit('.').next().unwrap_or(n).to_lowercase();
        let all = self.schema.tables();
        all.filter(move |(n, _)| last(n) == last(name))
            .map(|(_, t)| t)
    }
}

impl Known for Migrations<'_> {
    fn answer(&self, sql: &str) -> Option<String> {
        self.replay.as_ref()?.answer(sql)
    }

    fn has_table(&self, name: &str) -> bool {
        self.called(name).next().is_some() || self.fresh.contains(&name.to_lowercase())
    }

    fn has_view(&self, name: &str) -> bool {
        self.schema.views.contains_key(&name.to_lowercase())
    }

    fn has_column(&self, table: &str, column: &str) -> bool {
        let column = column.to_lowercase();
        self.called(table).any(|t| t.column(&column).is_some())
    }

    fn has_key(&self, table: Option<&str>, name: &str) -> bool {
        let has = |t: &Table| {
            let mut indexes = t.indexes.iter().chain(&t.invisible);
            indexes.any(|i| i.name.eq_ignore_ascii_case(name))
                || t.constraints.contains(&name.to_lowercase())
        };
        match table {
            Some(table) => self.called(table).any(has),
            None => self.schema.tables().any(|(_, t)| has(t)),
        }
    }

    fn has_index_on(&self, table: &str, columns: &[String]) -> bool {
        let on = |i: &Index| {
            let names = i.parts.iter().map(|p| p.column.as_str());
            i.parts.len() == columns.len()
                && names.zip(columns).all(|(a, b)| a.eq_ignore_ascii_case(b))
        };
        self.called(table)
            .any(|t| t.indexes.iter().chain(&t.invisible).any(on))
    }

    fn primary_key(&self, table: &str) -> Option<String> {
        let key = self.called(table).find_map(|t| t.primary());
        key.map(|i| i.name.clone())
    }

    /// A dump does not keep their names here, and dropping them blocks nothing.
    fn foreign_keys(&self, _: &str) -> Vec<String> {
        vec![]
    }
}

// ---- Oracle ----

const ONLINE: &str = "use ONLINE, which needs the Enterprise Edition";
const UPDATED: &str = "while every row is updated";

/// The type of a computed column that names none.
static NUMBER: std::sync::LazyLock<Vec<Token>> =
    std::sync::LazyLock::new(|| vec![Token::make_word("number", None)]);

/// The changes of an ALTER TABLE of Oracle, which stand side by side without commas.
fn clauses<'a>(words: &Words<'a>) -> Vec<Words<'a>> {
    let mut starts = vec![0];
    let mut depth = 0;
    for (i, t) in words.left.iter().enumerate() {
        match t {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            _ => {}
        }
        // `MODIFY a DROP IDENTITY` is one change.
        let first = &words.left[*starts.last().expect("never empty")];
        let next = is(t, "ADD") || is(t, "MODIFY") || is(t, "DROP") && !is(first, "MODIFY");
        if i > 0 && depth == 0 && next {
            starts.push(i);
        }
    }
    starts.push(words.left.len());
    let parts = starts.windows(2).map(|w| Words {
        left: &words.left[w[0]..w[1]],
    });
    parts.collect()
}

/// Leaves out PL/SQL, whose statements do not run now or are not seen as such. A
/// block ends with a slash on a line of its own.
fn without_blocks(sql: &str) -> String {
    let mut inside = false;
    let mut out = String::new();
    for line in sql.lines() {
        let words: Vec<String> = line
            .split_whitespace()
            .take(5)
            .map(str::to_uppercase)
            .collect();
        let word = |i: usize| words.get(i).map_or("", |w| w.as_str());
        let mut at = 1;
        if word(at) == "OR" {
            at += 2;
        }
        if ["EDITIONABLE", "NONEDITIONABLE"].contains(&word(at)) {
            at += 1;
        }
        let kinds = ["TRIGGER", "PROCEDURE", "FUNCTION", "PACKAGE", "TYPE"];
        let start = word(0).trim_end_matches(';');
        inside |= ["BEGIN", "DECLARE"].contains(&start)
            || word(0) == "CREATE" && kinds.contains(&word(at));
        if !inside {
            out.push_str(line);
        }
        out.push('\n');
        if line.trim() == "/" {
            inside = false;
        }
    }
    out
}

/// The type at the start of a column definition, up to its first option.
fn type_of<'a>(words: &Words<'a>) -> Words<'a> {
    let options = [
        "DEFAULT",
        "NOT",
        "NULL",
        "CONSTRAINT",
        "CHECK",
        "UNIQUE",
        "PRIMARY",
        "REFERENCES",
        "GENERATED",
        "AS",
        "VISIBLE",
        "INVISIBLE",
        "ENABLE",
        "DISABLE",
        "NOVALIDATE",
        "VALIDATE",
        "ENCRYPT",
        "DECRYPT",
        "SORT",
        "COLLATE",
        "DROP",
    ];
    let end = words.position(&options).unwrap_or(words.left.len());
    Words {
        left: &words.left[..end],
    }
}

/// The name and the numbers of a type: `number(12,2)`.
fn sizes(data_type: &str) -> (String, Vec<i64>) {
    let (name, rest) = data_type.split_once('(').unwrap_or((data_type, ""));
    let (inside, after) = rest.split_once(')').unwrap_or((rest, ""));
    let numbers = inside.split(|c: char| !c.is_ascii_digit() && c != '-');
    let mut numbers: Vec<i64> = numbers.filter_map(|n| n.parse().ok()).collect();
    let name = match name.trim() {
        "varchar" => "varchar2",
        "integer" | "int" | "smallint" => return ("number".into(), vec![38, 0]),
        "decimal" | "numeric" => "number",
        other => other,
    };
    if name.starts_with("timestamp") && numbers.is_empty() {
        numbers.push(6);
    }
    (format!("{name}{after}"), numbers)
}

/// What Oracle does when a column gets another type.
#[derive(PartialEq)]
enum Retype {
    /// Only the definition changes.
    Quick,
    /// All values are looked at, and the change fails if one does not fit.
    Checks,
    Rewrites,
    /// Refused unless the column is empty.
    Fails,
}

fn retype(old: &str, new: &str) -> Retype {
    let ((from, a), (to, b)) = (sizes(old), sizes(new));
    let text = |t: &str| ["varchar2", "char"].contains(&t);
    let wide = |t: &str| ["nvarchar2", "nchar"].contains(&t);
    let length = |n: &[i64]| n.first().copied().unwrap_or(1);
    let longer = length(&b) >= length(&a);
    // Decimal digits of a float, whose precision counts bits.
    let digits = |n: &[i64]| n.first().copied().unwrap_or(126) * 30103 / 100_000;
    let quick = |fits: bool| if fits { Retype::Quick } else { Retype::Fails };
    match (from.as_str(), to.as_str()) {
        _ if from == to && a == b => Retype::Quick,
        ("number" | "float", "number") if b.is_empty() => Retype::Quick,
        ("number", "number") if !a.is_empty() => {
            let scale = |n: &[i64]| n.get(1).copied().unwrap_or(0);
            let whole = |n: &[i64]| n[0] - scale(n);
            quick(whole(&b) >= whole(&a) && scale(&b) >= scale(&a))
        }
        ("number", "float") if !a.is_empty() => quick(digits(&b) >= a[0].min(37)),
        ("float", "float") => quick(digits(&b) >= digits(&a)),
        // A number without a limit fits into nothing else.
        ("number", "number" | "float") => Retype::Fails,
        // Refused with and without rows.
        (x, y) if x != y && (x.ends_with("lob") || y.ends_with("lob")) => Retype::Quick,
        // Fixed lengths are filled up.
        ("char" | "nchar", y) if y == from && a != b && longer => Retype::Rewrites,
        ("char", "varchar2") | ("nchar", "nvarchar2") if longer => Retype::Quick,
        ("varchar2" | "nvarchar2" | "raw", y) if y == from && longer => Retype::Quick,
        ("varchar2" | "nvarchar2" | "raw" | "char" | "nchar", y) if y == from => Retype::Checks,
        (x, y) if text(x) && (text(y) || wide(y)) || wide(x) && wide(y) => Retype::Rewrites,
        ("date", "timestamp") => Retype::Quick,
        ("timestamp", "date") => Retype::Rewrites,
        (x, y) => quick(x == y && longer),
    }
}

impl Migrations<'_> {
    fn alter_oracle(
        &mut self,
        table: &str,
        mut words: Words,
        found: &mut Vec<Diagnostic>,
    ) -> Result<Vec<Effect>, String> {
        if words.eat("ADD") {
            let mut inside = words.clone();
            let list = inside.group().map_or(vec![words.clone()], |g| g.parts());
            let mut effects = vec![];
            for part in list {
                let mut constraint = part.clone();
                let name = match constraint.eat("CONSTRAINT") {
                    true => constraint.name(),
                    false => None,
                };
                let kinds = ["PRIMARY KEY", "UNIQUE", "FOREIGN KEY", "CHECK"];
                if name.is_some() || kinds.iter().any(|k| constraint.clone().eat(k)) {
                    effects.extend(self.constrain(table, name, constraint));
                } else {
                    effects.extend(self.add_oracle(table, part, found)?);
                }
            }
            return Ok(effects);
        }
        if words.eat("MODIFY") {
            if words.eat("CONSTRAINT") {
                return Ok(vec![]);
            }
            let mut inside = words.clone();
            let list = inside.group().map_or(vec![words.clone()], |g| g.parts());
            let mut effects = vec![];
            for part in list {
                effects.extend(self.modify_oracle(table, part, found)?);
            }
            return Ok(effects);
        }
        if words.eat("DROP") {
            if words.eat("PRIMARY KEY") {
                if let Some(t) = self.schema.table_mut(table) {
                    t.indexes.retain(|i| !i.primary);
                }
                return Ok(vec![]);
            }
            if words.eat("CONSTRAINT") {
                let name = words.name().unwrap_or_default();
                if let Some(t) = self.schema.table_mut(table) {
                    t.indexes.retain(|i| !i.name.eq_ignore_ascii_case(&name));
                }
                return Ok(vec![]);
            }
            let advice = "SET UNUSED hides a column at once, and DROP UNUSED COLUMNS CHECKPOINT 1000 can follow at a quiet time";
            if words.eat("UNUSED COLUMNS") {
                let why = "the columns are taken out of every row";
                return Ok(vec![effect(Level::Read, REWRITTEN, why)]);
            }
            let names = match words.eat("COLUMN") {
                true => words.name().into_iter().collect(),
                false => words.group().map_or(vec![], |g| g.columns()),
            };
            if names.is_empty() {
                return Ok(vec![]);
            }
            names.iter().for_each(|n| self.drop_column(table, n));
            let why = format!("`{}` is taken out of every row", names.join("`, `"));
            return Ok(vec![effect(Level::Read, REWRITTEN, why).advice(advice)]);
        }
        if words.eat("SET UNUSED") {
            words.eat_any(&["COLUMN"]);
            let names = match words.group() {
                Some(group) => group.columns(),
                None => words.name().into_iter().collect(),
            };
            names.iter().for_each(|n| self.drop_column(table, n));
            return Ok(vec![]);
        }
        if words.eat("RENAME COLUMN") {
            let old = words.name();
            words.eat("TO");
            if let (Some(old), Some(new), Some(t)) =
                (old, words.name(), self.schema.table_mut(table))
            {
                rename_column(t, &old, &new);
            }
            return Ok(vec![]);
        }
        if words.eat("MOVE") && !words.has("ONLINE") {
            let why = "MOVE without ONLINE, after which the indexes have to be rebuilt as well";
            return Ok(vec![effect(Level::Read, COPIED, why).advice(ONLINE)]);
        }
        Ok(vec![])
    }

    fn constrain(&mut self, table: &str, name: Option<String>, mut words: Words) -> Vec<Effect> {
        let (disabled, novalidate) = (words.has("DISABLE"), words.has("NOVALIDATE"));
        let later = "add it with NOVALIDATE, and VALIDATE it in a second statement, which lets writes through";
        if words.eat("FOREIGN KEY") {
            words.group();
            words.eat("REFERENCES");
            let parent = self.table_name(&mut words);
            if disabled || novalidate {
                return vec![];
            }
            let why = "every row is checked against the new foreign key";
            return vec![Effect {
                also: parent,
                ..effect(Level::Read, CHECKED, why).advice(later)
            }];
        }
        if words.eat("CHECK") {
            if disabled || novalidate {
                return vec![];
            }
            let why = "every row is checked against the new condition";
            return vec![effect(Level::Read, CHECKED, why).advice(later)];
        }
        if !words.eat("PRIMARY KEY") && !words.eat("UNIQUE") {
            return vec![];
        }
        let Some(columns) = words.group() else {
            return vec![];
        };
        if disabled {
            return vec![];
        }
        // One that is there already serves, even if it is not unique.
        let wanted = columns.columns();
        let served = self.schema.table(table).is_some_and(|t| {
            t.indexes.iter().any(|i| {
                let own: Vec<&String> = i.parts.iter().map(|p| &p.column).collect();
                own.len() >= wanted.len() && wanted.iter().all(|w| own[..wanted.len()].contains(&w))
            })
        });
        self.add_index(table, name, true, &columns);
        if served && novalidate {
            return vec![];
        }
        if served {
            let why = "every row is checked against the new key";
            return vec![effect(Level::Read, CHECKED, why).advice(later)];
        }
        let why = "the index of the key is built along with it";
        let advice =
            "create the index with ONLINE first, and add the key with USING INDEX and NOVALIDATE";
        vec![effect(Level::Read, INDEXED, why).advice(advice)]
    }

    fn add_oracle(
        &mut self,
        table: &str,
        mut words: Words,
        found: &mut Vec<Diagnostic>,
    ) -> Result<Vec<Effect>, String> {
        let name = words.name().ok_or("no column")?;
        let mut effects = vec![];
        let default = words.position(&["DEFAULT"]).map(|at| {
            let mut rest = Words {
                left: &words.left[at + 1..],
            };
            rest.eat("ON NULL");
            let options = [
                "NOT",
                "NULL",
                "CONSTRAINT",
                "CHECK",
                "UNIQUE",
                "PRIMARY",
                "REFERENCES",
            ];
            let end = rest.position(&options).unwrap_or(rest.left.len());
            Words {
                left: &rest.left[..end],
            }
        });
        let null = |w: &Words| w.left.len() == 1 && is(&w.left[0], "NULL");
        let default = default.filter(|d| !d.left.is_empty() && !null(d));
        let identity = words.has("IDENTITY");
        let computed = words.has("AS") && !identity;
        let mut definition = type_of(&words);
        let first = definition.left.first();
        let large = ["CLOB", "NCLOB", "BLOB"]
            .iter()
            .any(|t| first.is_some_and(|f| is(f, t)));
        // Values that are the same for all rows are only noted in the dictionary.
        let own = ["SYS_GUID", "NEXTVAL", "USER"];
        let differs = default
            .as_ref()
            .is_some_and(|d| large || d.left.iter().any(|t| own.iter().any(|w| is(t, w))));
        if identity || differs {
            let why = match identity {
                true => format!("every row gets a number for `{name}`"),
                false => format!("the default of `{name}` is written to every row"),
            };
            let advice = match identity {
                true => {
                    "add a plain column, fill it in batches, and let a sequence number new rows"
                }
                false => {
                    "add the column without a default, set the default for new rows, and fill old ones in batches"
                }
            };
            effects.push(effect(Level::Read, UPDATED, why).advice(advice));
        } else if words.has("UNIQUE") || words.has("PRIMARY") {
            let why = format!("the index of `{name}` is built along with it");
            effects.push(
                effect(Level::Read, INDEXED, why)
                    .advice("add the column first, then the index with ONLINE, and the key last"),
            );
        } else if default.is_some() && (words.has("CHECK") || words.has("REFERENCES")) {
            let why = "every row is checked against the new condition";
            effects.push(
                effect(Level::Read, CHECKED, why)
                    .advice("add the column first and the constraint later, with NOVALIDATE"),
            );
        }
        let required = words.has_all("NOT NULL") || words.has_all("PRIMARY KEY");
        if required && default.is_none() && !identity && !computed && self.in_use(table) {
            let why =
                "Oracle rejects this if the table has any row, unlike the empty one of a test";
            found.push(fails_on_rows(table, &name, why));
        }
        if computed && definition.left.is_empty() {
            definition.left = &NUMBER;
        }
        let mut column = self.column(table, &name, &definition)?;
        column.nullable = !required;
        column.has_default = default.is_some() || identity || computed;
        self.set_column(table, &name, column);
        Ok(effects)
    }

    fn modify_oracle(
        &mut self,
        table: &str,
        mut words: Words,
        found: &mut Vec<Diagnostic>,
    ) -> Result<Vec<Effect>, String> {
        let name = words.name().ok_or("no column")?;
        let known = self.schema.table(table).and_then(|t| t.column(&name));
        let mut new = known
            .cloned()
            .ok_or(format!("column `{name}` is not in the schema"))?;
        let mut effects = vec![];
        let definition = type_of(&words);
        if !definition.left.is_empty() {
            let column = self.column(table, &name, &definition)?;
            let (from, to) = (new.data_type.clone(), column.data_type.clone());
            let change = format!("`{name}` changes from {from} to {to}");
            let slowly =
                "add a new column, fill it in batches, and switch to it in a later release";
            match retype(&from, &to) {
                Retype::Quick => {}
                Retype::Checks => {
                    let why = format!(
                        "{change}, so all values are looked at, and one that is too long makes it fail"
                    );
                    effects.push(effect(Level::Read, CHECKED, why));
                }
                Retype::Rewrites => {
                    effects.push(effect(Level::Read, REWRITTEN, change).advice(slowly));
                }
                Retype::Fails => {
                    let why = "Oracle rejects this if the column has any value, unlike the empty one of a test";
                    let mut problem = fails(table, change, why);
                    problem.notes.push(slowly.into());
                    if self.in_use(table) {
                        found.push(problem);
                    }
                }
            }
            (new.data_type, new.class) = (column.data_type, column.class);
        }
        let unchecked = words.has("NOVALIDATE") || words.has("DISABLE");
        if words.has_all("NOT NULL") {
            if new.nullable && !unchecked {
                let why = format!("`{name}` becomes NOT NULL, so all rows are searched for NULL");
                effects.push(effect(Level::Read, CHECKED, why).advice(
                    "add it with NOVALIDATE, and VALIDATE the constraint in a second statement, which lets writes through",
                ));
            }
            new.nullable &= words.has("DISABLE");
        } else if words.has("NULL") && !words.has("DEFAULT") {
            new.nullable = true;
        }
        if words.has("CHECK") && !unchecked {
            let why = "every row is checked against the new condition";
            effects.push(effect(Level::Read, CHECKED, why));
        }
        new.has_default |= words.has("DEFAULT");
        self.set_column(table, &name, new);
        Ok(effects)
    }

    /// ALTER INDEX and RENAME.
    fn maintain_oracle(&mut self, mut words: Words) -> Vec<Diagnostic> {
        if words.eat("RENAME") {
            let from = self.table_name(&mut words);
            words.eat("TO");
            if let (Some(from), Some(to)) = (from, words.name()) {
                self.rename(&from, &to);
            }
            return vec![];
        }
        if !words.eat("ALTER INDEX") {
            return vec![];
        }
        let Some((schema, name)) = words.path() else {
            return vec![];
        };
        if !words.eat("REBUILD") || words.has("ONLINE") {
            return vec![];
        }
        let effect = effect(Level::Read, INDEXED, "REBUILD without ONLINE").advice(ONLINE);
        let table = self.table_of_index(schema.as_deref(), &name);
        table.map_or(vec![], |t| self.report(&t, vec![effect]))
    }
}

// ---- SQL Server ----

const ONLINE_ON: &str = "use WITH (ONLINE = ON), which needs the Enterprise Edition";

/// Ends each statement with a semicolon, which T-SQL does not ask for, and leaves out
/// procedures and the like. Everything stays on its line.
pub fn with_semicolons(sql: &str) -> String {
    let starts: [&[&str]; 19] = [
        &["ALTER", "TABLE"],
        &["ALTER", "INDEX"],
        &["CREATE"],
        &["DROP", "TABLE"],
        &["DROP", "INDEX"],
        &["EXEC"],
        &["EXECUTE"],
        &["INSERT"],
        &["UPDATE"],
        &["DELETE"],
        &["MERGE"],
        &["TRUNCATE"],
        &["DECLARE"],
        &["IF"],
        &["ELSE"],
        &["BEGIN"],
        &["END"],
        &["COMMIT"],
        &["PRINT"],
    ];
    let routines = ["PROCEDURE", "PROC", "FUNCTION", "TRIGGER", "VIEW"];
    let (mut depth, mut text, mut routine) = (0i64, false, false);
    let mut out = String::new();
    for line in sql.lines() {
        let words: Vec<String> = line
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|w| !w.is_empty())
            .take(5)
            .map(str::to_uppercase)
            .collect();
        let bare = depth <= 0 && !text;
        if bare && line.trim().eq_ignore_ascii_case("GO") {
            routine = false;
            out.push_str(";\n");
            continue;
        }
        let first = line.trim_start().starts_with(|c: char| c.is_alphabetic());
        let word = |i: usize| words.get(i).map_or("", |w| w.as_str());
        let named = |i: usize| routines.contains(&word(i));
        routine |= bare
            && first
            && ["CREATE", "ALTER"].contains(&word(0))
            && (named(1) || word(1) == "OR" && named(3));
        if routine {
            out.push('\n');
            continue;
        }
        let starts = starts
            .iter()
            .any(|s| s.iter().enumerate().all(|(i, w)| word(i) == *w));
        if bare && first && starts {
            out.push(';');
        }
        let mut comment = false;
        let mut before = ' ';
        for c in line.chars() {
            match c {
                '\'' if !comment => text = !text,
                '-' if before == '-' && !text => comment = true,
                '(' if !text && !comment => depth += 1,
                ')' if !text && !comment => depth -= 1,
                _ => {}
            }
            before = c;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Whether options hold `ONLINE = ON`.
fn is_online(words: &Words) -> bool {
    words
        .left
        .windows(3)
        .any(|w| is(&w[0], "ONLINE") && w[1] == Token::Eq && is(&w[2], "ON"))
}

/// Bytes that a decimal takes.
fn decimal_size(precision: i64) -> i64 {
    match precision {
        ..=9 => 5,
        10..=19 => 9,
        20..=28 => 13,
        _ => 17,
    }
}

fn retype_sqlserver(old: &str, new: &str) -> Retype {
    // The name, and what stands in parentheses: `max` is -1.
    let read = |t: &str| {
        let t = t.replace(' ', "").to_lowercase();
        let (name, rest) = t.split_once('(').unwrap_or((&t, ""));
        let name = match name {
            "numeric" | "dec" => "decimal",
            "integer" => "int",
            other => other,
        };
        let numbers = rest.trim_end_matches(')').split(',');
        let numbers = numbers.filter_map(|n| if n == "max" { Some(-1) } else { n.parse().ok() });
        let mut numbers: Vec<i64> = numbers.collect();
        let missing: &[i64] = match name {
            "decimal" => &[18, 0],
            "datetime2" | "datetimeoffset" | "time" => &[7],
            "varchar" | "nvarchar" | "varbinary" | "char" | "nchar" | "binary" => &[1],
            _ => &[],
        };
        numbers.extend(missing.iter().skip(numbers.len()));
        (name.to_string(), numbers)
    };
    let ((from, a), (to, b)) = (read(old), read(new));
    match from.as_str() {
        _ if from != to => Retype::Rewrites,
        _ if a == b => Retype::Quick,
        "varchar" | "nvarchar" | "varbinary" if a[0] > 0 && b[0] >= a[0] => Retype::Quick,
        "decimal" if a[1] == b[1] && decimal_size(a[0]) == decimal_size(b[0]) => Retype::Checks,
        _ => Retype::Rewrites,
    }
}

impl Migrations<'_> {
    /// What only T-SQL has. `None` if the statement is like that of others.
    fn statement_t_sql(&mut self, words: &mut Words) -> Option<Vec<Diagnostic>> {
        if words.eat_any(&["IF", "ELSE", "BEGIN"]) {
            let at = words.position(&["ALTER", "CREATE", "DROP", "EXEC", "UPDATE", "DELETE"])?;
            words.left = &words.left[at..];
        }
        if words.eat_any(&["EXEC", "EXECUTE"]) {
            // EF Core writes EXEC(N'CREATE INDEX ...') for some indexes.
            if let Some(group) = words.group() {
                let [Token::NationalStringLiteral(text) | Token::SingleQuotedString(text)] =
                    group.left
                else {
                    return Some(vec![]);
                };
                let text = text.replace("''", "'");
                let chunks = split_definitions(&text, self.rules()).unwrap_or_default();
                return Some(chunks.iter().flat_map(|c| self.statement(c)).collect());
            }
            self.rename_by_procedure(words);
            return Some(vec![]);
        }
        let mut index = words.clone();
        if index.eat("CREATE") {
            let unique = index.eat("UNIQUE");
            let clustered = index.eat("CLUSTERED");
            index.eat("NONCLUSTERED");
            index.eat("COLUMNSTORE");
            if !index.eat("INDEX") {
                return None;
            }
            let name = index.name();
            index.eat("ON");
            let table = self.table_name(&mut index)?;
            let columns = index.group().unwrap_or(Words { left: &[] });
            self.add_index(&table, name, unique, &columns);
            if is_online(&index) {
                return Some(vec![]);
            }
            let effect = match clustered {
                true => effect(
                    Level::Nothing,
                    REWRITTEN,
                    "a clustered index holds the rows themselves, so they are sorted anew",
                ),
                false => effect(Level::Read, INDEXED, "CREATE INDEX without ONLINE"),
            };
            return Some(self.report(&table, vec![effect.advice(ONLINE_ON)]));
        }
        if index.eat("DROP INDEX") {
            index.eat("IF EXISTS");
            let (table, name) = index.path()?;
            let table = match index.eat("ON") {
                true => self.table_name(&mut index),
                // `DROP INDEX orders.by_user`
                false => table,
            }?;
            return Some(self.drop_sqlserver(&table, &name, is_online(&index)));
        }
        if index.eat("ALTER INDEX") {
            let every = index.eat("ALL");
            let name = if every { None } else { index.name() };
            index.eat("ON");
            let table = self.table_name(&mut index)?;
            if !index.eat("REBUILD") || is_online(&index) {
                return Some(vec![]);
            }
            let why = match name {
                Some(name) => format!("REBUILD of `{name}` without ONLINE"),
                None => "REBUILD of all indexes without ONLINE".into(),
            };
            let effect = effect(Level::Nothing, INDEXED, why).advice(ONLINE_ON);
            return Some(self.report(&table, vec![effect]));
        }
        None
    }

    /// `sp_rename 'dbo.orders.total', 'amount', 'COLUMN'`
    fn rename_by_procedure(&mut self, words: &Words) {
        let mut words = words.clone();
        if words.name().as_deref() != Some("sp_rename") {
            return;
        }
        let texts: Vec<String> = words
            .left
            .iter()
            .filter_map(|t| match t {
                Token::SingleQuotedString(s) | Token::NationalStringLiteral(s) => {
                    Some(s.replace(['[', ']', '"'], "").to_lowercase())
                }
                _ => None,
            })
            .collect();
        let [old, new, kind @ ..] = texts.as_slice() else {
            return;
        };
        let path: Vec<&str> = old.split('.').collect();
        let key = |p: &[&str]| {
            let schema = p.len().checked_sub(2).map(|i| p[i]);
            self.schema.table_key(schema, p.last()?)
        };
        match kind.first().map(|k| k.as_str()) {
            Some("column") => {
                let (column, table) = path.split_last().expect("never empty");
                if let Some(t) = key(table).and_then(|t| self.schema.table_mut(&t)) {
                    rename_column(t, column, new);
                }
            }
            Some("index") => {
                let (index, table) = path.split_last().expect("never empty");
                if let Some(t) = key(table).and_then(|t| self.schema.table_mut(&t)) {
                    let same = |i: &&mut Index| i.name.eq_ignore_ascii_case(index);
                    t.indexes
                        .iter_mut()
                        .filter(same)
                        .for_each(|i| i.name = new.clone());
                }
            }
            _ => {
                if let Some(table) = key(&path) {
                    self.rename(&table, new);
                }
            }
        }
    }

    /// Drops an index or a key. Without the clustered one, the rows move to a heap.
    fn drop_sqlserver(&mut self, table: &str, name: &str, online: bool) -> Vec<Diagnostic> {
        let effects = self.drop_key(table, name, online);
        self.report(table, effects)
    }

    fn drop_key(&mut self, table: &str, name: &str, online: bool) -> Vec<Effect> {
        let Some(t) = self.schema.table_mut(table) else {
            return vec![];
        };
        let same = |i: &Index| i.name.eq_ignore_ascii_case(name);
        let clustered = t.indexes.iter().any(|i| same(i) && i.clustered);
        t.indexes.retain(|i| !same(i));
        if !clustered || online {
            return vec![];
        }
        let why =
            format!("`{name}` holds the rows themselves, which move and change all other indexes");
        vec![effect(Level::Nothing, REWRITTEN, why).advice(ONLINE_ON)]
    }

    fn alter_sqlserver(
        &mut self,
        table: &str,
        mut words: Words,
        found: &mut Vec<Diagnostic>,
    ) -> Result<Vec<Effect>, String> {
        let unchecked = words.eat("WITH NOCHECK");
        let checked = words.eat("WITH CHECK");
        let online = is_online(&words);
        if words.eat("CHECK CONSTRAINT") {
            let why = "every row is checked against the constraint";
            return Ok(match checked {
                true => vec![effect(Level::Nothing, CHECKED, why)],
                false => vec![],
            });
        }
        if words.eat("REBUILD") {
            let why = "REBUILD without ONLINE";
            return Ok(match online {
                true => vec![],
                false => vec![effect(Level::Nothing, REWRITTEN, why).advice(ONLINE_ON)],
            });
        }
        if words.eat("DROP") {
            let mut effects = vec![];
            let mut column = false;
            for mut part in words.parts() {
                if part.eat("COLUMN") {
                    column = true;
                } else if part.eat("CONSTRAINT") {
                    column = false;
                }
                part.eat("IF EXISTS");
                let name = part.name().unwrap_or_default();
                match column {
                    true => self.drop_column(table, &name),
                    false => effects.extend(self.drop_key(table, &name, online)),
                }
            }
            return Ok(effects);
        }
        if words.eat("ALTER COLUMN") {
            return self.retype_column(table, words, online);
        }
        if !words.eat("ADD") {
            return Ok(vec![]);
        }
        let mut effects = vec![];
        for part in words.parts() {
            let mut constraint = part.clone();
            let name = match constraint.eat("CONSTRAINT") {
                true => constraint.name(),
                false => None,
            };
            let kinds = ["PRIMARY", "UNIQUE", "FOREIGN", "CHECK", "DEFAULT"];
            if name.is_some() || kinds.iter().any(|k| constraint.clone().eat(k)) {
                effects.extend(self.constrain_sqlserver(
                    table,
                    name,
                    constraint,
                    (unchecked, online),
                ));
            } else {
                effects.extend(self.add_sqlserver(table, part, unchecked, found)?);
            }
        }
        Ok(effects)
    }

    fn constrain_sqlserver(
        &mut self,
        table: &str,
        name: Option<String>,
        mut words: Words,
        (unchecked, online): (bool, bool),
    ) -> Vec<Effect> {
        // Checking the rows later holds the table just as long, so that is no advice.
        let trust = "WITH NOCHECK skips the rows that are there, but SQL Server then does not trust the constraint";
        if words.eat("FOREIGN KEY") {
            words.group();
            words.eat("REFERENCES");
            let parent = self.table_name(&mut words);
            let why = "every row is checked against the new foreign key";
            return match unchecked {
                true => vec![],
                false => vec![Effect {
                    also: parent,
                    ..effect(Level::Nothing, CHECKED, why).advice(trust)
                }],
            };
        }
        if words.eat("CHECK") {
            let why = "every row is checked against the new condition";
            return match unchecked {
                true => vec![],
                false => vec![effect(Level::Nothing, CHECKED, why).advice(trust)],
            };
        }
        let primary = words.eat("PRIMARY KEY");
        if !primary && !words.eat("UNIQUE") {
            return vec![];
        }
        let clustered = words.eat("CLUSTERED");
        let apart = words.eat("NONCLUSTERED");
        let Some(columns) = words.group() else {
            return vec![];
        };
        self.add_index(table, name, true, &columns);
        if let Some(t) = self.schema.table_mut(table) {
            // A primary key orders the rows if nothing else does.
            let first = !t.indexes.iter().any(|i| i.clustered);
            if let Some(index) = t.indexes.last_mut() {
                index.primary = primary;
                index.clustered = clustered || primary && !apart && first;
            }
        }
        if online {
            return vec![];
        }
        let why = "the index of the key is built along with it";
        vec![effect(Level::Nothing, INDEXED, why).advice(ONLINE_ON)]
    }

    fn add_sqlserver(
        &mut self,
        table: &str,
        mut words: Words,
        unchecked: bool,
        found: &mut Vec<Diagnostic>,
    ) -> Result<Vec<Effect>, String> {
        let name = words.name().ok_or("no column")?;
        let computed = words.eat("AS");
        let required = words.has_all("NOT NULL") || words.has("PRIMARY");
        let identity = words.has("IDENTITY");
        let first = words.left.first();
        let version = ["ROWVERSION", "TIMESTAMP"]
            .iter()
            .any(|t| first.is_some_and(|f| is(f, t)));
        let default = words.position(&["DEFAULT"]);
        let filled = default.is_some() && (required || words.has_all("WITH VALUES"));
        let mut effects = vec![];
        let own = ["NEWID", "NEWSEQUENTIALID", "NEXT"];
        let differs = default.is_some_and(|at| {
            let rest = &words.left[at + 1..];
            rest.iter().any(|t| own.iter().any(|w| is(t, w)))
        });
        let definition = type_of_sqlserver(&words);
        let large = [
            "XML",
            "TEXT",
            "NTEXT",
            "IMAGE",
            "GEOGRAPHY",
            "GEOMETRY",
            "MAX",
        ];
        let large = definition
            .left
            .iter()
            .any(|t| large.iter().any(|w| is(t, w)));
        let checked = !unchecked && (words.has("CHECK") || words.has("REFERENCES"));
        let why = if computed && words.has("PERSISTED") {
            Some(format!("`{name}` is computed and stored for every row"))
        } else if identity || version {
            Some(format!("every row gets a value for `{name}`"))
        } else if filled && (differs || large) {
            Some(format!("the default of `{name}` is written to every row"))
        } else if filled && checked {
            Some(format!(
                "`{name}` comes with a constraint, so its default is written to every row"
            ))
        } else {
            None
        };
        if let Some(why) = why {
            let advice = "add the column as NULL, fill it in batches, and add the rest later";
            effects.push(effect(Level::Nothing, UPDATED, why).advice(advice));
        } else if checked {
            let why = "every row is checked against the new condition";
            effects.push(effect(Level::Nothing, CHECKED, why));
        } else if words.has("UNIQUE") || words.has("PRIMARY") {
            let why = format!("the index of `{name}` is built along with it");
            effects.push(effect(Level::Nothing, INDEXED, why));
        }
        if required && default.is_none() && !identity && !computed && !version && self.in_use(table)
        {
            let why =
                "SQL Server rejects this if the table has any row, unlike the empty one of a test";
            found.push(fails_on_rows(table, &name, why));
        }
        let mut column = match computed {
            true => self.column(table, &name, &Words { left: &NUMBER })?,
            false => self.column(table, &name, &definition)?,
        };
        column.nullable = !required;
        column.has_default = default.is_some() || identity || computed || version;
        self.set_column(table, &name, column);
        Ok(effects)
    }

    fn retype_column(
        &mut self,
        table: &str,
        mut words: Words,
        online: bool,
    ) -> Result<Vec<Effect>, String> {
        let name = words.name().ok_or("no column")?;
        // `ALTER COLUMN a ADD PERSISTED` and the like
        if words.clone().eat_any(&["ADD", "DROP"]) {
            return Ok(match words.has("PERSISTED") && words.eat("ADD") {
                true => vec![effect(
                    Level::Nothing,
                    UPDATED,
                    format!("`{name}` is computed and stored for every row"),
                )],
                false => vec![],
            });
        }
        let known = self.schema.table(table).and_then(|t| t.column(&name));
        let old = known
            .cloned()
            .ok_or(format!("column `{name}` is not in the schema"))?;
        let new = self.column(table, &name, &type_of_sqlserver(&words))?;
        let required = words.has_all("NOT NULL");
        let (from, to) = (old.data_type.clone(), new.data_type.clone());
        let change = format!("`{name}` changes from {from} to {to}");
        let slowly = "add a new column, fill it in batches, and switch to it in a later release";
        let mut effects = vec![];
        match retype_sqlserver(&from, &to) {
            Retype::Rewrites => {
                effects.push(effect(Level::Nothing, REWRITTEN, change).advice(slowly));
            }
            Retype::Checks => {
                let why = format!("{change}, so all values are looked at");
                effects.push(effect(Level::Nothing, CHECKED, why).advice(ONLINE_ON));
            }
            _ if required && old.nullable => {
                let why = format!("`{name}` becomes NOT NULL, so all rows are searched for NULL");
                effects.push(effect(Level::Nothing, CHECKED, why).advice(ONLINE_ON));
            }
            _ => {}
        }
        let column = Column {
            nullable: !required,
            has_default: old.has_default,
            generated: old.generated,
            ..new
        };
        self.set_column(table, &name, column);
        Ok(if online { vec![] } else { effects })
    }
}

/// The type at the start of a column definition.
fn type_of_sqlserver<'a>(words: &Words<'a>) -> Words<'a> {
    let options = [
        "DEFAULT",
        "NOT",
        "NULL",
        "CONSTRAINT",
        "CHECK",
        "UNIQUE",
        "PRIMARY",
        "REFERENCES",
        "IDENTITY",
        "PERSISTED",
        "SPARSE",
        "WITH",
        "COLLATE",
        "ROWGUIDCOL",
        "MASKED",
        "GENERATED",
        "HIDDEN",
        "INDEX",
        "FOREIGN",
    ];
    let end = words.position(&options).unwrap_or(words.left.len());
    Words {
        left: &words.left[..end],
    }
}
