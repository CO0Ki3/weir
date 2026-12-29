//! Finds the queries an application ran in the log of its database: the general
//! log of MySQL or the JSON log of PostgreSQL. A log holds whatever reached the
//! server, so the language and the ORM do not matter.

use crate::chunk::{Chunk, split_statements};
use crate::migration::with_semicolons;
use crate::origin;
use crate::rules::{Engine, Rules};
use crate::shape::shape;
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, BufRead};

/// Tables that migration tools keep for themselves.
const BOOKKEEPING: &[&str] = &[
    "databasechangelog",
    "databasechangeloglock",
    "flyway_schema_history",
    "schema_migrations",
    "ar_internal_metadata",
    "_prisma_migrations",
    "__drizzle_migrations",
    "alembic_version",
    "django_migrations",
    "typeorm_metadata",
    // TypeORM and Laravel
    "migrations",
    "sequelizemeta",
    "knex_migrations",
    "knex_migrations_lock",
    "__efmigrationshistory",
    "goose_db_version",
];

/// Tables that Prisma 8 keeps in a schema of its own. Their names are ordinary words.
const PRISMA: &[&str] = &["signatures", "config", "ledger", "contract"];

/// Databases and schemas that belong to the server.
const SYSTEM: &[&str] = &["information_schema", "performance_schema", "mysql", "sys"];
const POSTGRES_SYSTEM: &[&str] = &[
    "information_schema",
    "pg_catalog",
    "current_schema",
    "current_database",
    "to_regclass",
];

#[derive(Debug, Default)]
pub struct Collected {
    /// Distinct queries in a stable order, each after lines that say where it
    /// comes from, if that is known.
    pub queries: Vec<String>,
    /// Text that could not be split into tokens.
    pub unreadable: usize,
}

/// A statement as the log has it.
#[derive(Default)]
struct Logged<'a> {
    sql: Cow<'a, str>,
    /// Declared types, such as `@p0 nvarchar(4000), @p1 int`.
    params: Cow<'a, str>,
    /// The connection it came over, if the log says so.
    session: Cow<'a, str>,
    /// Values that are not in the text.
    values: Cow<'a, str>,
    /// Fetches more rows of a statement that was logged before.
    continues: bool,
}

/// How many other statements can stand between two runs of one. Loading an entry
/// can take several.
const BETWEEN: usize = 9;

struct Run {
    query: usize,
    /// Where it was last.
    at: usize,
    count: usize,
    values: u64,
    differs: bool,
}

/// Follows one connection to see which queries run again and again.
#[derive(Default)]
struct Session {
    position: usize,
    /// Queries since the last end of a transaction.
    together: usize,
    /// Those that can still go on, which are few.
    runs: Vec<Run>,
}

impl Session {
    /// Counts a run and returns how many there are in a row, and whether the
    /// values differ.
    fn count(&mut self, query: usize, values: u64) -> (usize, bool) {
        self.position += 1;
        self.together += 1;
        let now = self.position;
        self.runs.retain(|r| now - r.at <= BETWEEN + 1);
        if let Some(run) = self.runs.iter_mut().find(|r| r.query == query) {
            run.at = now;
            run.count += 1;
            run.differs |= run.values != values;
            return (run.count, run.differs);
        }
        self.runs.push(Run {
            query,
            at: now,
            count: 1,
            values,
            differs: false,
        });
        (1, false)
    }

    /// A transaction is one piece of work, and the next one another, such as the
    /// next test. Unless each query has its own, as without a service around them.
    fn end_transaction(&mut self) {
        if self.together > 1 {
            self.runs.clear();
        }
        self.together = 0;
    }

    /// Tests write their data first. What was read before belongs to another one.
    fn write(&mut self) {
        self.runs.clear();
        self.together += 1;
    }
}

/// What is known about a query after all its runs.
struct Seen {
    key: String,
    origins: BTreeSet<String>,
    sql: String,
    /// The most runs in a row, and whether their values differed.
    runs: (usize, bool),
}

/// What a statement means here. All statements of one shape mean the same.
#[derive(Clone, Copy)]
struct Meaning {
    ends_transaction: bool,
    /// Its place in `Collector::seen`, if it is a query of the application.
    query: Option<usize>,
    kind: Kind,
}

