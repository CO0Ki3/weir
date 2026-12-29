//! Turns the changes of a Liquibase changelog into SQL for one database, in the same
//! way as Liquibase, down to what gets lost: on MySQL, `modifyDataType` drops NOT NULL
//! and the default. Each statement stands on the line of its change, so that problems
//! point to the changelog.

use crate::changelog::{ChangeSet, Element, Key, is_for, is_no, is_yes, known_path};
use crate::chunk::{split_statements, terminated};
use crate::replay::{Replay, is_conflict};
use crate::rules::{Engine, Rules};
use std::collections::BTreeSet;

/// What a precondition can ask about the schema so far.
pub trait Known {
    /// The answer to a query, if the schema alone has it.
    fn answer(&self, _: &str) -> Option<String> {
        None
    }
    fn has_table(&self, name: &str) -> bool;
    fn has_view(&self, name: &str) -> bool;
    fn has_column(&self, table: &str, column: &str) -> bool;
    /// Whether there is an index, a key or a constraint of this name.
    fn has_key(&self, table: Option<&str>, name: &str) -> bool;
    /// Whether an index or a key has exactly these columns, in this order.
    fn has_index_on(&self, table: &str, columns: &[String]) -> bool;
    /// The name of the primary key, if the table has one.
    fn primary_key(&self, table: &str) -> Option<String>;
    fn foreign_keys(&self, table: &str) -> Vec<String>;
}

/// What ran so far, and what had to be assumed on the way.
#[derive(Default)]
pub struct History {
    ran: BTreeSet<Key>,
    /// Places and what was assumed there.
    pub assumed: Vec<(String, &'static str)>,
    /// Whether the last change set started only because of what was assumed.
    unsure: bool,
}

/// Follows a changelog, so that `replay` has the schema after it.
pub fn follow(
    sets: &[ChangeSet],
    rules: &'static Rules,
    replay: &mut Replay,
    history: &mut History,
) -> Result<(), String> {
    for set in sets {
        if !set.starts(rules, replay, history)? {
            continue;
        }
        for (i, change) in set.changes.iter().enumerate() {
            let done = set.sql(change, rules, replay).and_then(|(file, sql)| {
                let done = replay.read(&sql);
                history.guess(&file, replay);
                done.map_err(|e| format!("{file}: {e}"))
            });
            let Err(e) = done else {
                continue;
            };
            let conflict = is_conflict(&e);
            if conflict && set.can_fail {
                break;
            }
            // What cannot be done was not meant to be, so the condition was not met.
            if conflict && i == 0 && history.unsure && set.can_be_left_out() {
                history.assumed.pop();
                break;
            }
            return Err(e);
        }
    }
    Ok(())
}

impl History {
    /// Names are the same in capital letters, and for paths the class path makes no
    /// difference.
    fn plain((id, author, file): &Key) -> Key {
        let file = known_path(file, false, "");
        (id.to_lowercase(), author.to_lowercase(), file)
    }

    pub fn has(&self, key: &Key) -> bool {
        self.ran.contains(&History::plain(key))
    }

    pub fn add(&mut self, key: &Key) {
        self.ran.insert(History::plain(key));
    }

    /// Takes over what a script did under a condition that nothing here can tell.
    pub fn guess(&mut self, file: &str, replay: &mut Replay) {
        let what = "depends on what only a server can tell, and was taken as needed";
        let places = replay.guesses.drain(..);
        let places = places.map(|line| (format!("{file}: line {line}"), what));
        self.assumed.extend(places);
    }

    /// A line for each assumption, with the first place of it.
    pub fn notes(&self) -> Vec<String> {
        let mut found: Vec<(&str, &str, usize)> = vec![];
        for (place, what) in &self.assumed {
            match found.iter_mut().find(|(_, w, _)| w == what) {
                Some((_, _, count)) => *count += 1,
                None => found.push((place, what, 1)),
            }
        }
        let more = |count: usize| match count {
            1 => String::new(),
            n => format!(" (and {} more)", n - 1),
        };
        let lines = found.into_iter();
        lines
            .map(|(place, what, count)| format!("{place}{}: {what}", more(count)))
            .collect()
    }
}

struct Writer<'a> {
    rules: &'static Rules,
    set: &'a ChangeSet,
    known: &'a dyn Known,
    history: Option<&'a History>,
    /// Statements with their line.
    out: Vec<(u64, String)>,
    /// The file that they come from, if it is not that of the change set.
    file: Option<String>,
}

type Done = Result<(), String>;

impl ChangeSet {
    fn fail(&self, line: u64, e: String) -> String {
        format!("{}: line {line}: {e}", self.file)
    }

    fn writer<'a>(&'a self, rules: &'static Rules, known: &'a dyn Known) -> Writer<'a> {
        Writer {
            rules,
            set: self,
            known,
            history: None,
            out: vec![],
            file: None,
        }
    }

    /// Whether the preconditions let it run, given what ran before. What only a server
    /// could answer counts as met.
    pub fn starts(
        &self,
        rules: &'static Rules,
        known: &dyn Known,
        history: &mut History,
    ) -> Result<bool, String> {
        history.unsure = false;
        let starts = self.preconditions_hold(rules, known, history)?;
        if starts {
            history.add(&self.key);
            for change in self.changes.iter().filter(|c| c.name == "customChange") {
                let place = format!("{}: line {}", self.file, change.line);
                let what = "a change in Java, taken to leave tables and indexes as they are";
                history.assumed.push((place, what));
            }
        }
        Ok(starts)
    }

    /// Whether the ones behind it run if its preconditions do not hold.
    fn can_be_left_out(&self) -> bool {
        let then = self.preconditions.as_ref().and_then(|p| p.get("onFail"));
        then.is_some_and(|t| ["MARK_RAN", "CONTINUE"].contains(&t.to_uppercase().as_str()))
    }

    fn preconditions_hold(
        &self,
        rules: &'static Rules,
        known: &dyn Known,
        history: &mut History,
    ) -> Result<bool, String> {
        let Some(conditions) = &self.preconditions else {
            return Ok(true);
        };
        let mut writer = self.writer(rules, known);
        writer.history = Some(history);
        let hold = writer.all_hold(conditions);
        match hold {
            Some(true) => return Ok(true),
            None => {
                let place = format!("{}: line {}", self.file, conditions.line);
                let what = "taken as met, since only a server can tell";
                history.assumed.push((place, what));
                history.unsure = true;
                return Ok(true);
            }
            Some(false) => {}
        }
        let then = conditions.get("onFail").unwrap_or("HALT").to_uppercase();
        match then.as_str() {
            "MARK_RAN" => {
                history.add(&self.key);
                Ok(false)
            }
            "CONTINUE" => Ok(false),
            "WARN" => Ok(true),
            _ => {
                let why = "the preconditions do not hold, and that stops Liquibase";
                Err(self.fail(conditions.line, why.into()))
            }
        }
    }

    /// The SQL of one of its changes, and the file that the lines are of. `known` is what
    /// the changes before it have led to.
    pub fn sql(
        &self,
        change: &Element,
        rules: &'static Rules,
        known: &dyn Known,
    ) -> Result<(String, String), String> {
        let mut writer = self.writer(rules, known);
        writer
            .change(change)
            .map_err(|e| self.fail(change.line, e))?;
        writer.modify().map_err(|e| self.fail(self.line, e))?;
        let file = writer.file.unwrap_or(self.file.clone());
        Ok((file, placed(&writer.out)))
    }
}

