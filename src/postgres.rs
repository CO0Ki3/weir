//! Reads the schema of a PostgreSQL database from `pg_dump --schema-only`, and
//! those of SQL Server from the output of `scripts/mssql-schema.sql` and of
//! SQLite from `.schema`.

use crate::catalog::{
    Catalog, Index, IndexPart, Method, SeekPart, Table, plain_column, read_foreign_key, read_table,
};
use crate::chunk::{Chunk, split_definitions};
use crate::lower::{self, last_name, lower_expression, schema_of};
use crate::print;
use crate::rules::{POSTGRESQL, Rules};
use sqlparser::ast::{self, AlterColumnOperation, AlterTableOperation, Statement, TableConstraint};

/// What a dump holds besides tables and indexes. None of it changes how a
/// table is read. A query on a view is reported as reading an unknown table.
const SKIPPED: &[&[&str]] = &[
    &["SET"],
    &["SELECT"],
    &["COMMENT"],
    &["GRANT"],
    &["REVOKE"],
    &["REFRESH"],
    &["CREATE", "SCHEMA"],
    &["CREATE", "EXTENSION"],
    &["CREATE", "TYPE"],
    &["CREATE", "DOMAIN"],
    &["CREATE", "SEQUENCE"],
    &["CREATE", "FUNCTION"],
    &["CREATE", "PROCEDURE"],
    &["CREATE", "AGGREGATE"],
    &["CREATE", "OPERATOR"],
    &["CREATE", "CAST"],
    &["CREATE", "COLLATION"],
    &["CREATE", "TRIGGER"],
    &["CREATE", "CONSTRAINT", "TRIGGER"],
    &["CREATE", "EVENT", "TRIGGER"],
    &["CREATE", "POLICY"],
    &["CREATE", "RULE"],
    &["CREATE", "STATISTICS"],
    &["CREATE", "PUBLICATION"],
    &["CREATE", "SUBSCRIPTION"],
    &["CREATE", "SERVER"],
    &["CREATE", "MATERIALIZED", "VIEW"],
    &["CREATE", "TEXT", "SEARCH"],
    &["CREATE", "USER", "MAPPING"],
    &["CREATE", "CONVERSION"],
    &["CREATE", "DEFAULT", "CONVERSION"],
    &["CREATE", "TRANSFORM"],
    &["CREATE", "ACCESS", "METHOD"],
    &["CREATE", "FOREIGN", "DATA"],
    &["CREATE", "LANGUAGE"],
    &["CREATE", "TRUSTED"],
];

/// Changes to a table that do not concern its columns or indexes.
const HARMLESS: &[&[&str]] = &[
    &["OWNER", "TO"],
    &["ENABLE"],
    &["DISABLE"],
    &["FORCE", "ROW"],
    &["NO", "FORCE"],
    &["REPLICA", "IDENTITY"],
    &["CLUSTER", "ON"],
    &["ATTACH", "PARTITION"],
    &["SET", "SCHEMA"],
];

impl Catalog {
    pub fn parse_postgres(dump: &str) -> Result<Catalog, String> {
        Catalog::parse_definitions(dump, &POSTGRESQL)
    }

    pub fn parse_definitions(dump: &str, rules: &'static Rules) -> Result<Catalog, String> {
        let mut catalog = Catalog::new(rules);
        // Commands for psql, such as `\restrict`. Blank lines keep the count.
        let sql: Vec<&str> = dump
            .lines()
            .map(|l| if l.starts_with('\\') { "" } else { l })
            .collect();
        for chunk in split_definitions(&sql.join("\n"), rules)? {
            let at = chunk.line;
            read(chunk, &mut catalog).map_err(|e| format!("line {at}: {e}"))?;
        }
        if rules.is_sqlserver() {
            catalog.mark_heaps();
        }
        Ok(catalog)
    }
}