#[derive(Clone, Copy)]
enum Kind {
    Write,
    /// By the number of its text without values.
    Read(usize),
    /// A read whose repetition says nothing.
    Uncounted,
}

/// How many shapes to remember. Text that differs in more than its values, such
/// as in the length of a list, would fill the memory otherwise.
const SHAPES: usize = 50_000;

/// Reads logs line by line, so that they need not fit into memory.
pub struct Collector {
    rules: &'static Rules,
    seen: Vec<Seen>,
    /// Places in `seen` by fingerprint and types.
    places: HashMap<String, usize>,
    /// Numbers of fingerprints.
    texts: HashMap<String, usize>,
    /// By shape and types. `None` for several statements in one text.
    known: HashMap<String, Option<Meaning>>,
    sessions: HashMap<String, Session>,
    /// `sp_prepexec` of SQL Server returns a number that later calls name.
    prepared: HashMap<(String, String), (String, String)>,
    unreadable: usize,
    /// Changes to the schema, in the order of the log, if they are wanted.
    changes: Option<Vec<String>>,
}

/// Starts of statements that `weir migration` reads.
const CHANGES: &[&[&str]] = &[
    &["ALTER", "TABLE"],
    &["CREATE", "TABLE"],
    &["CREATE", "UNLOGGED", "TABLE"],
    &["CREATE", "INDEX"],
    &["CREATE", "UNIQUE", "INDEX"],
    &["CREATE", "FULLTEXT", "INDEX"],
    &["CREATE", "SPATIAL", "INDEX"],
    &["CREATE", "BITMAP", "INDEX"],
    &["CREATE", "CLUSTERED"],
    &["CREATE", "NONCLUSTERED"],
    &["CREATE", "UNIQUE", "CLUSTERED"],
    &["CREATE", "UNIQUE", "NONCLUSTERED"],
    &["ALTER", "INDEX"],
    &["DROP", "TABLE"],
    &["DROP", "INDEX"],
    &["RENAME"],
    &["OPTIMIZE"],
    &["REINDEX"],
    &["CLUSTER"],
    &["VACUUM"],
    &["SET", "FOREIGN_KEY_CHECKS"],
    // How long a change waits for others
    &["SET", "LOCK_TIMEOUT"],
    &["SET", "LOCAL", "LOCK_TIMEOUT"],
    &["SET", "SESSION", "LOCK_TIMEOUT"],
    &["SET", "LOCK_WAIT_TIMEOUT"],
    &["SET", "SESSION", "LOCK_WAIT_TIMEOUT"],
];

/// Whether a text may change the schema, from its first word.
fn may_change(sql: &str) -> bool {
    let mut rest = sql.trim_start();
    while let Some(comment) = rest.strip_prefix("/*") {
        rest = comment.split_once("*/").map_or("", |(_, r)| r).trim_start();
    }
    let word = rest.split(|c: char| !c.is_ascii_alphabetic()).next();
    let word = word.unwrap_or_default();
    // A tool can send a whole file at once.
    rest.contains(';')
        || rest.starts_with("--")
        || CHANGES.iter().any(|c| c[0].eq_ignore_ascii_case(word))
}

/// Whether a batch of T-SQL, which can hold many statements, may change the schema.
fn changes_t_sql(sql: &str) -> bool {
    let sql = sql.to_ascii_lowercase();
    let changes = [
        "alter table",
        "alter index",
        "create table",
        "drop table",
        "drop index",
        "sp_rename",
    ];
    changes.iter().any(|c| sql.contains(c)) || sql.contains("create ") && sql.contains(" index ")
}

impl Collector {
    pub fn new(rules: &'static Rules) -> Collector {
        Collector {
            rules,
            seen: vec![],
            places: HashMap::new(),
            texts: HashMap::new(),
            known: HashMap::new(),
            sessions: HashMap::new(),
            prepared: HashMap::new(),
            unreadable: 0,
            changes: None,
        }
    }

    /// Keeps changes to the schema as well.
    pub fn with_changes(mut self) -> Collector {
        self.changes = Some(vec![]);
        self
    }