/// Puts each statement on its line, or as close behind it as possible.
fn placed(statements: &[(u64, String)]) -> String {
    let mut text = String::new();
    let mut line = 1;
    for (at, sql) in statements {
        while line < *at {
            text.push('\n');
            line += 1;
        }
        let sql = terminated(sql) + " ";
        line += sql.matches('\n').count() as u64;
        text.push_str(&sql);
    }
    text.push('\n');
    text
}

fn list(names: &str) -> impl Iterator<Item = &str> {
    names.split(',').map(str::trim).filter(|n| !n.is_empty())
}

impl Writer<'_> {
    fn engine(&self) -> Engine {
        self.rules.engine
    }

    fn mysql(&self) -> bool {
        self.rules.is_mysql()
    }

    fn quoted(&self, name: &str) -> String {
        // `modifySql` looks for the text of Liquibase, which only quotes where it has to.
        let words = [
            "order",
            "group",
            "user",
            "key",
            "index",
            "table",
            "column",
            "select",
            "from",
            "where",
            "default",
            "check",
            "references",
            "to",
            "desc",
            "limit",
            "values",
            "primary",
            "unique",
            "condition",
            "rank",
        ];
        let plain = name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && !words.contains(&name.to_lowercase().as_str());
        if !self.set.modify.is_empty() && plain {
            return name.to_string();
        }
        match self.engine() {
            Engine::MySql | Engine::MariaDb => format!("`{name}`"),
            Engine::SqlServer => format!("[{name}]"),
            _ => format!("\"{name}\""),
        }
    }

    fn columns(&self, names: &str) -> String {
        let names: Vec<String> = list(names).map(|n| self.quoted(n)).collect();
        names.join(", ")
    }

    /// The name of a table, with its schema if it has one.
    fn named(&self, change: &Element, table: &str, schema: &str) -> Result<String, String> {
        let name = change.get(table).ok_or(format!("{table} is missing"))?;
        Ok(match change.get(schema) {
            Some(schema) => format!("{}.{}", self.quoted(schema), self.quoted(name)),
            None => self.quoted(name),
        })
    }

    fn table(&self, change: &Element) -> Result<String, String> {
        self.named(change, "tableName", "schemaName")
    }

    fn add(&mut self, line: u64, sql: impl Into<String>) {
        let sql = sql.into();
        // In a script of T-SQL, a view or a procedure goes on up to GO and would take the
        // next changes along. No migration rule asks for them.
        if self.engine() == Engine::SqlServer {
            let words: Vec<String> = sql
                .split_whitespace()
                .take(4)
                .map(str::to_uppercase)
                .collect();
            let kinds = ["VIEW", "PROCEDURE", "PROC", "FUNCTION", "TRIGGER"];
            let made = words.first().is_some_and(|w| w == "CREATE" || w == "ALTER");
            let alone = !sql.lines().any(|l| l.trim().eq_ignore_ascii_case("GO"));
            if made && alone && words.iter().any(|w| kinds.contains(&w.as_str())) {
                return;
            }
        }
        self.out.push((line, sql));
    }

    // ---- Preconditions ----

    fn all_hold(&self, conditions: &Element) -> Option<bool> {
        let options = [
            "onFailMessage",
            "onErrorMessage",
            "onFail",
            "onError",
            "onSqlOutput",
            "onUpdateSQL",
        ];
        let mut found = Some(true);
        for c in &conditions.children {
            if options.contains(&c.name.as_str()) {
                continue;
            }
            match self.holds(c) {
                Some(false) => return Some(false),
                None => found = None,
                Some(true) => {}
            }
        }
        found
    }

    /// `None` if only a server can tell.
    fn holds(&self, condition: &Element) -> Option<bool> {
        let get = |name: &str| condition.get(name);
        match condition.name.as_str() {
            "and" | "item" | "preConditions" => self.all_hold(condition),
            "or" => {
                let all = condition.children.iter().map(|c| self.holds(c));
                let all: Vec<Option<bool>> = all.collect();
                match all.contains(&Some(true)) {
                    true => Some(true),
                    false if all.contains(&None) => None,
                    false => Some(false),
                }
            }
            "not" => self.all_hold(condition).map(|h| !h),
            "dbms" => Some(is_for(get("type")?, self.engine())),
            "tableExists" => Some(self.known.has_table(get("tableName")?)),
            "viewExists" => Some(self.known.has_view(get("viewName")?)),
            "columnExists" => Some(self.known.has_column(get("tableName")?, get("columnName")?)),
            "indexExists" => match (get("indexName"), get("columnNames")) {
                (Some(name), _) => Some(self.known.has_key(get("tableName"), name)),
                (None, columns) => {
                    let columns: Vec<String> = list(columns?).map(String::from).collect();
                    Some(self.known.has_index_on(get("tableName")?, &columns))
                }
            },
            "foreignKeyConstraintExists" => Some(
                self.known
                    .has_key(get("foreignKeyTableName"), get("foreignKeyName")?),
            ),
            "uniqueConstraintExists" => {
                Some(self.known.has_key(get("tableName"), get("constraintName")?))
            }
            "sqlCheck" => {
                let sql = get("sql").unwrap_or(&condition.text);
                let answer = self.known.answer(sql.trim().trim_end_matches(';'))?;
                Some(answer == get("expectedResult")?)
            }
            "changeSetExecuted" => {
                let own = &self.set.key.2;
                let text = |name: &str| get(name).unwrap_or_default().to_string();
                let file = get("changeLogFile").unwrap_or(own).to_string();
                let key = (text("id"), text("author"), file);
                self.history.map(|h| h.has(&key))
            }
            "primaryKeyExists" => match (get("tableName"), get("primaryKeyName")) {
                (Some(table), _) => Some(self.known.primary_key(table).is_some()),
                (None, name) => Some(self.known.has_key(None, name?)),
            },
            _ => None,
        }
    }

    // ---- Types and values ----

    fn data_type(&self, written: &str) -> String {
        data_type(written, self.engine())
    }

    /// What stands behind DEFAULT.
    fn default(&self, column: &Element) -> Option<String> {
        let is_text = |v: &str| format!("'{}'", v.replace('\'', "''"));
        let boolean = |v: &str| {
            let on = is_yes(v);
            match (self.engine(), on) {
                (Engine::PostgreSql, true) => "TRUE",
                (Engine::PostgreSql, false) => "FALSE",
                (_, true) => "1",
                (_, false) => "0",
            }
            .to_string()
        };
        // An empty text is a value, too.
        let raw = |name: &str| column.raw(name);
        if let Some(value) = raw("defaultValueComputed") {
            // The others have no `ON UPDATE CURRENT_TIMESTAMP`.
            let own = value.to_uppercase().find(" ON UPDATE ");
            let end = own.filter(|_| !self.mysql()).unwrap_or(value.len());
            return Some(value[..end].to_string());
        }
        if let Some(value) = raw("defaultValueNumeric") {
            return Some(value.to_string());
        }
        if let Some(value) = raw("defaultValueBoolean") {
            return Some(boolean(value));
        }
        if let Some(value) = raw("defaultValueDate") {
            let is_date = value.starts_with(|c: char| c.is_ascii_digit());
            return Some(match (is_date, self.engine()) {
                (false, _) => value.to_string(),
                (true, Engine::Oracle) => format!("TO_DATE({})", is_text(value)),
                (true, _) => is_text(&value.replace('T', " ")),
            });
        }
        if let Some(name) = raw("defaultValueSequenceNext") {
            return Some(match self.engine() {
                Engine::PostgreSql => format!("nextval({})", is_text(name)),
                Engine::Oracle => format!("{}.nextval", self.quoted(name)),
                _ => format!("NEXT VALUE FOR {}", self.quoted(name)),
            });
        }
        let value = raw("defaultValue")?;
        if value.eq_ignore_ascii_case("null") {
            return Some("NULL".into());
        }
        let kind = column.get("type").or(column.get("columnDataType"));
        let kind = base(kind.unwrap_or_default()).to_string();
        let number = [
            "int", "integer", "bigint", "smallint", "tinyint", "decimal", "numeric", "number",
        ];
        Some(match kind.as_str() {
            "boolean" | "bool" | "bit" => boolean(value),
            k if number.contains(&k) && value.parse::<f64>().is_ok() => value.to_string(),
            _ => is_text(value),
        })
    }

    fn automatic(&self) -> &'static str {
        match self.engine() {
            Engine::MySql | Engine::MariaDb => " AUTO_INCREMENT",
            Engine::SqlServer => " IDENTITY (1, 1)",
            _ => " GENERATED BY DEFAULT AS IDENTITY",
        }
    }

    // ---- Changes ----

    fn change(&mut self, change: &Element) -> Done {
        let line = change.line;
        // The tables of Liquibase itself are no part of the schema.
        let own = ["databasechangelog", "databasechangeloglock"];
        let table = change.get("tableName").unwrap_or_default().to_lowercase();
        if own.contains(&table.as_str()) {
            return Ok(());
        }
        if change
            .get("dbms")
            .is_some_and(|d| !is_for(d, self.engine()))
        {
            return Ok(());
        }
        match change.name.as_str() {
            "createTable" => self.create_table(change),
            "addColumn" => self.add_columns(change),
            "dropColumn" => {
                let table = self.table(change)?;
                let one = change.get("columnName").map(String::from);
                let several = change.all("column", "columns");
                let several = several.filter_map(|c| c.get("name").map(String::from));
                let names: Vec<String> = one.into_iter().chain(several).collect();
                for name in names {
                    let name = self.quoted(&name);
                    self.add(line, format!("ALTER TABLE {table} DROP COLUMN {name}"));
                }
                Ok(())
            }
            "renameColumn" => {
                let old = need(change, "oldColumnName")?;
                let new = need(change, "newColumnName")?;
                let table = self.table(change)?;
                let sql = match (self.engine(), change.get("columnDataType")) {
                    (Engine::MySql | Engine::MariaDb, Some(kind)) => {
                        let kind = self.data_type(kind);
                        let (old, new) = (self.quoted(old), self.quoted(new));
                        format!("ALTER TABLE {table} CHANGE {old} {new} {kind}")
                    }
                    (Engine::SqlServer, _) => {
                        let path = [change.get("schemaName"), change.get("tableName"), Some(old)];
                        let path: Vec<&str> = path.into_iter().flatten().collect();
                        format!("exec sp_rename '{}', '{new}', 'COLUMN'", path.join("."))
                    }
                    _ => {
                        let (old, new) = (self.quoted(old), self.quoted(new));
                        format!("ALTER TABLE {table} RENAME COLUMN {old} TO {new}")
                    }
                };
                self.add(line, sql);
                Ok(())
            }
            "renameTable" => {
                let table = self.named(change, "oldTableName", "schemaName")?;
                let new = need(change, "newTableName")?;
                let sql = match self.engine() {
                    Engine::SqlServer => {
                        let path = [change.get("schemaName"), change.get("oldTableName")];
                        let path: Vec<&str> = path.into_iter().flatten().collect();
                        format!("exec sp_rename '{}', '{new}'", path.join("."))
                    }
                    _ => format!("ALTER TABLE {table} RENAME TO {}", self.quoted(new)),
                };
                self.add(line, sql);
                Ok(())
            }
            "dropTable" => {
                let table = self.table(change)?;
                let cascade = match (change.is("cascadeConstraints"), self.engine()) {
                    (true, Engine::PostgreSql) => " CASCADE",
                    (true, Engine::Oracle) => " CASCADE CONSTRAINTS",
                    _ => "",
                };
                self.add(line, format!("DROP TABLE {table}{cascade}"));
                Ok(())
            }
            "modifyDataType" => {
                let column = self.quoted(need(change, "columnName")?);
                let kind = self.data_type(need(change, "newDataType")?);
                let table = self.table(change)?;
                self.add(line, match self.engine() {
                    Engine::PostgreSql => {
                        format!("ALTER TABLE {table} ALTER COLUMN {column} TYPE {kind} USING ({column}::{kind})")
                    }
                    Engine::SqlServer => format!("ALTER TABLE {table} ALTER COLUMN {column} {kind}"),
                    _ => format!("ALTER TABLE {table} MODIFY {column} {kind}"),
                });
                Ok(())
            }
            "createIndex" => self.create_index(change),
            "dropIndex" => {
                let name = self.quoted(need(change, "indexName")?);
                let own = matches!(
                    self.engine(),
                    Engine::PostgreSql | Engine::Oracle | Engine::Sqlite
                );
                let sql = match own {
                    true => match change.get("schemaName") {
                        Some(schema) => format!("DROP INDEX {}.{name}", self.quoted(schema)),
                        None => format!("DROP INDEX {name}"),
                    },
                    false => format!("DROP INDEX {name} ON {}", self.table(change)?),
                };
                self.add(line, sql);
                Ok(())
            }
            "addPrimaryKey" | "addUniqueConstraint" => {
                let table = self.table(change)?;
                let columns = self.columns(need(change, "columnNames")?);
                let kind = match change.name.as_str() {
                    "addPrimaryKey" => "PRIMARY KEY",
                    _ => "UNIQUE",
                };
                let name = change.get("constraintName");
                let name = name.filter(|_| !self.mysql() || kind == "UNIQUE");
                let name =
                    name.map_or(String::new(), |n| format!("CONSTRAINT {} ", self.quoted(n)));
                let clustered = change
                    .get("clustered")
                    .filter(|_| self.engine() == Engine::SqlServer);
                let clustered = match clustered {
                    Some(c) if is_no(c) => " NONCLUSTERED",
                    Some(_) => " CLUSTERED",
                    None => "",
                };
                let index = change.get("forIndexName").map(|n| self.quoted(n));
                let rest = match (index, self.engine()) {
                    (Some(index), Engine::PostgreSql) if kind == "UNIQUE" => {
                        format!(" USING INDEX {index}")
                    }
                    (Some(index), Engine::Oracle) => format!(" ({columns}) USING INDEX {index}"),
                    _ => format!(" ({columns})"),
                };
                let state = match self.engine() {
                    Engine::Oracle if change.is("disabled") => " DISABLE",
                    Engine::Oracle if change.get("validate").is_some_and(is_no) => {
                        " ENABLE NOVALIDATE"
                    }
                    _ => "",
                };
                self.add(
                    line,
                    format!("ALTER TABLE {table} ADD {name}{kind}{clustered}{rest}{state}"),
                );
                Ok(())
            }
            "dropPrimaryKey" => {
                let table = self.table(change)?;
                let plain = need(change, "tableName")?;
                let sql = match (self.engine(), change.get("constraintName")) {
                    (Engine::MySql | Engine::MariaDb | Engine::Oracle, _) => {
                        format!("ALTER TABLE {table} DROP PRIMARY KEY")
                    }
                    (engine, name) => {
                        let own = match engine {
                            Engine::PostgreSql => format!("{plain}_pkey"),
                            _ => format!("PK_{}", plain.to_uppercase()),
                        };
                        // Liquibase asks the server for a name that is not given.
                        let own = self.known.primary_key(plain).unwrap_or(own);
                        let name = self.quoted(name.unwrap_or(&own));
                        format!("ALTER TABLE {table} DROP CONSTRAINT {name}")
                    }
                };
                self.add(line, sql);
                Ok(())
            }
            "dropUniqueConstraint" => {
                let name = self.quoted(need(change, "constraintName")?);
                let table = self.table(change)?;
                let kind = if self.mysql() { "KEY" } else { "CONSTRAINT" };
                self.add(line, format!("ALTER TABLE {table} DROP {kind} {name}"));
                Ok(())
            }
            "addForeignKeyConstraint" => self.add_foreign_key(change),
            "dropForeignKeyConstraint" => {
                let name = self.quoted(need(change, "constraintName")?);
                let table = self.named(change, "baseTableName", "baseTableSchemaName")?;
                let kind = if self.mysql() {
                    "FOREIGN KEY"
                } else {
                    "CONSTRAINT"
                };
                self.add(line, format!("ALTER TABLE {table} DROP {kind} {name}"));
                Ok(())
            }
            "dropAllForeignKeyConstraints" => {
                let table = self.named(change, "baseTableName", "baseTableSchemaName")?;
                let kind = if self.mysql() {
                    "FOREIGN KEY"
                } else {
                    "CONSTRAINT"
                };
                for name in self.known.foreign_keys(need(change, "baseTableName")?) {
                    let name = self.quoted(&name);
                    self.add(line, format!("ALTER TABLE {table} DROP {kind} {name}"));
                }
                Ok(())
            }
            "addNotNullConstraint" => {
                let table = self.table(change)?;
                let name = need(change, "columnName")?;
                let column = self.quoted(name);
                if let Some(value) = change.get("defaultNullValue") {
                    let value = value.replace('\'', "''");
                    self.add(
                        line,
                        format!("UPDATE {table} SET {column} = '{value}' WHERE {column} IS NULL"),
                    );
                }
                self.require(
                    line,
                    &table,
                    name,
                    change.get("columnDataType"),
                    change.get("validate"),
                )
            }
            "dropNotNullConstraint" => {
                let table = self.table(change)?;
                let column = self.quoted(need(change, "columnName")?);
                let kind = change.get("columnDataType").map(|k| self.data_type(k));
                let sql = match self.engine() {
                    Engine::PostgreSql => {
                        format!("ALTER TABLE {table} ALTER COLUMN {column} DROP NOT NULL")
                    }
                    Engine::Oracle => format!("ALTER TABLE {table} MODIFY {column} NULL"),
                    engine => {
                        let kind = kind.ok_or("columnDataType is missing")?;
                        let verb = if engine == Engine::SqlServer {
                            "ALTER COLUMN"
                        } else {
                            "MODIFY"
                        };
                        format!("ALTER TABLE {table} {verb} {column} {kind} NULL")
                    }
                };
                self.add(line, sql);
                Ok(())
            }
            "addDefaultValue" => {
                let table = self.table(change)?;
                let name = need(change, "columnName")?;
                let column = self.quoted(name);
                let value = self.default(change).ok_or("there is no default value")?;
                // MySQL wants an expression in parentheses.
                let value = match self.mysql() && change.get("defaultValueComputed").is_some() {
                    true => format!("({value})"),
                    false => value,
                };
                let sql = match self.engine() {
                    Engine::Oracle => {
                        format!("ALTER TABLE {table} MODIFY {column} DEFAULT {value}")
                    }
                    Engine::SqlServer => {
                        let plain = need(change, "tableName")?;
                        let own = format!("DF_{plain}_{name}");
                        let own =
                            self.quoted(change.get("defaultValueConstraintName").unwrap_or(&own));
                        format!(
                            "ALTER TABLE {table} ADD CONSTRAINT {own} DEFAULT {value} FOR {column}"
                        )
                    }
                    _ => format!("ALTER TABLE {table} ALTER COLUMN {column} SET DEFAULT {value}"),
                };
                self.add(line, sql);
                Ok(())
            }
            "dropDefaultValue" => {
                let table = self.table(change)?;
                let column = self.quoted(need(change, "columnName")?);
                match self.engine() {
                    Engine::Oracle => self.add(
                        line,
                        format!("ALTER TABLE {table} MODIFY {column} DEFAULT NULL"),
                    ),
                    // Its constraint has a name that only the server knows.
                    Engine::SqlServer => {}
                    _ => self.add(
                        line,
                        format!("ALTER TABLE {table} ALTER COLUMN {column} DROP DEFAULT"),
                    ),
                }
                Ok(())
            }
            "addAutoIncrement" => {
                let table = self.table(change)?;
                let name = need(change, "columnName")?;
                let column = self.quoted(name);
                match self.engine() {
                    Engine::MySql | Engine::MariaDb => {
                        let kind = self.data_type(need(change, "columnDataType")?);
                        self.add(
                            line,
                            format!("ALTER TABLE {table} MODIFY {column} {kind} AUTO_INCREMENT"),
                        );
                    }
                    Engine::PostgreSql => {
                        let sequence = format!("{}_{name}_seq", need(change, "tableName")?);
                        self.add(
                            line,
                            format!("ALTER TABLE {table} ALTER COLUMN {column} SET NOT NULL"),
                        );
                        self.add(line, format!("ALTER TABLE {table} ALTER COLUMN {column} SET DEFAULT nextval('{sequence}')"));
                    }
                    _ => {
                        return Err(format!(
                            "Liquibase has no addAutoIncrement for {}",
                            self.rules.name
                        ));
                    }
                }
                Ok(())
            }
            "createView" => {
                let file = change.child("sql").map(|c| c.text.trim());
                let query = change.get("selectQuery").or(file);
                let query = query.unwrap_or(change.text.trim());
                if change.is("fullDefinition") {
                    let line = change.text_line.max(line);
                    self.add(line, query);
                    return Ok(());
                }
                let name = self.named(change, "viewName", "schemaName")?;
                let replace = if self.engine() == Engine::SqlServer {
                    ""
                } else {
                    "OR REPLACE "
                };
                self.add(line, format!("CREATE {replace}VIEW {name} AS {query}"));
                Ok(())
            }
            "dropView" => {
                let name = self.named(change, "viewName", "schemaName")?;
                self.add(line, format!("DROP VIEW {name}"));
                Ok(())
            }
            "renameView" => {
                let old = self.named(change, "oldViewName", "schemaName")?;
                let new = need(change, "newViewName")?;
                if self.engine() != Engine::SqlServer {
                    let new = self.quoted(new);
                    self.add(line, format!("ALTER VIEW {old} RENAME TO {new}"));
                }
                Ok(())
            }
            "addLookupTable" => self.add_lookup_table(change),
            "mergeColumns" => {
                let table = self.table(change)?;
                let (a, b) = (need(change, "column1Name")?, need(change, "column2Name")?);
                let (a, b) = (self.quoted(a), self.quoted(b));
                let new = self.quoted(need(change, "finalColumnName")?);
                let kind = self.data_type(need(change, "finalColumnType")?);
                self.add(line, format!("ALTER TABLE {table} ADD {new} {kind}"));
                self.add(line, format!("UPDATE {table} SET {new} = {a}"));
                self.add(line, format!("ALTER TABLE {table} DROP COLUMN {a}"));
                self.add(line, format!("ALTER TABLE {table} DROP COLUMN {b}"));
                Ok(())
            }
            // On MySQL this writes the column anew, without NOT NULL and default.
            "setColumnRemarks" => {
                if let Some(kind) = change.get("columnDataType").filter(|_| self.mysql()) {
                    let (table, kind) = (self.table(change)?, self.data_type(kind));
                    let column = self.quoted(need(change, "columnName")?);
                    self.add(
                        line,
                        format!("ALTER TABLE {table} MODIFY COLUMN {column} {kind}"),
                    );
                }
                Ok(())
            }
            "update" | "delete" => {
                let table = self.table(change)?;
                let condition = change
                    .get("where")
                    .map_or(String::new(), |w| format!(" WHERE {w}"));
                let sql = match change.name.as_str() {
                    "delete" => format!("DELETE FROM {table}{condition}"),
                    _ => {
                        let columns = change.all("column", "columns");
                        let names = columns.filter_map(|c| c.get("name"));
                        let sets = names.map(|n| format!("{} = NULL", self.quoted(n)));
                        format!(
                            "UPDATE {table} SET {}{condition}",
                            sets.collect::<Vec<_>>().join(", ")
                        )
                    }
                };
                self.add(line, sql);
                Ok(())
            }
            "sql" => {
                let inside = change.child("sql");
                let from = inside.unwrap_or(change);
                let (text, at) = match change.raw("sql") {
                    Some(text) => (text, line),
                    None => (from.text.as_str(), from.text_line),
                };
                self.script(text, at, change.get("endDelimiter"));
                Ok(())
            }
            "sqlFile" => {
                let text = change.child("sql").ok_or("the file was not read")?;
                self.file = text.get("file").map(String::from);
                self.script(&text.text, 1, change.get("endDelimiter"));
                Ok(())
            }
            "createProcedure" | "createFunction" | "createTrigger" | "createPackage"
            | "createPackageBody" => {
                // Of these, functions and triggers of PostgreSQL say something about queries.
                if self.engine() == Engine::PostgreSql {
                    self.add(change.text_line, change.text.trim());
                }
                Ok(())
            }
            "addCheckConstraint" => {
                let table = self.table(change)?;
                let name = self.quoted(need(change, "constraintName")?);
                let body = change.get("constraintBody").unwrap_or(change.text.trim());
                self.add(
                    line,
                    format!("ALTER TABLE {table} ADD CONSTRAINT {name} CHECK ({body})"),
                );
                Ok(())
            }
            "dropCheckConstraint" => {
                let table = self.table(change)?;
                let name = self.quoted(need(change, "constraintName")?);
                self.add(line, format!("ALTER TABLE {table} DROP CONSTRAINT {name}"));
                Ok(())
            }
            "insert" | "loadData" | "loadUpdateData" | "tagDatabase" | "empty" | "output"
            | "setTableRemarks" | "createSequence" | "dropSequence" | "alterSequence"
            | "renameSequence" | "dropProcedure" | "dropFunction" | "dropTrigger"
            | "enableTrigger" | "disableTrigger" | "executeCommand" | "setViewRemarks"
            | "customChange" => Ok(()),
            other => Err(format!(
                "the change `{other}` is not known, so the schema after it is not either"
            )),
        }
    }

    fn create_table(&mut self, change: &Element) -> Done {
        let line = change.line;
        let table = self.table(change)?;
        let plain = need(change, "tableName")?;
        let (mut lines, mut key, mut key_name) = (vec![], vec![], None);
        let mut unique: Vec<(Option<String>, Vec<String>)> = vec![];
        let mut foreign = vec![];
        for column in change.all("column", "columns") {
            let name = need(column, "name")?;
            let constraints = column.child("constraints");
            let get = |n: &str| constraints.and_then(|c| c.get(n));
            let is = |n: &str| constraints.is_some_and(|c| c.is(n));
            let primary = is("primaryKey");
            let required = primary || get("nullable").is_some_and(is_no);
            lines.push(self.definition(column, required)?);
            if primary {
                key.push(self.quoted(name));
                key_name = key_name.or(get("primaryKeyName").map(String::from));
            }
            if is("unique") {
                let label = get("uniqueConstraintName").map(String::from);
                match unique.iter_mut().find(|(n, _)| n.is_some() && *n == label) {
                    Some((_, columns)) => columns.push(self.quoted(name)),
                    None => unique.push((label, vec![self.quoted(name)])),
                }
            }
            if let Some(target) = self.reference(constraints) {
                foreign.push(self.foreign(name, constraints, &target));
            }
        }
        if !key.is_empty() {
            let own = match self.engine() {
                Engine::PostgreSql => format!("{plain}_pkey"),
                _ => format!("PK_{}", plain.to_uppercase()),
            };
            let name = self.quoted(&key_name.unwrap_or(own));
            lines.push(format!(
                "CONSTRAINT {name} PRIMARY KEY ({})",
                key.join(", ")
            ));
        }
        lines.extend(foreign);
        for (name, columns) in unique {
            let name = name.map_or(String::new(), |n| {
                format!("CONSTRAINT {} ", self.quoted(&n))
            });
            lines.push(format!("{name}UNIQUE ({})", columns.join(", ")));
        }
        let maybe = match change.is("ifNotExists")
            && self.engine() != Engine::Oracle
            && self.engine() != Engine::SqlServer
        {
            true => "IF NOT EXISTS ",
            false => "",
        };
        self.add(
            line,
            format!("CREATE TABLE {maybe}{table} ({})", lines.join(", ")),
        );
        Ok(())
    }

    /// `a varchar(10) DEFAULT 'x' NOT NULL`
    fn definition(&self, column: &Element, required: bool) -> Result<String, String> {
        let name = need(column, "name")?;
        let kind = need(column, "type").map_err(|_| format!("the type of `{name}` is missing"))?;
        let mut kind = self.data_type(kind);
        let mut required = required;
        // `serial` brings its numbers along.
        let serial = kind.to_uppercase().contains(self.automatic().trim());
        if column.is("autoIncrement") && !serial {
            kind.push_str(self.automatic());
        }
        required |= column.is("autoIncrement") || serial;
        let default = self.default(column);
        let default = default.map_or(String::new(), |d| format!(" DEFAULT {d}"));
        let null = match (required, self.mysql()) {
            (true, _) => " NOT NULL",
            (false, true) => " NULL",
            (false, false) => "",
        };
        Ok(match self.engine() {
            // Its parser has no other order.
            Engine::SqlServer => format!("{} {kind}{null}{default}", self.quoted(name)),
            _ => format!("{} {kind}{default}{null}", self.quoted(name)),
        })
    }

    /// `p(id)`, from either way to write it.
    fn reference(&self, constraints: Option<&Element>) -> Option<String> {
        let constraints = constraints?;
        if let Some(written) = constraints.get("references") {
            let (table, columns) = written.split_once('(').unwrap_or((written, ""));
            let table: Vec<String> = table.trim().split('.').map(|p| self.quoted(p)).collect();
            let columns = columns.trim_end_matches([')', ' ']);
            return Some(match columns.is_empty() {
                true => table.join("."),
                false => format!("{} ({})", table.join("."), self.columns(columns)),
            });
        }
        let table = constraints.get("referencedTableName")?;
        let table = match constraints.get("referencedTableSchemaName") {
            Some(schema) => format!("{}.{}", self.quoted(schema), self.quoted(table)),
            None => self.quoted(table),
        };
        let columns = constraints.get("referencedColumnNames")?;
        Some(format!("{table} ({})", self.columns(columns)))
    }

    fn foreign(&self, column: &str, constraints: Option<&Element>, target: &str) -> String {
        let name = constraints.and_then(|c| c.get("foreignKeyName"));
        let name = name.map_or(String::new(), |n| format!("CONSTRAINT {} ", self.quoted(n)));
        let cascade = constraints.is_some_and(|c| c.is("deleteCascade"));
        let cascade = if cascade { " ON DELETE CASCADE" } else { "" };
        format!(
            "{name}FOREIGN KEY ({}) REFERENCES {target}{cascade}",
            self.quoted(column)
        )
    }

    fn add_columns(&mut self, change: &Element) -> Done {
        let line = change.line;
        let table = self.table(change)?;
        let mut parts = vec![];
        let (mut keys, mut later) = (vec![], vec![]);
        for column in change.all("column", "columns") {
            let name = need(column, "name")?;
            let constraints = column.child("constraints");
            let get = |n: &str| constraints.and_then(|c| c.get(n));
            let is = |n: &str| constraints.is_some_and(|c| c.is(n));
            let required = get("nullable").is_some_and(is_no);
            let value = column
                .attributes
                .iter()
                .find(|(n, _)| n.starts_with("value"));
            // A value for the rows that are there comes before NOT NULL.
            let mut part =
                self.definition(column, required && value.is_none() || is("primaryKey"))?;
            if is("primaryKey") {
                part.push_str(" PRIMARY KEY");
            }
            if self.mysql()
                && let Some(after) = column.get("afterColumn")
            {
                part.push_str(&format!(" AFTER {}", self.quoted(after)));
            }
            parts.push(part);
            let quoted = self.quoted(name);
            if is("unique") {
                let label = get("uniqueConstraintName");
                let label =
                    label.map_or(String::new(), |n| format!("CONSTRAINT {} ", self.quoted(n)));
                keys.push(format!("ALTER TABLE {table} ADD {label}UNIQUE ({quoted})"));
            }
            if let Some(target) = self.reference(constraints) {
                let key = self.foreign(name, constraints, &target);
                keys.push(format!("ALTER TABLE {table} ADD {key}"));
            }
            if value.is_some() {
                later.push((
                    name.to_string(),
                    column.get("type").map(String::from),
                    required,
                ));
            }
        }
        match self.mysql() {
            true => {
                let parts: Vec<String> = parts.iter().map(|p| format!("ADD {p}")).collect();
                self.add(line, format!("ALTER TABLE {table} {}", parts.join(", ")));
            }
            false => parts
                .iter()
                .for_each(|p| self.add(line, format!("ALTER TABLE {table} ADD {p}"))),
        }
        keys.into_iter().for_each(|k| self.add(line, k));
        for (name, kind, required) in later {
            let column = self.quoted(&name);
            self.add(line, format!("UPDATE {table} SET {column} = NULL"));
            if required {
                self.require(line, &table, &name, kind.as_deref(), None)?;
            }
        }
        Ok(())
    }

    /// Makes a column NOT NULL.
    fn require(
        &mut self,
        line: u64,
        table: &str,
        name: &str,
        kind: Option<&str>,
        validate: Option<&str>,
    ) -> Done {
        let column = self.quoted(name);
        let kind = kind.map(|k| self.data_type(k));
        let sql = match self.engine() {
            Engine::PostgreSql => format!("ALTER TABLE {table} ALTER COLUMN {column} SET NOT NULL"),
            Engine::Oracle => {
                let later = validate.is_some_and(is_no);
                let later = if later { " NOVALIDATE" } else { "" };
                format!("ALTER TABLE {table} MODIFY {column} NOT NULL{later}")
            }
            engine => {
                let kind = kind.ok_or("columnDataType is missing")?;
                let verb = if engine == Engine::SqlServer {
                    "ALTER COLUMN"
                } else {
                    "MODIFY"
                };
                format!("ALTER TABLE {table} {verb} {column} {kind} NOT NULL")
            }
        };
        self.add(line, sql);
        Ok(())
    }

    fn create_index(&mut self, change: &Element) -> Done {
        // The foreign key brings the index along, except on Oracle.
        let key = change
            .get("associatedWith")
            .unwrap_or_default()
            .to_lowercase();
        let made = ["foreignkey", "primarykey", "uniqueconstraint"];
        if list(&key).any(|k| made.contains(&k)) && self.engine() != Engine::Oracle {
            return Ok(());
        }
        let table = self.table(change)?;
        let name = self.quoted(need(change, "indexName")?);
        let columns = change.all("column", "columns").map(|c| {
            let name = need(c, "name")?;
            let down = if c.is("descending") { " DESC" } else { "" };
            // `lower(a)` and `a(10)`
            let plain = !c.is("computed") && !name.contains('(');
            let name = match plain {
                true => self.quoted(name),
                false => name.to_string(),
            };
            Ok(format!("{name}{down}"))
        });
        let columns: Result<Vec<String>, String> = columns.collect();
        let unique = if change.is("unique") { "UNIQUE " } else { "" };
        let clustered = match (self.engine(), change.is("clustered")) {
            (Engine::SqlServer, true) => "CLUSTERED ",
            _ => "",
        };
        let columns = columns?.join(", ");
        self.add(
            change.line,
            format!("CREATE {unique}{clustered}INDEX {name} ON {table}({columns})"),
        );
        Ok(())
    }

    fn add_foreign_key(&mut self, change: &Element) -> Done {
        let table = self.named(change, "baseTableName", "baseTableSchemaName")?;
        let target = self.named(change, "referencedTableName", "referencedTableSchemaName")?;
        let columns = self.columns(need(change, "baseColumnNames")?);
        let targets = self.columns(need(change, "referencedColumnNames")?);
        let name = self.quoted(need(change, "constraintName")?);
        let action = |name: &str| change.get(name).map(str::to_uppercase);
        let update = action("onUpdate")
            .filter(|_| !matches!(self.engine(), Engine::Oracle | Engine::SqlServer));
        let delete = action("onDelete").filter(|a| {
            a != "RESTRICT" || !matches!(self.engine(), Engine::Oracle | Engine::SqlServer)
        });
        let cascade = change.is("deleteCascade").then(|| "CASCADE".to_string());
        let delete = delete.or(cascade);
        let update = update.map_or(String::new(), |a| format!(" ON UPDATE {a}"));
        let delete = delete.map_or(String::new(), |a| format!(" ON DELETE {a}"));
        let unchecked = change.get("validate").is_some_and(is_no);
        let later = match (unchecked, self.engine()) {
            (true, Engine::PostgreSql) => " NOT VALID",
            (true, Engine::Oracle) => " ENABLE NOVALIDATE",
            _ => "",
        };
        self.add(
            change.line,
            format!("ALTER TABLE {table} ADD CONSTRAINT {name} FOREIGN KEY ({columns}) REFERENCES {target} ({targets}){update}{delete}{later}"),
        );
        Ok(())
    }

    /// Its rows come from a query, but the one column is known.
    fn add_lookup_table(&mut self, change: &Element) -> Done {
        let line = change.line;
        let new = self.named(change, "newTableName", "newTableSchemaName")?;
        let old = self.named(change, "existingTableName", "existingTableSchemaName")?;
        let kind = need(change, "newColumnDataType")
            .map_err(|_| "the type of its column is not known without newColumnDataType")?;
        let kind = self.data_type(kind);
        let column = self.quoted(need(change, "newColumnName")?);
        let from = self.quoted(need(change, "existingColumnName")?);
        let name = change
            .get("constraintName")
            .map_or(String::new(), |n| format!("CONSTRAINT {} ", self.quoted(n)));
        self.add(
            line,
            format!("CREATE TABLE {new} ({column} {kind} NOT NULL)"),
        );
        self.add(
            line,
            format!("ALTER TABLE {new} ADD PRIMARY KEY ({column})"),
        );
        self.add(
            line,
            format!("ALTER TABLE {old} ADD {name}FOREIGN KEY ({from}) REFERENCES {new} ({column})"),
        );
        Ok(())
    }

    /// SQL as it stands in the changelog, which can end statements in its own way.
    fn script(&mut self, text: &str, line: u64, delimiter: Option<&str>) {
        // MySQL takes `--x` for no comment, unlike Liquibase.
        let spaced = self.mysql().then(|| spaced_comments(text));
        let text = spaced.as_deref().unwrap_or(text);
        // It can be a pattern with several ways to end: `\n/\s*\n|\n/\s*$`.
        let marks = delimiter.map_or(vec![], |d| {
            let ways = d.split('|').map(|way| {
                let alone = way.starts_with("\\n") || way.starts_with('\n');
                let mut mark = way.to_string();
                for part in [
                    "\\r?", "\\r", "\\n", "\\s*", "\\s+", "\\s", "(?m)", "(?i)", "^", "$",
                ] {
                    mark = mark.replace(part, "");
                }
                (mark.trim().to_string(), alone)
            });
            let ways = ways.filter(|(m, _)| !m.is_empty() && m != ";");
            ways.collect::<Vec<_>>()
        });
        if marks.is_empty() {
            if text.trim().is_empty() {
                return;
            }
            if self.set.modify.is_empty() {
                self.add(line, text.trim_end().trim_end_matches(';'));
                return;
            }
            // Each statement is edited on its own.
            let chunks = split_statements(text, self.rules).unwrap_or_default();
            chunks
                .iter()
                .for_each(|c| self.add(line + c.line - 1, c.text()));
            return;
        }
        let mut part = String::new();
        let (mut start, mut at) = (line, line);
        let mut parts = vec![];
        for l in text.lines() {
            let own = l.trim_end();
            // `GO` stands alone, and `//` can follow the statement. `*/` ends a comment.
            let end = marks.iter().find(|(mark, alone)| {
                match *alone || mark.chars().all(char::is_alphanumeric) {
                    true => own.trim().eq_ignore_ascii_case(mark),
                    false => own.ends_with(mark.as_str()) && !(mark == "/" && own.ends_with("*/")),
                }
            });
            at += 1;
            if let Some((mark, _)) = end {
                part.push_str(&own[..own.len() - mark.len()]);
                parts.push((start, std::mem::take(&mut part)));
                start = at;
            } else {
                part.push_str(l);
                part.push('\n');
            }
        }
        parts.push((start, part));
        for (line, sql) in parts {
            if !sql.trim().is_empty() {
                self.add(line, sql.trim_end());
            }
        }
    }

    /// `modifySql` edits the text of all statements before they run.
    fn modify(&mut self) -> Done {
        let set = self.set;
        for change in &set.modify {
            // YAML has what a block is for as elements, too.
            let about = ["dbms", "context", "contextFilter", "applyToRollback"];
            let edits = change.children.iter();
            for edit in edits.filter(|e| !about.contains(&e.name.as_str())) {
                let raw = |name: &str| edit.raw(name).unwrap_or_default();
                for (_, sql) in &mut self.out {
                    match edit.name.as_str() {
                        "append" => sql.push_str(raw("value")),
                        "prepend" => sql.insert_str(0, raw("value")),
                        "replace" => *sql = sql.replace(raw("replace"), raw("with")),
                        other => return Err(format!("`{other}` in modifySql is not understood")),
                    }
                }
            }
        }
        Ok(())
    }
}