/// Takes from a skipped statement what matters to queries.
fn note(chunk: &Chunk, catalog: &mut Catalog) {
    let after = |word: &str| chunk.name_after(word);
    if chunk.is_create_view() {
        let Some((name, view)) = chunk.view() else {
            return;
        };
        let stored = view.stored;
        catalog.add_view(name.clone(), view);
        if stored {
            store(&name, catalog);
        }
    } else if chunk.has_words(&["INSTEAD", "OF"]) && chunk.has_word("TRIGGER") {
        redirect(chunk, "ON", catalog);
    } else if chunk.starts_with(&["CREATE", "RULE"]) {
        if chunk.has_words(&["DO", "INSTEAD"]) {
            redirect(chunk, "TO", catalog);
        }
    } else if chunk.starts_with(&["CREATE", "AGGREGATE"]) {
        catalog.aggregates.extend(after("AGGREGATE"));
    } else if chunk.starts_with(&["CREATE", "FUNCTION"]) {
        if chunk.has_words(&["RETURNS", "SETOF"]) || chunk.has_words(&["RETURNS", "TABLE"]) {
            catalog.set_returning.extend(after("FUNCTION"));
        }
    } else if chunk.starts_with(&["CREATE", "DOMAIN"]) {
        if chunk.has_word("DEFAULT") {
            catalog.defaulting.extend(after("DOMAIN"));
        }
    } else if !catalog.rules.is_sqlite()
        && chunk.has_word("BEFORE")
        && chunk.has_word("INSERT")
        && chunk.has_word("TRIGGER")
        && let Some(table) = table_after(chunk, "ON", catalog)
    {
        table.filled_by_trigger = true;
    }
}

/// The table whose name follows a word.
fn table_after<'a>(chunk: &Chunk, word: &str, catalog: &'a mut Catalog) -> Option<&'a mut Table> {
    let (schema, name) = chunk.path_after(word)?;
    let key = catalog.table_key(schema.as_deref(), &name)?;
    catalog.table_mut(&key)
}

/// The key of a table that a statement names, or the name itself if there is none.
fn key_of(name: &ast::ObjectName, catalog: &Catalog) -> String {
    let last = last_name(name);
    let key = catalog.table_key(schema_of(name).as_deref(), &last);
    key.unwrap_or(last)
}

/// Notes that something else happens in place of a write. The kinds of writes
/// stand before `word`, and the table or view after it.
fn redirect(chunk: &Chunk, word: &str, catalog: &mut Catalog) {
    let Some((schema, name)) = chunk.path_after(word) else {
        return;
    };
    let kinds = chunk.words_before(word).into_iter();
    let kinds: Vec<String> = kinds
        .filter(|w| ["INSERT", "UPDATE", "DELETE"].contains(&w.as_str()))
        .collect();
    if let Some(key) = catalog.view_key(schema.as_deref(), &name) {
        let view = catalog.views.get_mut(&key);
        view.into_iter()
            .for_each(|v| v.redirected.extend(kinds.clone()));
    } else if let Some(table) = table_after(chunk, word, catalog) {
        table.filled_by_trigger |= kinds.iter().any(|k| k == "INSERT");
    }
}

/// Makes a table of a view that keeps its rows.
fn store(name: &str, catalog: &mut Catalog) {
    if let Some(table) = lower::stored_view(name, catalog) {
        catalog.insert(name.to_string(), table);
    }
}

/// Whether a statement of a SQLite schema says nothing about a table. Virtual
/// tables keep their data in others, whose names start with their own.
fn is_sqlite_detail(chunk: &Chunk, catalog: &mut Catalog) -> bool {
    if chunk.starts_with(&["CREATE", "VIRTUAL", "TABLE"]) {
        catalog.virtual_tables.extend(chunk.name_after("TABLE"));
        return true;
    }
    let skipped = ["PRAGMA", "BEGIN", "COMMIT", "INSERT", "ANALYZE"];
    if skipped.iter().any(|w| chunk.starts_with(&[w])) {
        return true;
    }
    let Some(name) = chunk
        .starts_with(&["CREATE", "TABLE"])
        .then(|| chunk.name_after("TABLE"))
        .flatten()
    else {
        return false;
    };
    // Those of fts3 to fts5 and of rtree.
    let suffixes = [
        "data", "idx", "content", "docsize", "config", "segments", "segdir", "stat", "node",
        "rowid", "parent",
    ];
    let behind = |v: &String| suffixes.iter().any(|s| name == format!("{v}_{s}"));
    name.starts_with("sqlite_") || catalog.virtual_tables.iter().any(behind)
}