    /// Changes to the schema, without those that migration tools make for themselves.
    pub fn changes(&mut self) -> Vec<String> {
        self.changes.take().unwrap_or_default()
    }

    fn note_changes(&mut self, sql: &str) {
        let Some(changes) = &mut self.changes else {
            return;
        };
        let t_sql = self.rules.is_sqlserver();
        let sql = match t_sql {
            true => Cow::Owned(with_semicolons(sql)),
            false => Cow::Borrowed(sql),
        };
        for chunk in split_statements(&sql, self.rules).unwrap_or_default() {
            // `IF @name IS NOT NULL EXEC(N'ALTER TABLE ...')` and `EXEC sp_rename ...`
            if t_sql && (chunk.starts_with(&["EXEC"]) || chunk.starts_with(&["IF"])) {
                if changes_t_sql(&chunk.text()) {
                    changes.push(chunk.untagged());
                }
                continue;
            }
            let wanted = CHANGES.iter().any(|c| chunk.starts_with(c));
            // Other words, such as the name of a column, say nothing.
            let word = match chunk.has_word("TABLE") {
                true => "TABLE",
                false => "ON",
            };
            let path = chunk.path_after(word).or_else(|| chunk.path_after("INDEX"));
            let names = path.map(|(schema, name)| schema.into_iter().chain([name]).collect());
            let names: Vec<String> = names.unwrap_or_default();
            if wanted && !is_internal(&names, self.rules) {
                changes.push(chunk.untagged());
            }
        }
    }

    /// Reads one log. It can hold binary values, which are not valid UTF-8.
    pub fn read(&mut self, mut log: impl BufRead) -> io::Result<()> {
        // Several logs can use the same number for a connection.
        self.sessions.clear();
        self.prepared.clear();
        let mut general = General::default();
        let mut buffer = vec![];
        loop {
            buffer.clear();
            if log.read_until(b'\n', &mut buffer)? == 0 {
                break;
            }
            let mut line = buffer.as_slice();
            if let Some(rest) = line.strip_suffix(b"\n") {
                line = rest.strip_suffix(b"\r").unwrap_or(rest);
            }
            let line = String::from_utf8_lossy(line);
            match self.rules.engine {
                Engine::MySql | Engine::MariaDb => {
                    if let Some((id, sql)) = general.line(&line) {
                        self.statement(from_general(&id, &sql));
                    }
                }
                Engine::PostgreSql => postgres_statement(&line)
                    .into_iter()
                    .for_each(|l| self.statement(l)),
                Engine::SqlServer => self.sqlserver_statement(&line),
                Engine::Sqlite | Engine::Oracle => plain_statement(&line)
                    .into_iter()
                    .for_each(|l| self.statement(l)),
            }
        }
        if let Some((id, sql)) = general.open {
            self.statement(from_general(&id, &sql));
        }
        Ok(())
    }

    fn statement(&mut self, logged: Logged) {
        if !self.sessions.contains_key(&*logged.session) {
            let name = logged.session.clone().into_owned();
            self.sessions.insert(name, Session::default());
        }
        let t_sql = self.rules.is_sqlserver();
        let may = |sql: &str| {
            if t_sql {
                changes_t_sql(sql)
            } else {
                may_change(sql)
            }
        };
        if self.changes.is_some() && may(&logged.sql) {
            self.note_changes(&logged.sql);
        }
        let shape = shape(&logged.sql, self.rules);
        let Some(mut shape) = shape else {
            self.read_whole(&logged);
            return;
        };
        if !logged.params.is_empty() {
            shape.text.push('\0');
            shape.text.push_str(&logged.params);
        }
        match self.known.get(&shape.text) {
            Some(Some(meaning)) => {
                let origins = shape.tags.iter().filter_map(|t| origin::origin(t));
                self.count(*meaning, &logged, shape.values, origins);
            }
            Some(None) => {
                self.read_whole(&logged);
            }
            None => {
                let found = self.read_whole(&logged);
                if let Some(found) = found {
                    if self.known.len() >= SHAPES {
                        self.known.clear();
                    }
                    self.known.insert(shape.text, found);
                }
            }
        }
    }

