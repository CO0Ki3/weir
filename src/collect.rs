//! Finds the queries an application ran in the log of its database: the general
//! log of MySQL or the JSON log of PostgreSQL. A log holds whatever reached the
//! server, so the language and the ORM do not matter.

use crate::lower::{Chunk, split_statements};
use crate::rules::{Engine, Rules};
use std::collections::{BTreeMap, BTreeSet};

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

/// Databases and schemas that belong to the server.
const SYSTEM: &[&str] = &["information_schema", "performance_schema", "mysql", "sys"];
const POSTGRES_SYSTEM: &[&str] = &[
    "information_schema",
    "pg_catalog",
    "current_schema",
    "current_database",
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
struct Logged {
    sql: String,
    /// Declared types, such as `@p0 nvarchar(4000), @p1 int`.
    params: String,
    /// The connection it came over, if the log says so.
    session: String,
    /// Values that are not in the text.
    values: String,
    /// Fetches more rows of a statement that was logged before.
    continues: bool,
}

impl From<String> for Logged {
    fn from(sql: String) -> Self {
        Logged {
            sql,
            ..Logged::default()
        }
    }
}

/// How many other statements can stand between two runs of one. Loading an entry
/// can take several.
const BETWEEN: usize = 9;

#[derive(Default)]
struct Run {
    /// Where it was last.
    at: usize,
    count: usize,
    values: Vec<String>,
    differs: bool,
}

/// Follows one connection to see which queries run again and again.
#[derive(Default)]
struct Session {
    position: usize,
    /// Queries since the last end of a transaction.
    together: usize,
    runs: BTreeMap<String, Run>,
}

impl Session {
    /// Counts a run and returns how many there are in a row, and whether the
    /// values differ.
    fn count(&mut self, query: &str, values: Vec<String>) -> (usize, bool) {
        self.position += 1;
        self.together += 1;
        match self.runs.get_mut(query) {
            Some(run) if self.position - run.at <= BETWEEN + 1 => {
                run.at = self.position;
                run.count += 1;
                run.differs |= run.values != values;
                (run.count, run.differs)
            }
            _ => {
                let run = Run {
                    at: self.position,
                    count: 1,
                    values,
                    differs: false,
                };
                self.runs.insert(query.to_string(), run);
                (1, false)
            }
        }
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
#[derive(Default)]
struct Seen {
    origins: BTreeSet<String>,
    sql: String,
    /// The most runs in a row, and whether their values differed.
    runs: (usize, bool),
}

pub fn collect(logs: &[String], rules: &'static Rules) -> Collected {
    let read = match rules.engine {
        Engine::PostgreSql => postgres_statements,
        Engine::SqlServer => sqlserver_statements,
        Engine::Sqlite | Engine::Oracle => plain_statements,
        Engine::MySql | Engine::MariaDb => statements,
    };
    let internal = |names: &[String]| is_internal(names, rules);
    let mut found = Collected::default();
    let mut distinct: BTreeMap<String, Seen> = BTreeMap::new();
    // Several logs can use the same number for a connection.
    let logs = logs.iter().enumerate();
    let logged = logs.flat_map(|(i, log)| read(log).into_iter().map(move |l| (i, l)));
    let mut sessions: BTreeMap<(usize, String), Session> = BTreeMap::new();
    for (log, logged) in logged {
        let Logged {
            sql,
            params,
            session,
            values,
            continues,
        } = logged;
        let session = sessions.entry((log, session)).or_default();
        let Ok(chunks) = split_statements(&sql, rules) else {
            found.unreadable += 1;
            continue;
        };
        for chunk in chunks {
            let kinds = [
                "SELECT", "WITH", "INSERT", "REPLACE", "UPDATE", "DELETE", "MERGE",
            ];
            let wanted = kinds.iter().any(|k| chunk.starts_with(&[k]));
            // The JDBC driver of SQL Server sends `IF @@TRANCOUNT > 0 COMMIT TRAN`.
            let ends = ["COMMIT", "ROLLBACK", "BEGIN", "START"];
            if !wanted && ends.iter().any(|e| chunk.has_word(e)) {
                session.end_transaction();
            }
            // `SELECT @@version` and the like read no table.
            let connection = chunk.starts_with(&["SELECT"]) && !chunk.has_word("FROM")
                || rules.is_oracle() && reads_only_dual(&chunk);
            if wanted && !connection && !internal(&chunk.names()) {
                // The types of the values can decide whether an index is used.
                let typed = if params.is_empty() {
                    String::new()
                } else {
                    format!("-- params: {params}\n")
                };
                let key = chunk.fingerprint() + &typed;
                let writes = ["INSERT", "UPDATE", "DELETE", "MERGE"];
                let reads = chunk.starts_with(&["SELECT"])
                    || chunk.starts_with(&["WITH"]) && !writes.iter().any(|w| chunk.has_word(w));
                // Oracle lists a statement once for each table that it reads. A list of
                // values reads many rows at once already.
                let runs = if !reads {
                    session.write();
                    (1, false)
                } else if continues || rules.is_oracle() || chunk.has_value_list() {
                    (1, false)
                } else {
                    let own = chunk.values().into_iter().chain([values.clone()]);
                    session.count(&chunk.fingerprint(), own.collect())
                };
                let seen = distinct.entry(key).or_insert_with(|| Seen {
                    sql: typed + &chunk.untagged(),
                    ..Seen::default()
                });
                seen.origins.extend(chunk.origins());
                seen.runs = seen.runs.max(runs);
            }
        }
    }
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
    found.queries = distinct.into_values().map(write).collect();
    found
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
    names.iter().any(|n| {
        BOOKKEEPING.contains(&n.as_str())
            || system.contains(&n.as_str())
            // Catalog tables such as pg_class are often read without a schema.
            || (postgres && n.starts_with("pg_"))
            || (rules.is_sqlite() && n.starts_with("sqlite_"))
            || (rules.is_oracle() && ORACLE_SYSTEM.iter().any(|s| n.starts_with(s)))
    })
}

/// Statements in a JSON log, which has one entry per line.
fn postgres_statements(log: &str) -> Vec<Logged> {
    let mut found: Vec<Logged> = vec![];
    for line in log.lines() {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let text = |key: &str| entry.get(key).and_then(|v| v.as_str()).unwrap_or_default();
        let message = text("message");
        let session = text("session_id").to_string();
        if let Some(sql) = message.strip_prefix("statement: ") {
            found.push(Logged {
                sql: sql.to_string(),
                session,
                ..Logged::default()
            });
        } else if let Some((_, sql)) = message
            .strip_prefix("execute ")
            .and_then(|m| m.split_once(": "))
        {
            found.push(Logged {
                sql: with_patterns(sql, text("detail")),
                session,
                values: text("detail").to_string(),
                continues: message.starts_with("execute fetch from "),
                ..Logged::default()
            });
        }
    }
    found
}

/// One JSON object with the key `sql` per line. SQLite has no server that could
/// write a log, so the driver of the application has to, through its trace hook.
fn plain_statements(log: &str) -> Vec<Logged> {
    let entries = log
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok());
    entries
        .filter_map(|e| {
            Some(Logged {
                sql: e.get("sql")?.as_str()?.to_string(),
                session: e.get("session").map(|s| s.to_string()).unwrap_or_default(),
                values: e.get("values").map(|v| v.to_string()).unwrap_or_default(),
                ..Logged::default()
            })
        })
        .collect()
}

/// Statements in the output of `scripts/mssql-log-read.sql`. Drivers pass a
/// query with parameters to a procedure, as text.
fn sqlserver_statements(log: &str) -> Vec<Logged> {
    let mut found = vec![];
    // `sp_prepexec` returns a number that later calls name.
    let mut prepared: BTreeMap<(String, String), (String, String)> = BTreeMap::new();
    let number = |text: &str| -> String {
        let text = text.trim_start();
        text.chars().take_while(char::is_ascii_digit).collect()
    };
    for line in log.lines() {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let text = entry
            .get("sql")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let session = entry.get("session").map(|s| s.to_string());
        let session = session.unwrap_or_default();
        let lower = text.to_lowercase();
        let call = |name: &str| lower.find(name).map(|at| literals(&text[at..], 2));
        let declares = |s: &&String| s.trim_start().starts_with('@');
        if let Some(parts) = call("sp_executesql") {
            // The query, then the types of its parameters.
            let Some(sql) = parts.first() else { continue };
            let params = parts.get(1).filter(declares).cloned().unwrap_or_default();
            found.push(Logged {
                sql: with_values(sql, text),
                params,
                session,
                values: text.to_string(),
                ..Logged::default()
            });
        } else if let Some(parts) = call("sp_prepexec").or_else(|| call("sp_prepare")) {
            // The other way round, and the types can be missing.
            let params = parts.first().filter(declares).cloned();
            let sql = parts.get(usize::from(params.is_some()));
            let params = params.unwrap_or_default();
            if let (Some(sql), Some((_, handle))) = (sql, lower.split_once("set @p1=")) {
                let key = (session.clone(), number(handle));
                prepared.insert(key, (sql.clone(), params.clone()));
            }
            found.extend(sql.cloned().map(|sql| Logged {
                sql,
                params,
                session,
                values: text.to_string(),
                ..Logged::default()
            }));
        } else if let Some((_, call)) = lower.split_once("sp_execute ") {
            if let Some((sql, params)) = prepared.get(&(session.clone(), number(call))) {
                found.push(Logged {
                    sql: sql.clone(),
                    params: params.clone(),
                    session,
                    values: text.to_string(),
                    ..Logged::default()
                });
            }
        } else {
            found.push(Logged {
                session,
                ..text.to_string().into()
            });
        }
    }
    found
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

/// Statements in a general log. An entry is `time<TAB>id command<TAB>text`, and
/// the text may go on over several lines.
fn statements(log: &str) -> Vec<Logged> {
    let mut found: Vec<Logged> = vec![];
    let mut open = false;
    for line in log.lines() {
        match entry(line) {
            // A prepared statement is logged again with its values on execution.
            Some((id, "Query" | "Execute", text)) => {
                found.push(Logged {
                    session: id.to_string(),
                    ..text.to_string().into()
                });
                open = true;
            }
            Some(_) => open = false,
            None if open => {
                let last = &mut found.last_mut().expect("an open entry").sql;
                last.push('\n');
                last.push_str(line);
            }
            None => {}
        }
    }
    found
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