fn need<'a>(change: &'a Element, name: &str) -> Result<&'a str, String> {
    change.get(name).ok_or(format!("{name} is missing"))
}

/// The first word of a type: `varchar` for `varchar(20)`.
fn base(written: &str) -> String {
    let written = written.trim().trim_start_matches("java.sql.Types.");
    let end = written.find(|c: char| c == '(' || c.is_whitespace());
    written[..end.unwrap_or(written.len())].to_lowercase()
}

/// Puts a space behind each `--` that starts a comment.
fn spaced_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut quote = None;
    let mut rest = text.chars().peekable();
    while let Some(c) = rest.next() {
        out.push(c);
        match quote {
            Some(q) if q == c => quote = None,
            Some(_) => {}
            None if ['\'', '"', '`'].contains(&c) => quote = Some(c),
            None if c == '-' && rest.peek() == Some(&'-') => {
                rest.next();
                out.push_str("- ");
                // Quotes in a comment open nothing.
                while let Some(c) = rest.next_if(|c| *c != '\n') {
                    out.push(c);
                }
            }
            None => {}
        }
    }
    out
}

/// A type as Liquibase writes it for a database. What follows the type, such as NOT NULL
/// or a collation, stays with some and is lost with others.
fn data_type(written: &str, engine: Engine) -> String {
    let written = written.trim().trim_start_matches("java.sql.Types.");
    let lower = written.to_lowercase();
    let two = ["character varying", "double precision"];
    let two = two.iter().find(|t| lower.starts_with(**t));
    let mut end = two.map_or(base(written).len(), |t| t.len());
    let open = end + written[end..].len() - written[end..].trim_start().len();
    if written[open..].starts_with('(') {
        end = written[open..]
            .find(')')
            .map_or(written.len(), |i| open + i + 1);
    }
    for zone in ["with time zone", "without time zone"] {
        if lower[end..].trim_start().starts_with(zone) {
            end = lower[end..].find(zone).unwrap_or(0) + end + zone.len();
        }
    }
    let (head, rest) = (&written[..end], written[end..].trim());
    let kind = known_type(head, engine);
    if rest.is_empty() {
        return kind;
    }
    let name = base(written);
    let name = name.as_str();
    let text = ["varchar", "varchar2", "char", "character", "bpchar"].contains(&name);
    let whole = ["bigint", "int8", "mediumint"].contains(&name);
    let number = ["decimal", "float"].contains(&name);
    let small = ["int", "integer", "int4", "smallint", "int2", "tinyint"].contains(&name);
    let known = text
        || whole
        || number
        || small
        || [
            "double",
            "real",
            "number",
            "numeric",
            "currency",
            "money",
            "boolean",
            "bool",
            "bit",
            "nvarchar",
            "nvarchar2",
            "tinytext",
            "text",
            "mediumtext",
            "longtext",
            "clob",
            "nclob",
            "ntext",
            "longvarchar",
            "blob",
            "tinyblob",
            "mediumblob",
            "longblob",
            "image",
            "longvarbinary",
            "binary",
            "varbinary",
            "uuid",
            "uniqueidentifier",
            "datetime",
            "datetime2",
            "smalldatetime",
            "date",
            "time",
            "timestamp",
            "timestamptz",
            "xml",
        ]
        .contains(&name);
    let stays = match engine {
        // Unknown types keep all, except on Oracle.
        Engine::Oracle => number || ["char", "timestamp"].contains(&name),
        _ if !known => true,
        Engine::PostgreSql => {
            text || whole || number || ["boolean", "bool", "timestamp"].contains(&name)
        }
        Engine::SqlServer => text || ["nvarchar", "nvarchar2", "text"].contains(&name),
        _ if name == "double" && two.is_none() => {
            return match rest.to_lowercase().contains("unsigned") {
                true => kind + " UNSIGNED",
                false => kind,
            };
        }
        _ => {
            text || whole
                || number
                || small
                || ["nvarchar", "nvarchar2", "double", "timestamp"].contains(&name)
        }
    };
    match stays {
        true => format!("{kind} {rest}"),
        false => kind,
    }
}