    /// Reads a text with all its tokens. Returns what others of its shape mean, or
    /// nothing if it cannot be read.
    fn read_whole(&mut self, logged: &Logged) -> Option<Option<Meaning>> {
        let Ok(chunks) = split_statements(&logged.sql, self.rules) else {
            self.unreadable += 1;
            return None;
        };
        let mut only = None;
        let single = chunks.len() == 1;
        for chunk in chunks {
            let meaning = self.meaning(&chunk, &logged.params);
            let values = chunk.values();
            self.count(meaning, logged, values, chunk.origins());
            only = single.then_some(meaning);
        }
        Some(only)
    }

    fn meaning(&mut self, chunk: &Chunk, params: &str) -> Meaning {
        let rules = self.rules;
        let kinds = [
            "SELECT", "WITH", "INSERT", "REPLACE", "UPDATE", "DELETE", "MERGE",
        ];
        let wanted = kinds.iter().any(|k| chunk.starts_with(&[k]));
        // The JDBC driver of SQL Server sends `IF @@TRANCOUNT > 0 COMMIT TRAN`.
        let ends = ["COMMIT", "ROLLBACK", "BEGIN", "START"];
        let mut meaning = Meaning {
            ends_transaction: !wanted && ends.iter().any(|e| chunk.has_word(e)),
            query: None,
            kind: Kind::Uncounted,
        };
        // `SELECT @@version` and the like read no table.
        let connection = chunk.starts_with(&["SELECT"]) && !chunk.has_word("FROM")
            || rules.is_oracle() && reads_only_dual(chunk);
        if !wanted || connection || is_internal(&chunk.names(), rules) {
            return meaning;
        }
        // The types of the values can decide whether an index is used.
        let typed = match params {
            "" => String::new(),
            params => format!("-- params: {params}\n"),
        };
        let writes = ["INSERT", "UPDATE", "DELETE", "MERGE"];
        let reads = chunk.starts_with(&["SELECT"])
            || chunk.starts_with(&["WITH"]) && !writes.iter().any(|w| chunk.has_word(w));
        let fingerprint = chunk.fingerprint();
        let key = fingerprint.clone() + &typed;
        // Oracle lists a statement once for each table that it reads. A list of
        // values reads many rows at once already.
        meaning.kind = if !reads {
            Kind::Write
        } else if rules.is_oracle() || chunk.has_value_list() {
            Kind::Uncounted
        } else {
            let next = self.texts.len();
            Kind::Read(*self.texts.entry(fingerprint).or_insert(next))
        };
        let next = self.seen.len();
        let place = *self.places.entry(key.clone()).or_insert(next);
        if place == next {
            self.seen.push(Seen {
                key,
                origins: BTreeSet::new(),
                sql: typed + &chunk.untagged(),
                runs: (0, false),
            });
        }
        meaning.query = Some(place);
        meaning
    }

    fn count(
        &mut self,
        meaning: Meaning,
        logged: &Logged,
        values: u64,
        origins: impl IntoIterator<Item = String>,
    ) {
        let session = self.sessions.get_mut(&*logged.session);
        let session = session.expect("made for every statement");
        if meaning.ends_transaction {
            session.end_transaction();
        }
        let Some(place) = meaning.query else { return };
        let runs = match meaning.kind {
            Kind::Write => {
                session.write();
                (1, false)
            }
            Kind::Read(text) if !logged.continues => {
                let mut hasher = DefaultHasher::new();
                (values, &logged.values).hash(&mut hasher);
                session.count(text, hasher.finish())
            }
            Kind::Read(_) | Kind::Uncounted => (1, false),
        };
        let seen = &mut self.seen[place];
        seen.origins.extend(origins);
        seen.runs = seen.runs.max(runs);
    }

    pub fn finish(mut self) -> Collected {
        self.seen.sort_by(|a, b| a.key.cmp(&b.key));
        let write = |seen: Seen| {
            // A line break would end the comment.
            let lines = seen
                .origins
                .iter()
                .map(|o| format!("-- from: {}\n", o.replace(['\n', '\r'], " ")));
            let runs = match seen.runs {
                (0 | 1, _) => String::new(),
                (n, true) => format!("-- runs: {n}\n"),
                (n, false) => format!("-- runs: {n} same\n"),
            };
            lines.collect::<String>() + &runs + &seen.sql
        };
        Collected {
            queries: self.seen.into_iter().map(write).collect(),
            unreadable: self.unreadable,
        }
    }
}

