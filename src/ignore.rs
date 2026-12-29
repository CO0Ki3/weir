//! Problems that people know not to matter, from `weir.toml`. They stay in the
//! report with the reason, but do not count.

use crate::analyze::{CODES, Diagnostic};
use crate::catalog::Catalog;
use crate::chunk::split_statements;
use crate::plan::Statement;
use crate::rules::Rules;
use serde::Deserialize;
use std::collections::BTreeSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    ignore: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    problems: Vec<String>,
    reason: String,
    /// The tables it is about. Without any, it holds for all of them.
    #[serde(default)]
    tables: Vec<String>,
    /// Name of a query.
    query: Option<String>,
    /// Text of a query. Values and formatting do not matter.
    sql: Option<String>,
}

#[derive(Default)]
pub struct Ignores {
    entries: Vec<Entry>,
}

impl Ignores {
    pub fn read(text: &str, rules: &'static Rules) -> Result<Ignores, String> {
        let file: File = toml::from_str(text).map_err(|e| e.to_string())?;
        let mut entries = file.ignore;
        for (i, entry) in entries.iter_mut().enumerate() {
            entry
                .prepare(rules)
                .map_err(|e| format!("ignore {}: {e}", i + 1))?;
        }
        Ok(Ignores { entries })
    }

    /// What to say about listed tables that have no effect, such as misspelled ones.
    pub fn notes(&self, catalog: &Catalog) -> BTreeSet<String> {
        let mut notes = BTreeSet::new();
        for entry in &self.entries {
            // A write is refused because of the view itself.
            let views = entry.problems.iter().all(|p| p == "read-only-view");
            for table in entry.tables.iter().filter(|t| catalog.table(t).is_none()) {
                if !catalog.views.contains_key(table) {
                    notes.insert(format!("table `{table}` is not in the schema"));
                } else if !views {
                    notes.insert(format!(
                        "`{table}` is a view, list the tables it reads instead"
                    ));
                }
            }
        }
        notes
    }

    /// Notes the reason on each problem that is to be ignored.
    pub fn mark(&self, statement: &Statement, found: &mut [Diagnostic]) {
        self.mark_text(statement.name.as_deref(), &statement.fingerprint, found);
    }

    pub fn mark_text(&self, name: Option<&str>, fingerprint: &str, found: &mut [Diagnostic]) {
        for problem in found {
            problem.ignored = self.reason((name, fingerprint), problem);
        }
    }

    /// A problem between several tables is only ignored if that holds for each
    /// of them. They can be listed in different entries.
    fn reason(&self, statement: (Option<&str>, &str), problem: &Diagnostic) -> Option<String> {
        let fits = |e: &&Entry| e.problems.iter().any(|p| p == problem.code) && e.is_for(statement);
        let entries: Vec<&Entry> = self.entries.iter().filter(fits).collect();
        if let Some(whole) = entries.iter().find(|e| e.tables.is_empty()) {
            return Some(whole.reason.clone());
        }
        let mut reasons: Vec<&str> = vec![];
        for table in &problem.tables {
            let entry = entries.iter().find(|e| e.tables.contains(table))?;
            if !reasons.contains(&entry.reason.as_str()) {
                reasons.push(&entry.reason);
            }
        }
        (!reasons.is_empty()).then(|| reasons.join("; "))
    }
}

impl Entry {
    fn prepare(&mut self, rules: &'static Rules) -> Result<(), String> {
        if self.reason.trim().is_empty() {
            return Err("the reason is empty".into());
        }
        if self.problems.is_empty() {
            return Err("no problems are listed".into());
        }
        if let Some(unknown) = self.problems.iter().find(|p| !CODES.contains(&p.as_str())) {
            return Err(format!("there is no problem called `{unknown}`"));
        }
        if self.query.as_ref().is_some_and(|q| q.trim().is_empty()) {
            return Err("`query` is empty".into());
        }
        // A limit for the connection is the same for all tables.
        let everywhere = self.problems.iter().all(|p| p == "waits-for-lock");
        let none = self.tables.is_empty() && self.query.is_none() && self.sql.is_none();
        if none && !everywhere {
            return Err("it needs `tables`, `query` or `sql`".into());
        }
        for table in &mut self.tables {
            *table = table.to_lowercase();
        }
        if let Some(sql) = &self.sql {
            let statements = split_statements(sql, rules)?;
            let [statement] = statements.as_slice() else {
                return Err(format!("`sql` holds {} statements", statements.len()));
            };
            self.sql = Some(statement.fingerprint());
        }
        Ok(())
    }

    fn is_for(&self, (name, fingerprint): (Option<&str>, &str)) -> bool {
        let named = |query: &String| {
            let name = name.unwrap_or_default();
            // `shop.find` also means its branches, such as `shop.find[by == 'email']`.
            let rest = name.strip_prefix(query.as_str());
            rest.is_some_and(|r| r.is_empty() || r.starts_with('[') || r.starts_with(" ("))
        };
        self.query.as_ref().is_none_or(named) && self.sql.as_ref().is_none_or(|s| s == fingerprint)
    }
}
