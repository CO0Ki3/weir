//! Finds the queries an application ran in the general log of MySQL. The log
//! holds whatever reached the server, so the language and the ORM do not matter.

use crate::mysql::split_statements;
use std::collections::BTreeMap;

/// Tables that migration tools keep for themselves.
const BOOKKEEPING: &[&str] = &[
    "databasechangelog",
    "databasechangeloglock",
    "flyway_schema_history",
    "schema_migrations",
    "_prisma_migrations",
];

/// Databases that belong to MySQL.
const SYSTEM: &[&str] = &["information_schema", "performance_schema", "mysql", "sys"];

#[derive(Debug, Default)]
pub struct Collected {
    /// Distinct queries in a stable order.
    pub queries: Vec<String>,
    /// Statements that change data. They are not analyzed yet.
    pub writes: usize,
    /// Text that could not be split into tokens.
    pub unreadable: usize,
}

pub fn collect(logs: &[String]) -> Collected {
    let mut found = Collected::default();
    let mut distinct: BTreeMap<String, String> = BTreeMap::new();
    for sql in logs.iter().flat_map(|log| statements(log)) {
        let Ok(chunks) = split_statements(&sql) else {
            found.unreadable += 1;
            continue;
        };
        for chunk in chunks {
            let writes = ["INSERT", "UPDATE", "DELETE", "REPLACE"];
            if writes.iter().any(|w| chunk.starts_with(&[w])) && !is_internal(&chunk.names()) {
                found.writes += 1;
            }
            let reads = chunk.starts_with(&["SELECT"]) || chunk.starts_with(&["WITH"]);
            if reads && chunk.has_word("FROM") && !is_internal(&chunk.names()) {
                distinct
                    .entry(chunk.fingerprint())
                    .or_insert_with(|| chunk.text());
            }
        }
    }
    found.queries = distinct.into_values().collect();
    found
}

fn is_internal(names: &[String]) -> bool {
    names
        .iter()
        .any(|n| BOOKKEEPING.contains(&n.as_str()) || SYSTEM.contains(&n.as_str()))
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

fn entry(line: &str) -> Option<(&str, &str)> {
    let (time, rest) = line.split_once('\t')?;
    let bytes = time.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[10] != b'T' || !bytes[0].is_ascii_digit() {
        return None;
    }
    let (head, text) = rest.split_once('\t').unwrap_or((rest, ""));
    let (id, command) = head.trim_start().split_once(' ')?;
    id.parse::<u64>().ok()?;
    Some((command.trim(), text))
}