pub fn collect(logs: &[String], rules: &'static Rules) -> Collected {
    let mut collector = Collector::new(rules);
    for log in logs {
        let read = collector.read(log.as_bytes());
        read.expect("text in memory can be read");
    }
    collector.finish()
}

/// `SELECT 1 FROM dual`, which drivers send to see if the server is there.
fn reads_only_dual(chunk: &Chunk) -> bool {
    let text = chunk.fingerprint();
    let froms = text.split(' ').filter(|w| *w == "from").count();
    chunk.starts_with(&["SELECT"]) && froms == 1 && text.ends_with("from dual")
}

/// Starts of names in the dictionary of Oracle. `user_` alone would also match
/// tables of an application.
const ORACLE_SYSTEM: &[&str] = &[
    "all_tab",
    "all_ind",
    "all_cons",
    "all_objects",
    "all_users",
    "all_sequences",
    "all_views",
    "all_synonyms",
    "all_mviews",
    "all_triggers",
    "dba_",
    "v$",
    "gv$",
    "v_$",
    "nls_",
    "user_tables",
    "user_tab_",
    "user_cons",
    "user_indexes",
    "user_ind_",
    "user_objects",
    "user_sequences",
    "user_views",
    "user_synonyms",
    "user_mviews",
    "user_triggers",
    "user_users",
    "user_role_privs",
    "user_sys_privs",
    "user_tablespaces",
    "user_recyclebin",
    "product_component_version",
];

fn is_internal(names: &[String], rules: &Rules) -> bool {
    let postgres = rules.is_postgres();
    let system = if postgres { POSTGRES_SYSTEM } else { SYSTEM };
    let prisma = |w: &[String]| w[0] == "prisma" && PRISMA.contains(&w[1].as_str());
    if names.windows(2).any(prisma) {
        return true;
    }
    names.iter().any(|n| {
        BOOKKEEPING.contains(&n.as_str())
            || system.contains(&n.as_str())
            // Catalog tables such as pg_class are often read without a schema.
            || (postgres && n.starts_with("pg_"))
            || (rules.is_sqlite() && n.starts_with("sqlite_"))
            || (rules.is_oracle() && ORACLE_SYSTEM.iter().any(|s| n.starts_with(s)))
    })
}

/// An entry of a JSON log. Most of its keys are not needed.
#[derive(Deserialize)]
struct Entry<'a> {
    #[serde(borrow, default)]
    message: Cow<'a, str>,
    #[serde(borrow, default)]
    session_id: Cow<'a, str>,
    #[serde(borrow, default)]
    detail: Cow<'a, str>,
}

/// The statement in a line of a JSON log.
fn postgres_statement(line: &str) -> Option<Logged<'_>> {
    let entry: Entry = serde_json::from_str(line).ok()?;
    if entry.message.starts_with("statement: ") {
        return Some(Logged {
            sql: after(entry.message, "statement: ".len()),
            session: entry.session_id,
            ..Logged::default()
        });
    }
    let (name, _) = entry.message.strip_prefix("execute ")?.split_once(": ")?;
    let continues = name.starts_with("fetch from ");
    let start = "execute : ".len() + name.len();
    let sql = after(entry.message, start);
    // Few statements have a pattern.
    let like = sql
        .as_bytes()
        .windows(4)
        .any(|w| w.eq_ignore_ascii_case(b"like"));
    Some(Logged {
        sql: match like {
            true => with_patterns(&sql, &entry.detail).into(),
            false => sql,
        },
        session: entry.session_id,
        values: entry.detail,
        continues,
        ..Logged::default()
    })
}