fn read(mut chunk: Chunk, catalog: &mut Catalog) -> Result<(), String> {
    if catalog.rules.is_sqlite() && is_sqlite_detail(&chunk, catalog) {
        return Ok(());
    }
    if SKIPPED.iter().any(|w| chunk.starts_with(w)) || chunk.is_create_view() {
        note(&chunk, catalog);
        return Ok(());
    }
    // `CREATE OR REPLACE FUNCTION` and the like. Tables and indexes have no such form.
    if chunk.starts_with(&["CREATE", "OR", "REPLACE"]) {
        return Ok(());
    }
    if chunk.starts_with(&["ALTER"]) {
        let table = chunk.starts_with(&["ALTER", "TABLE"])
            || chunk.starts_with(&["ALTER", "FOREIGN", "TABLE"]);
        if chunk.alters(&["ATTACH", "PARTITION"])
            && let Some(parent) = table_after(&chunk, "TABLE", catalog)
        {
            parent.partitions += 1;
        }
        if !table || HARMLESS.iter().any(|w| chunk.alters(w)) {
            return Ok(());
        }
        if chunk.alters_storage() {
            return Ok(());
        }
        // Views can have column defaults.
        let path = chunk.path_after("TABLE");
        let key = path.and_then(|(schema, name)| catalog.view_key(schema.as_deref(), &name));
        if let Some(view) = key.and_then(|k| catalog.views.get_mut(&k)) {
            if chunk.has_words(&["SET", "DEFAULT"]) {
                view.defaults.extend(chunk.name_after("COLUMN"));
            }
            return Ok(());
        }
        if chunk.alters(&["INHERIT"]) {
            let parent = table_after(&chunk, "INHERIT", catalog);
            parent.into_iter().for_each(|t| t.inherited = true);
            return Ok(());
        }
        chunk.cut_identity();
    }
    if catalog.rules.is_sqlite() {
        chunk.simplify_sqlite();
    }
    chunk.cut_definition();
    let partitioning = chunk.cut_partitions();
    let clustered = chunk.cut_clustered();
    let reverse = chunk.cut_reverse();
    let chunk_is_primary = chunk.has_words(&["PRIMARY", "KEY"]);
    let rules = catalog.rules;
    match chunk.parse()? {
        Statement::CreateTable(create) => {
            let name = last_name(&create.name);
            let mut table = read_table(&create, rules)?;
            table.divide(partitioning);
            // A dump lists only what the child adds.
            for parent in create.inherits.iter().flatten() {
                let parent = key_of(parent, catalog);
                if let Some(parent) = catalog.table_mut(&parent) {
                    parent.inherited = true;
                    let own: Vec<String> = table.columns.iter().map(|c| c.name.clone()).collect();
                    let more = parent.columns.iter().filter(|c| !own.contains(&c.name));
                    table
                        .columns
                        .splice(0..0, more.cloned().collect::<Vec<_>>());
                }
            }
            for c in &mut table.columns {
                let domain = c
                    .data_type
                    .rsplit('.')
                    .next()
                    .unwrap_or_default()
                    .replace(['"', '[', ']'], "");
                c.has_default |= catalog.defaulting.contains(&domain);
            }
            if !catalog.place(&name, table) {
                return Err(format!("table `{name}` is defined twice"));
            }
            Ok(())
        }
        Statement::CreateIndex(create) => {
            let name = key_of(&create.table_name, catalog);
            let mut index = read_index(&create, &name, catalog);
            index.clustered = clustered;
            // The first index of a view of SQL Server makes it keep its rows.
            if catalog.table(&name).is_none() && catalog.views.contains_key(&name) {
                store(&name, catalog);
            }
            if let Some(table) = catalog.table_mut(&name) {
                add_index(table, index)?;
            }
            Ok(())
        }
        Statement::AlterTable(alter) => {
            let name = key_of(&alter.name, catalog);
            for operation in &alter.operations {
                let table = catalog
                    .table_mut(&name)
                    .ok_or(format!("table `{name}` is not defined"))?;
                change(table, &name, operation, rules)?;
                // A new primary key goes to the front, any other index to the end.
                let primary = chunk_is_primary;
                let new = if primary {
                    table.indexes.first_mut()
                } else {
                    table.indexes.last_mut()
                };
                if let Some(index) = new {
                    index.clustered |= clustered;
                    if reverse {
                        index.method = Method::Hash;
                    }
                }
            }
            Ok(())
        }
        // Anything skipped here could change the schema, so refuse it.
        other => {
            let text: String = other.to_string().chars().take(60).collect();
            Err(format!("statement is not supported: {text}"))
        }
    }
}