fn known_type(written: &str, engine: Engine) -> String {
    use Engine::{MySql, Oracle, PostgreSql, SqlServer};
    let lower = written.to_lowercase();
    let mut name = base(written);
    let size = written.find('(').and_then(|open| {
        let close = written[open..].find(')')?;
        Some(written[open..=open + close].to_string())
    });
    let mut size = size.unwrap_or_default();
    // `character varying(20)` and `double precision`
    if lower.starts_with("character varying") {
        name = "varchar".into();
    } else if lower.starts_with("double precision") {
        name = "double".into();
    }
    let zone = lower.contains("with time zone") || name == "timestamptz";
    let mysql = matches!(engine, MySql | Engine::MariaDb);
    // One spelling for each of the five: MySQL, PostgreSQL, Oracle, SQL Server, and SQLite,
    // which takes any.
    let pick = |m: &str, p: &str, o: &str, s: &str| -> String {
        match engine {
            PostgreSql => p,
            Oracle => o,
            SqlServer => s,
            _ => m,
        }
        .to_string()
    };
    let text = match name.as_str() {
        "int" | "integer" | "int4" | "mediumint" if name != "mediumint" || engine != MySql => {
            let kind = match name == "mediumint" && mysql {
                true => "MEDIUMINT".into(),
                false => pick("INT", "INTEGER", "INTEGER", "int"),
            };
            return kind;
        }
        "mediumint" => "MEDIUMINT".into(),
        "bigint" | "int8" => {
            let kind = pick("BIGINT", "BIGINT", "NUMBER(38, 0)", "bigint");
            return kind;
        }
        "smallint" | "int2" => {
            let kind = pick("SMALLINT", "SMALLINT", "NUMBER(5)", "smallint");
            return kind;
        }
        "tinyint" => {
            let kind = pick("TINYINT", "SMALLINT", "NUMBER(3)", "tinyint");
            let kind = if mysql { kind + &size } else { kind };
            return kind;
        }
        "serial" | "bigserial" | "smallserial" => {
            let whole = match name.as_str() {
                "serial" => data_type("int", engine),
                "bigserial" => data_type("bigint", engine),
                _ => data_type("smallint", engine),
            };
            let more = match engine {
                _ if mysql => " AUTO_INCREMENT",
                SqlServer => " IDENTITY (1, 1)",
                _ => " GENERATED BY DEFAULT AS IDENTITY",
            };
            return whole + more;
        }
        "boolean" | "bool" => return pick("TINYINT(1)", "BOOLEAN", "BOOLEAN", "bit"),
        "bit" if size.is_empty() || size == "(1)" || matches!(engine, Oracle | SqlServer) => {
            let kind = match engine {
                MySql => "TINYINT(1)".to_string(),
                Oracle => "BOOLEAN".into(),
                SqlServer => "bit".into(),
                _ => format!("BIT{size}"),
            };
            return kind;
        }
        "number" | "numeric" => pick("numeric", "numeric", "NUMBER", "numeric"),
        "currency" | "money" => return pick("DECIMAL", "DECIMAL", "NUMBER(15, 2)", "money"),
        "double" => {
            return pick(
                "DOUBLE",
                "DOUBLE PRECISION",
                "DOUBLE PRECISION",
                "float(53)",
            );
        }
        "varchar" | "varchar2" => {
            // Only Oracle and MySQL keep `(50 char)`.
            if !matches!(engine, Oracle) {
                size = size.replace(" char", "").replace(" CHAR", "");
            }
            pick("VARCHAR", "VARCHAR", "VARCHAR2", "varchar")
        }
        "nvarchar" | "nvarchar2" => pick("NVARCHAR", "VARCHAR", "NVARCHAR2", "nvarchar"),
        "text" | "tinytext" | "mediumtext" | "longtext" | "clob" | "nclob" | "ntext"
        | "longvarchar" => {
            let wide = name.starts_with('n');
            return match engine {
                PostgreSql => "TEXT".into(),
                Oracle if name == "nclob" => "NCLOB".into(),
                Oracle => "CLOB".into(),
                SqlServer if wide => "nvarchar(MAX)".into(),
                SqlServer => "varchar(MAX)".into(),
                _ if name == "nclob" => "LONGTEXT CHARACTER SET utf8".into(),
                _ if ["clob", "ntext", "longvarchar"].contains(&name.as_str()) => "LONGTEXT".into(),
                _ => name.to_uppercase(),
            };
        }
        "blob" | "longblob" | "mediumblob" | "tinyblob" | "image" | "longvarbinary" => {
            let own = match name.as_str() {
                "image" | "longvarbinary" => "LONGBLOB".to_string(),
                other => other.to_uppercase(),
            };
            let postgres = if name == "blob" { "OID" } else { "BYTEA" };
            return pick(&own, postgres, "BLOB", "varbinary(MAX)");
        }
        "binary" | "varbinary" => {
            if engine == PostgreSql {
                return "BYTEA".into();
            }
            pick(&name.to_uppercase(), "", "RAW", &name)
        }
        "uuid" | "uniqueidentifier" => {
            return match engine {
                MySql => "char(36)".into(),
                Oracle => "RAW(16)".into(),
                SqlServer => "uniqueidentifier".into(),
                _ => "UUID".into(),
            };
        }
        "datetime" | "datetime2" | "smalldatetime" => {
            return match engine {
                PostgreSql => format!("TIMESTAMP{size} WITHOUT TIME ZONE"),
                Oracle => format!("TIMESTAMP{size}"),
                SqlServer => name,
                _ => format!("datetime{size}"),
            };
        }
        "timestamp" | "timestamptz" => {
            return match engine {
                PostgreSql if zone => format!("TIMESTAMP{size} WITH TIME ZONE"),
                PostgreSql => format!("TIMESTAMP{size} WITHOUT TIME ZONE"),
                Oracle if zone => format!("TIMESTAMP{size} WITH TIME ZONE"),
                Oracle => format!("TIMESTAMP{size}"),
                SqlServer => format!("datetime2{size}"),
                _ => format!("timestamp{size}"),
            };
        }
        "time" => {
            return match engine {
                PostgreSql if zone => format!("time{size} WITH TIME ZONE"),
                PostgreSql => format!("time{size} WITHOUT TIME ZONE"),
                Oracle => "DATE".into(),
                SqlServer => format!("time{size}"),
                _ => "time".into(),
            };
        }
        "char" | "character" | "bpchar" => pick("CHAR", "CHAR", "CHAR", "char"),
        "xml" => return pick("LONGTEXT", "XML", "XMLTYPE", "xml"),
        "float" if engine == SqlServer && size.is_empty() => return "float(53)".into(),
        "real" if engine == Oracle => return "FLOAT".into(),
        // What Liquibase does not know, it passes on.
        _ => return written.to_string(),
    };
    text + &size
}