fn after(text: Cow<'_, str>, start: usize) -> Cow<'_, str> {
    match text {
        Cow::Borrowed(text) => text[start..].into(),
        Cow::Owned(mut text) => text.split_off(start).into(),
    }
}

/// One JSON object with the key `sql` per line. SQLite has no server that could
/// write a log, so the driver of the application has to, through its trace hook.
fn plain_statement(line: &str) -> Option<Logged<'static>> {
    let entry: serde_json::Value = serde_json::from_str(line).ok()?;
    let text = |key: &str| entry.get(key).map(|v| v.to_string()).unwrap_or_default();
    Some(Logged {
        sql: entry.get("sql")?.as_str()?.to_string().into(),
        session: text("session").into(),
        values: text("values").into(),
        ..Logged::default()
    })
}

impl Collector {
    /// A line of the output of `scripts/mssql-log-read.sql`. Drivers pass a query
    /// with parameters to a procedure, as text.
    fn sqlserver_statement(&mut self, line: &str) {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            return;
        };
        let text = entry.get("sql").and_then(|v| v.as_str());
        let text = text.unwrap_or_default();
        let session = entry.get("session").map(|s| s.to_string());
        let session = session.unwrap_or_default();
        let number = |text: &str| -> String {
            let text = text.trim_start();
            text.chars().take_while(char::is_ascii_digit).collect()
        };
        let lower = text.to_lowercase();
        let call = |name: &str| lower.find(name).map(|at| literals(&text[at..], 2));
        let declares = |s: &&String| s.trim_start().starts_with('@');
        if let Some(parts) = call("sp_executesql") {
            // The query, then the types of its parameters.
            let Some(sql) = parts.first() else { return };
            let params = parts.get(1).filter(declares).cloned().unwrap_or_default();
            self.statement(Logged {
                sql: with_values(sql, text).into(),
                params: params.into(),
                session: session.into(),
                values: text.into(),
                ..Logged::default()
            });
        } else if let Some(parts) = call("sp_prepexec").or_else(|| call("sp_prepare")) {
            // The other way round, and the types can be missing.
            let params = parts.first().filter(declares).cloned();
            let sql = parts.get(usize::from(params.is_some()));
            let params = params.unwrap_or_default();
            let Some(sql) = sql else { return };
            if let Some((_, handle)) = lower.split_once("set @p1=") {
                let key = (session.clone(), number(handle));
                self.prepared.insert(key, (sql.clone(), params.clone()));
            }
            self.statement(Logged {
                sql: sql.into(),
                params: params.into(),
                session: session.into(),
                values: text.into(),
                ..Logged::default()
            });
        } else if let Some((_, call)) = lower.split_once("sp_execute ") {
            let found = self.prepared.get(&(session.clone(), number(call)));
            if let Some((sql, params)) = found.cloned() {
                self.statement(Logged {
                    sql: sql.into(),
                    params: params.into(),
                    session: session.into(),
                    values: text.into(),
                    ..Logged::default()
                });
            }
        } else {
            self.statement(Logged {
                sql: text.into(),
                session: session.into(),
                ..Logged::default()
            });
        }
    }
}

/// The first quoted values in a call, without their quotes.
fn literals(text: &str, count: usize) -> Vec<String> {
    let mut found = vec![];
    let mut rest = text;
    while found.len() < count {
        let Some(start) = rest.find('\'') else { break };
        let mut value = String::new();
        let mut chars = rest[start + 1..].char_indices().peekable();
        let mut end = rest.len();
        while let Some((i, c)) = chars.next() {
            if c != '\'' {
                value.push(c);
            } else if chars.next_if(|(_, c)| *c == '\'').is_some() {
                value.push('\'');
            } else {
                end = start + 1 + i + 1;
                break;
            }
        }
        found.push(value);
        rest = &rest[end..];
    }
    found
}

/// Puts the values of `LIKE @p0` in place, as `with_patterns` does.
fn with_values(sql: &str, call: &str) -> String {
    let mut out = String::new();
    let mut words = sql.split_inclusive(char::is_whitespace);
    let mut before = "";
    for word in &mut words {
        let name = word.trim().trim_end_matches([')', ';', ',']);
        let value = (before.eq_ignore_ascii_case("like") && name.starts_with('@'))
            .then(|| {
                let at = call.rfind(&format!("{name}="))?;
                literals(&call[at..], 1).pop()
            })
            .flatten();
        match value {
            Some(value) => {
                out.push_str(&word.replacen(name, &format!("N'{}'", value.replace('\'', "''")), 1));
            }
            None => out.push_str(word),
        }
        before = word.trim();
    }
    out
}