fn change(
    table: &mut Table,
    name: &str,
    operation: &AlterTableOperation,
    rules: &Rules,
) -> Result<(), String> {
    match operation {
        AlterTableOperation::AddConstraint { constraint, .. } => match constraint {
            TableConstraint::PrimaryKey(k) => {
                let label = k.name.as_ref().map(|n| n.value.clone());
                add_index(
                    table,
                    constraint_index(label, true, &k.columns, None, rules),
                )
            }
            TableConstraint::Unique(k) => {
                let label = k.name.as_ref().map(|n| n.value.clone());
                let distinct = !matches!(k.nulls_distinct, ast::NullsDistinctOption::NotDistinct);
                add_index(
                    table,
                    constraint_index(label, false, &k.columns, Some(distinct), rules),
                )
            }
            TableConstraint::ForeignKey(k) => {
                table.foreign_keys.push(read_foreign_key(k));
                Ok(())
            }
            TableConstraint::Exclude(k) => {
                let name = k.name.as_ref().map(|n| n.value.to_lowercase());
                table.constraints.extend(name);
                Ok(())
            }
            TableConstraint::Check(_) => Ok(()),
            other => Err(format!("constraint on `{name}` is not supported: {other}")),
        },
        AlterTableOperation::AlterColumn { column_name, op } => {
            let column = column_name.value.to_lowercase();
            let column = table
                .columns
                .iter_mut()
                .find(|c| c.name == column)
                .ok_or(format!("column `{name}.{column}` is not defined"))?;
            match op {
                AlterColumnOperation::SetNotNull => column.nullable = false,
                AlterColumnOperation::DropNotNull => column.nullable = true,
                AlterColumnOperation::SetDefault { .. } => column.has_default = true,
                AlterColumnOperation::DropDefault => column.has_default = false,
                AlterColumnOperation::AddGenerated { generated_as, .. } => {
                    column.has_default = true;
                    // GENERATED BY DEFAULT accepts a value from the query.
                    column.generated = matches!(generated_as, Some(ast::GeneratedAs::Always));
                }
                other => return Err(format!("change to `{name}` is not supported: {other}")),
            }
            Ok(())
        }
        other => Err(format!("change to `{name}` is not supported: {other}")),
    }
}

