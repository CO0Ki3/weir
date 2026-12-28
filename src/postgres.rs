//! Reads the schema of a PostgreSQL database from `pg_dump --schema-only`.

use crate::catalog::{
    Catalog, Index, IndexPart, Method, SeekPart, Table, read_foreign_key, read_table,
};
use crate::lower::{Chunk, last_name, lower_expression, split_statements};
use crate::print;
use crate::rules::POSTGRESQL;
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
    &["INHERIT"],
    &["SET", "SCHEMA"],
];

impl Catalog {
    pub fn parse_postgres(dump: &str) -> Result<Catalog, String> {
        let mut catalog = Catalog::new(&POSTGRESQL);
        // Commands for psql, such as `\restrict`. Blank lines keep the count.
        let sql: Vec<&str> = dump
            .lines()
            .map(|l| if l.starts_with('\\') { "" } else { l })
            .collect();
        for chunk in split_statements(&sql.join("\n"), &POSTGRESQL)? {
            let at = chunk.line;
            read(chunk, &mut catalog).map_err(|e| format!("line {at}: {e}"))?;
        }
        Ok(catalog)
    }
}

fn read(mut chunk: Chunk, catalog: &mut Catalog) -> Result<(), String> {
    if SKIPPED.iter().any(|w| chunk.starts_with(w)) || chunk.is_create_view() {
        return Ok(());
    }
    // `CREATE OR REPLACE FUNCTION` and the like. Tables and indexes have no such form.
    if chunk.starts_with(&["CREATE", "OR", "REPLACE"]) {
        return Ok(());
    }
    if chunk.starts_with(&["ALTER"]) {
        let table = chunk.starts_with(&["ALTER", "TABLE"])
            || chunk.starts_with(&["ALTER", "FOREIGN", "TABLE"]);
        if !table || HARMLESS.iter().any(|w| chunk.alters(w)) {
            return Ok(());
        }
        chunk.cut_identity();
    }
    let partitioned = chunk.cut_partitions();
    match chunk.parse()? {
        Statement::CreateTable(create) => {
            let name = last_name(&create.name);
            let mut table = read_table(&create, &POSTGRESQL)?;
            table.partitioned = partitioned;
            if catalog.insert(name.clone(), table).is_some() {
                return Err(format!("table `{name}` is defined twice"));
            }
            Ok(())
        }
        Statement::CreateIndex(create) => {
            let name = last_name(&create.table_name);
            let index = read_index(&create, &name, catalog);
            // On a materialized view, which is not read.
            if let Some(table) = catalog.table_mut(&name) {
                add_index(table, index)?;
            }
            Ok(())
        }
        Statement::AlterTable(alter) => {
            let name = last_name(&alter.name);
            for operation in &alter.operations {
                let table = catalog
                    .table_mut(&name)
                    .ok_or(format!("table `{name}` is not defined"))?;
                change(table, &name, operation)?;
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

fn change(table: &mut Table, name: &str, operation: &AlterTableOperation) -> Result<(), String> {
    match operation {
        AlterTableOperation::AddConstraint { constraint, .. } => match constraint {
            TableConstraint::PrimaryKey(k) => {
                let label = k.name.as_ref().map(|n| n.value.clone());
                add_index(table, constraint_index(label, true, &k.columns, None))
            }
            TableConstraint::Unique(k) => {
                let label = k.name.as_ref().map(|n| n.value.clone());
                let distinct = !matches!(k.nulls_distinct, ast::NullsDistinctOption::NotDistinct);
                add_index(
                    table,
                    constraint_index(label, false, &k.columns, Some(distinct)),
                )
            }
            TableConstraint::ForeignKey(k) => {
                table.foreign_keys.push(read_foreign_key(k));
                Ok(())
            }
            TableConstraint::Check(_) | TableConstraint::Exclude(_) => Ok(()),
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
) -> Index {
    let keys: Vec<String> = columns
        .iter()
        .map(|c| c.column.expr.to_string().replace('"', "").to_lowercase())
        .collect();
    Index {
        name: name.unwrap_or_else(|| keys.join("_")),
        primary,
        unique: true,
        parts: keys
            .iter()
            .map(|k| IndexPart {
                column: k.clone(),
                desc: false,
            })
            .collect(),
        complete: true,
        seek: keys
            .iter()
            .map(|k| SeekPart {
                key: k.clone(),
                label: k.clone(),
                pattern: false,
            })
            .collect(),
        method: Method::Ordered,
        predicate: None,
        nulls_distinct: nulls_distinct.unwrap_or(true),
    }
}

fn read_index(create: &ast::CreateIndex, table: &str, catalog: &Catalog) -> Index {
    let method = match &create.using {
        None | Some(ast::IndexType::BTree) => Method::Ordered,
        Some(ast::IndexType::Hash) => Method::Hash,
        Some(_) => Method::Search,
    };
    let mut parts = vec![];
    let mut whole = method == Method::Ordered;
    let mut seek = vec![];
    for column in &create.columns {
        let part = &column.column;
        let desc = matches!(part.options.sort, Some(ast::OrderBySort::Desc));
        let class = column.operator_class.as_ref().map(last_name);
        let pattern = class.as_ref().is_some_and(|c| c.ends_with("_pattern_ops"));
        let key = match &part.expr {
            ast::Expr::Identifier(i) => i.value.to_lowercase(),
            other => print::key(&lower_expression(other, table, catalog)),
        };
        // PostgreSQL sorts NULL as the largest value unless told otherwise, and
        // a query without NULLS FIRST or LAST expects just that.
        let usual = part.options.nulls_first.is_none_or(|first| first == desc);
        whole &= matches!(part.expr, ast::Expr::Identifier(_)) && class.is_none() && usual;
        if whole {
            parts.push(IndexPart {
                column: key.clone(),
                desc,
            });
        }
        let label = column.to_string().replace('"', "").to_lowercase();
        seek.push(SeekPart {
            key,
            label,
            pattern,
        });
    }
    let columns_only = create
        .columns
        .iter()
        .all(|c| matches!(c.column.expr, ast::Expr::Identifier(_)));
    if columns_only && create.unique {
        // Uniqueness does not depend on the order or the operator class.
        parts = seek
            .iter()
            .map(|s| IndexPart {
                column: s.key.clone(),
                desc: false,
            })
            .collect::<Vec<_>>()
            .into_iter()
            .zip(&create.columns)
            .map(|(p, c)| IndexPart {
                desc: matches!(c.column.options.sort, Some(ast::OrderBySort::Desc)),
                ..p
            })
            .collect();
        whole = true;
    }
    Index {
        name: create
            .name
            .as_ref()
            .map(last_name)
            .unwrap_or_else(|| "(unnamed)".into()),
        primary: false,
        unique: create.unique,
        complete: whole && parts.len() == seek.len(),
        parts,
        seek,
        method,
        predicate: create
            .predicate
            .as_ref()
            .map(|p| lower_expression(p, table, catalog)),
        nulls_distinct: create.nulls_distinct.unwrap_or(true),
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