/// Puts the values of `LIKE $1` in place, because whether a pattern starts with
/// a wildcard decides if an index helps. Other values stay out of the result.
fn with_patterns(sql: &str, detail: &str) -> String {
    let mut out = String::new();
    let mut rest = sql;
    while let Some(at) = rest.find('$') {
        let (before, after) = rest.split_at(at);
        out.push_str(before);
        let digits = after[1..].bytes().take_while(u8::is_ascii_digit).count();
        let (name, tail) = after.split_at(1 + digits);
        let word = out.split_whitespace().next_back().unwrap_or_default();
        let pattern = digits > 0 && ["like", "ilike"].contains(&word.to_lowercase().as_str());
        match parameter(detail, name).filter(|_| pattern) {
            Some(value) => out.push_str(value),
            None => out.push_str(name),
        }
        rest = tail;
    }
    out + rest
}

/// The quoted value of `$1` in `Parameters: $1 = 'a', $2 = 'it''s'`.
fn parameter<'a>(detail: &'a str, name: &str) -> Option<&'a str> {
    let start = detail.find(&format!("{name} = '"))? + name.len() + 3;
    let value = &detail[start..];
    let bytes = value.as_bytes();
    let mut end = 1;
    while end < bytes.len() {
        match (bytes[end], bytes.get(end + 1)) {
            (b'\'', Some(b'\'')) => end += 2,
            (b'\'', _) => return Some(&value[..=end]),
            _ => end += 1,
        }
    }
    None
}

/// Reads a general log. An entry is `time<TAB>id command<TAB>text`, and the
/// text may go on over several lines.
#[derive(Default)]
struct General {
    /// The connection and the text so far.
    open: Option<(String, String)>,
}

impl General {
    /// Takes the next line and returns the statement that ends in front of it.
    fn line(&mut self, line: &str) -> Option<(String, String)> {
        match entry(line) {
            // A prepared statement is logged again with its values on execution.
            Some((id, "Query" | "Execute", text)) => {
                let next = (id.to_string(), text.to_string());
                self.open.replace(next)
            }
            Some(_) => self.open.take(),
            None => {
                if let Some((_, sql)) = &mut self.open {
                    sql.push('\n');
                    sql.push_str(line);
                }
                None
            }
        }
    }
}

fn from_general<'a>(id: &'a str, sql: &'a str) -> Logged<'a> {
    Logged {
        sql: sql.into(),
        session: id.into(),
        ..Logged::default()
    }
}

/// Splits an entry into connection, command and text. MySQL writes `2026-12-28T01:00:00Z` in
/// front, MariaDB `261228  1:00:00`, or nothing if the second is the same.
fn entry(line: &str) -> Option<(&str, &str, &str)> {
    let (time, rest) = line.split_once('\t')?;
    let bytes = time.as_bytes();
    let digits = |range: std::ops::Range<usize>| {
        bytes
            .get(range)
            .is_some_and(|b| b.iter().all(u8::is_ascii_digit))
    };
    let mysql = bytes.len() >= 20 && digits(0..4) && bytes[4] == b'-' && bytes[10] == b'T';
    let mariadb = bytes.len() == 15 && digits(0..6) && bytes[6] == b' ' && bytes[9] == b':';
    let rest = match time {
        "" => rest.strip_prefix('\t')?,
        _ if mysql || mariadb => rest,
        _ => return None,
    };
    let (head, text) = rest.split_once('\t').unwrap_or((rest, ""));
    let (id, command) = head.trim_start().split_once(' ')?;
    id.parse::<u64>().ok()?;
    let command = command.trim();
    // A line of a query can look like an entry without a time.
    let known = [
        "Query",
        "Execute",
        "Prepare",
        "Connect",
        "Quit",
        "Init DB",
        "Close stmt",
        "Reset stmt",
        "Field List",
        "Statistics",
        "Ping",
        "Change user",
        "Long Data",
        "Fetch",
        "Set option",
        "Reset connection",
    ];
    (!time.is_empty() || known.contains(&command)).then_some((id, command, text))
}