fn constraint_index(
    name: Option<String>,
    primary: bool,
    columns: &[ast::IndexColumn],
    nulls_distinct: Option<bool>,
    rules: &Rules,
) -> Index {
    let desc = |c: &ast::IndexColumn| matches!(c.column.options.sort, Some(ast::OrderBySort::Desc));
    let keys: Vec<(String, bool)> = columns
        .iter()
        .map(|c| {
            let name = c.column.expr.to_string().replace(['"', '[', ']'], "");
            (name.to_lowercase(), desc(c))
        })
        .collect();
    Index {
        name: name.unwrap_or_else(|| {
            let names: Vec<&str> = keys.iter().map(|k| k.0.as_str()).collect();
            names.join("_")
        }),
        primary,
        clustered: false,
        unique: true,
        parts: keys
            .iter()
            .map(|(k, desc)| IndexPart {
                column: k.clone(),
                desc: *desc,
                nulls_first: *desc == rules.nulls_last,
            })
            .collect(),
        complete: true,
        seek: keys
            .iter()
            .map(|(k, desc)| SeekPart {
                key: k.clone(),
                label: if *desc {
                    format!("{k} desc")
                } else {
                    k.clone()
                },
                pattern: false,
                like: None,
            })
            .collect(),
        method: Method::Ordered,
        predicate: None,
        nulls_distinct: nulls_distinct.unwrap_or(true) && !rules.unique_null,
        include: vec![],
    }
}

fn read_index(create: &ast::CreateIndex, table: &str, catalog: &Catalog) -> Index {
    let method = match &create.using {
        None | Some(ast::IndexType::BTree) => Method::Ordered,
        Some(ast::IndexType::Hash) => Method::Hash,
        Some(ast::IndexType::BRIN) => Method::Block,
        Some(_) => Method::Search,
    };
    let mut parts = vec![];
    let mut whole = true;
    let mut seek = vec![];
    for column in &create.columns {
        let part = &column.column;
        let desc = matches!(part.options.sort, Some(ast::OrderBySort::Desc));
        let class = column.operator_class.as_ref().map(last_name);
        let plain = plain_column(&part.expr, table, catalog);
        let key = plain
            .clone()
            .unwrap_or_else(|| print::key(&lower_expression(&part.expr, table, catalog)));
        // Another collation than that of the column is no help for a plain
        // comparison, but maybe for LIKE.
        let like = match &part.expr {
            ast::Expr::Collate { expr, collation } if plain.is_none() => {
                let fits = catalog
                    .rules
                    .like_collations
                    .contains(&last_name(collation).as_str());
                let ast::Expr::Identifier(i) = &**expr else {
                    continue;
                };
                fits.then(|| i.value.to_lowercase())
            }
            _ => None,
        };
        let label = column
            .to_string()
            .replace(['"', '[', ']'], "")
            .to_lowercase();
        // It is so without the word as well.
        let label = label.strip_suffix(" asc").unwrap_or(&label).to_string();
        // Only plain columns prove uniqueness and give an order that a query
        // can ask for by name.
        whole &= plain.is_some() && class.is_none();
        if whole {
            parts.push(IndexPart {
                column: key.clone(),
                desc,
                nulls_first: part
                    .options
                    .nulls_first
                    .unwrap_or(desc == catalog.rules.nulls_last),
            });
        }
        seek.push(SeekPart {
            key,
            label,
            pattern: class.is_some_and(|c| c.ends_with("_pattern_ops")),
            like,
        });
    }
    Index {
        name: create
            .name
            .as_ref()
            .map(last_name)
            .unwrap_or_else(|| "(unnamed)".into()),
        primary: false,
        clustered: false,
        unique: create.unique,
        complete: whole,
        parts,
        seek,
        method,
        predicate: create
            .predicate
            .as_ref()
            .map(|p| lower_expression(p, table, catalog)),
        nulls_distinct: create.nulls_distinct.unwrap_or(!catalog.rules.unique_null),
        include: create
            .include
            .iter()
            .map(|c| c.value.to_lowercase())
            .collect(),
    }
}

fn add_index(table: &mut Table, index: Index) -> Result<(), String> {
    for part in &index.parts {
        let Some(column) = table.columns.iter_mut().find(|c| c.name == part.column) else {
            return Err(format!(
                "index `{}` uses unknown column `{}`",
                index.name, part.column
            ));
        };
        if index.primary {
            column.nullable = false;
        }
    }
    let at = if index.primary {
        0
    } else {
        table.indexes.len()
    };
    table.indexes.insert(at, index);
    Ok(())
}
