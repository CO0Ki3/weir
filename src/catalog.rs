//! Schema information, read from `CREATE TABLE` statements such as those
//! printed by `SHOW CREATE TABLE`.

use crate::mysql::{last_name, split_statements};
use sqlparser::ast::{self, ColumnOption, Statement, TableConstraint};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeClass {
    Integer,
    Decimal,
    /// Carries the collation, since equality depends on it.
    String(String),
    /// Carries the type name: `date` and `datetime` do not compare as one type.
    Temporal(String),
    Other,
}

#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub class: TypeClass,
    pub nullable: bool,
}

#[derive(Debug, Clone)]
pub struct IndexPart {
    pub column: String,
    pub desc: bool,
}

#[derive(Debug, Clone)]
pub struct Index {
    pub name: String,
    pub unique: bool,
    /// Leading parts that are whole columns. Parts from the first prefix or
    /// expression part onwards are cut, because they give no usable order.
    pub parts: Vec<IndexPart>,
    /// False if `parts` was cut short, so a unique index proves nothing.
    pub complete: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Table {
    pub columns: Vec<Column>,
    /// The primary key, if any, comes first and is named `PRIMARY`.
    pub indexes: Vec<Index>,
    pub fulltext: Vec<Vec<String>>,
}

impl Table {
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| c.name == name)
    }

    pub fn primary(&self) -> Option<&Index> {
        self.indexes.iter().find(|i| i.name == "PRIMARY")
    }
}

#[derive(Debug, Clone, Default)]
pub struct Catalog {
    tables: BTreeMap<String, Table>,
}

impl Catalog {
    /// Names are matched without case and without the database qualifier.
    pub fn table(&self, name: &str) -> Option<&Table> {
        self.tables.get(name)
    }

    pub fn parse(sql: &str) -> Result<Catalog, String> {
        let mut catalog = Catalog::default();
        for chunk in split_statements(sql)? {
            let at = chunk.line;
            match chunk.parse() {
                Ok(Statement::CreateTable(create)) => {
                    let name = last_name(&create.name);
                    let table = read_table(&create).map_err(|e| format!("line {at}: {e}"))?;
                    if catalog.tables.insert(name.clone(), table).is_some() {
                        return Err(format!("line {at}: table `{name}` is defined twice"));
                    }
                }
                // Anything skipped here could change the schema, so refuse it.
                Ok(other) => {
                    let text: String = other.to_string().chars().take(60).collect();
                    return Err(format!("line {at}: only CREATE TABLE is supported: {text}"));
                }
                Err(e) => return Err(format!("line {at}: {e}")),
            }
        }
        Ok(catalog)
    }
}

fn read_table(create: &ast::CreateTable) -> Result<Table, String> {
    let default_collation = table_collation(&create.table_options.to_string());
    let mut table = Table::default();
    let mut primary = None;
    let mut others = vec![];

    for def in &create.columns {
        let name = def.name.value.to_lowercase();
        let mut nullable = true;
        let mut collation = None;
        let mut charset = None;
        for option in &def.options {
            let own_index = |label: &str, unique| Index {
                name: label.to_string(),
                unique,
                parts: vec![IndexPart {
                    column: name.clone(),
                    desc: false,
                }],
                complete: true,
            };
            match &option.option {
                ColumnOption::NotNull => nullable = false,
                ColumnOption::PrimaryKey(_) => primary = Some(own_index("PRIMARY", true)),
                ColumnOption::Unique(_) => others.push(own_index(&name, true)),
                ColumnOption::Collation(c) => collation = Some(c.to_string().to_lowercase()),
                ColumnOption::CharacterSet(c) => {
                    charset = Some(format!("charset:{}", c.to_string().to_lowercase()))
                }
                _ => {}
            }
        }
        let collation = collation
            .or(charset)
            .unwrap_or_else(|| default_collation.clone());
        let class = classify(&def.data_type.to_string().to_lowercase(), collation);
        table.columns.push(Column {
            name,
            class,
            nullable,
        });
    }

    for constraint in &create.constraints {
        match constraint {
            TableConstraint::PrimaryKey(k) => {
                primary = Some(read_index(Some("PRIMARY".into()), true, &k.columns))
            }
            TableConstraint::Unique(k) => {
                let name = k
                    .index_name
                    .as_ref()
                    .or(k.name.as_ref())
                    .map(|n| n.value.clone());
                others.push(read_index(name, true, &k.columns))
            }
            TableConstraint::Index(k) => {
                let name = k.name.as_ref().map(|n| n.value.clone());
                // Hash indexes have no order; InnoDB silently builds a B-tree instead.
                others.push(read_index(name, false, &k.columns))
            }
            TableConstraint::FulltextOrSpatial(k) if k.fulltext => {
                let columns = read_index(None, false, &k.columns).parts;
                table
                    .fulltext
                    .push(columns.into_iter().map(|p| p.column).collect())
            }
            _ => {}
        }
    }

    if let Some(key) = &primary {
        for part in &key.parts {
            if let Some(c) = table.columns.iter_mut().find(|c| c.name == part.column) {
                c.nullable = false;
            }
        }
    }
    table.indexes = primary.into_iter().chain(others).collect();
    for part in table.indexes.iter().flat_map(|i| &i.parts) {
        if table.column(&part.column).is_none() {
            return Err(format!("index uses unknown column `{}`", part.column));
        }
    }
    Ok(table)
}

fn read_index(name: Option<String>, unique: bool, columns: &[ast::IndexColumn]) -> Index {
    let mut parts = vec![];
    for c in columns {
        let ast::Expr::Identifier(ident) = &c.column.expr else {
            break;
        };
        let desc = matches!(c.column.options.sort, Some(ast::OrderBySort::Desc));
        parts.push(IndexPart {
            column: ident.value.to_lowercase(),
            desc,
        });
    }
    let complete = parts.len() == columns.len();
    let name = name
        .or_else(|| parts.first().map(|p| p.column.clone()))
        .unwrap_or_else(|| "(expression)".into());
    Index {
        name,
        unique,
        parts,
        complete,
    }
}

fn table_collation(options: &str) -> String {
    let words: Vec<String> = options
        .to_lowercase()
        .split(|c: char| c.is_whitespace() || c == '=' || c == ',')
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect();
    let after = |key: &str| {
        words
            .iter()
            .position(|w| w == key)
            .and_then(|i| words.get(i + 1))
            .cloned()
    };
    after("collate")
        .or_else(|| {
            after("charset")
                .or_else(|| after("set"))
                .map(|c| format!("charset:{c}"))
        })
        .unwrap_or_else(|| "default".into())
}

fn classify(data_type: &str, collation: String) -> TypeClass {
    let head: String = data_type
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    match head.as_str() {
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "bool"
        | "boolean" => TypeClass::Integer,
        "decimal" | "numeric" | "dec" => TypeClass::Decimal,
        "char" | "varchar" | "character" | "tinytext" | "text" | "mediumtext" | "longtext"
        | "enum" => TypeClass::String(collation),
        "date" | "datetime" | "timestamp" | "time" | "year" => TypeClass::Temporal(head),
        _ => TypeClass::Other,
    }
}
