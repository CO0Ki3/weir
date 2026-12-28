//! Finds the queries an application ran in the log of its database: the general
//! log of MySQL or the JSON log of PostgreSQL. A log holds whatever reached the
//! server, so the language and the ORM do not matter.

use crate::lower::split_statements;
use crate::rules::Rules;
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

pub fn collect(logs: &[String], rules: &'static Rules) -> Collected {
    let read = if rules.is_postgres() {
        postgres_statements
    } else {
        statements
    };
    let internal = |names: &[String]| is_internal(names, rules);
    let mut found = Collected::default();
    let mut distinct: BTreeMap<String, (BTreeSet<String>, String)> = BTreeMap::new();
    for sql in logs.iter().flat_map(|log| read(log)) {
        let Ok(chunks) = split_statements(&sql, rules) else {
            found.unreadable += 1;
            continue;
        };
        for chunk in chunks {
            let kinds = ["SELECT", "WITH", "INSERT", "REPLACE", "UPDATE", "DELETE"];
            let wanted = kinds.iter().any(|k| chunk.starts_with(&[k]));
            // `SELECT @@version` and the like read no table.
            let connection = chunk.starts_with(&["SELECT"]) && !chunk.has_word("FROM");
            if wanted && !connection && !internal(&chunk.names()) {
                let entry = distinct
                    .entry(chunk.fingerprint())
                    .or_insert_with(|| (BTreeSet::new(), chunk.untagged()));
                entry.0.extend(chunk.origins());
            }
        }
    }
    let write = |(origins, sql): (BTreeSet<String>, String)| {
        // A line break would end the comment.
        let lines = origins
            .iter()
            .map(|o| format!("-- from: {}\n", o.replace(['\n', '\r'], " ")));
        lines.collect::<String>() + &sql
    };
    found.queries = distinct.into_values().map(write).collect();
    found
}

fn is_internal(names: &[String], rules: &Rules) -> bool {
    let postgres = rules.is_postgres();
    let system = if postgres { POSTGRES_SYSTEM } else { SYSTEM };
    names.iter().any(|n| {
        BOOKKEEPING.contains(&n.as_str())
            || system.contains(&n.as_str())
            // Catalog tables such as pg_class are often read without a schema.
            || (postgres && n.starts_with("pg_"))
    })
}

/// Statements in a JSON log, which has one entry per line.
fn postgres_statements(log: &str) -> Vec<String> {
    let mut found = vec![];
    for line in log.lines() {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let text = |key: &str| entry.get(key).and_then(|v| v.as_str()).unwrap_or_default();
        let message = text("message");
        if let Some(sql) = message.strip_prefix("statement: ") {
            found.push(sql.to_string());
        } else if let Some((_, sql)) = message
            .strip_prefix("execute ")
            .and_then(|m| m.split_once(": "))
        {
            found.push(with_patterns(sql, text("detail")));
        }
    }
    found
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
fn statements(log: &str) -> Vec<String> {
    let mut found: Vec<String> = vec![];
    let mut open = false;
    for line in log.lines() {
        match entry(line) {
            // A prepared statement is logged again with its values on execution.
            Some(("Query" | "Execute", text)) => {
                found.push(text.to_string());
                open = true;
            }
            Some(_) => open = false,
            None if open => {
                let last = found.last_mut().expect("an open entry");
                last.push('\n');
                last.push_str(line);
            }
            None => {}
        }
    }
    found
}

/// Splits an entry into command and text. MySQL writes `2026-12-28T01:00:00Z` in
/// front, MariaDB `261228  1:00:00`, or nothing if the second is the same.
fn entry(line: &str) -> Option<(&str, &str)> {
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
    (!time.is_empty() || known.contains(&command)).then_some((command, text))
}
