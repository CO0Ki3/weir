//! Schema information, read from `CREATE TABLE` statements such as those
//! printed by `SHOW CREATE TABLE`.

use crate::mysql::{last_name, lower_expression, split_statements};
use crate::print;
use crate::rules::{self, Rules};
use sqlparser::ast::{self, ColumnOption, Statement, TableConstraint};
use sqlparser::tokenizer::Token;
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
    /// As written in the schema, such as `varchar(20)`.
    pub data_type: String,
    pub nullable: bool,
    /// MySQL can fill it in: a default, AUTO_INCREMENT, or a generated value.
    pub has_default: bool,
    /// Computed by MySQL, which rejects any other value.
    pub generated: bool,
}

impl Column {
    /// True if every INSERT has to give a value.
    pub fn is_required(&self) -> bool {
        !self.nullable && !self.has_default
    }

    pub fn collation(&self) -> Option<&str> {
        match &self.class {
            TypeClass::String(collation) => Some(collation),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKey {
    pub columns: Vec<String>,
    pub table: String,
    pub references: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct IndexPart {
    pub column: String,
    pub desc: bool,
}

#[derive(Debug, Clone)]
pub struct Index {
    pub name: String,
    pub primary: bool,
    pub unique: bool,
    /// Leading parts that are whole columns. Parts from the first prefix or
    /// expression part onwards are cut, because they give no usable order.
    pub parts: Vec<IndexPart>,
    /// False if `parts` was cut short, so a unique index proves nothing.
    pub complete: bool,
    /// All declared parts. A prefix or an expression gives no order, but a
    /// condition can still seek on it.
    pub seek: Vec<SeekPart>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeekPart {
    /// Column name, or the text of an expression as `print::key` writes it.
    pub key: String,
    /// The part as declared, for people: `email(20)` or `created_at desc`.
    pub label: String,
}

#[derive(Debug, Clone, Default)]
pub struct Table {
    pub columns: Vec<Column>,
    /// The primary key, if any, comes first.
    pub indexes: Vec<Index>,
    pub fulltext: Vec<Vec<String>>,
    /// Never used for reading, but unique ones still hold.
    pub invisible: Vec<Index>,
    pub foreign_keys: Vec<ForeignKey>,
    pub partitioned: bool,
}

impl Table {
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| c.name == name)
    }

    pub fn primary(&self) -> Option<&Index> {
        self.indexes.iter().find(|i| i.primary)
    }
}

#[derive(Debug, Clone)]
pub struct Catalog {
    pub rules: &'static Rules,
    tables: BTreeMap<String, Table>,
}

impl Default for Catalog {
    fn default() -> Self {
        Catalog {
            rules: &rules::MYSQL,
            tables: BTreeMap::new(),
        }
    }
}

impl Catalog {
    /// Names are matched without case and without the database qualifier.
    pub fn table(&self, name: &str) -> Option<&Table> {
        self.tables.get(name)
    }

    pub fn tables(&self) -> impl Iterator<Item = (&String, &Table)> {
        self.tables.iter()
    }

    /// Reads `CREATE TABLE` statements, or a whole `mysqldump --no-data`.
    pub fn parse(sql: &str) -> Result<Catalog, String> {
        let mut catalog = Catalog::default();
        for mut chunk in split_statements(sql)? {
            let at = chunk.line;
            // Session settings and views do not change any table. A query on a
            // view is reported as reading an unknown table.
            if chunk.starts_with(&["SET"])
                || chunk.starts_with(&["USE"])
                || chunk.starts_with(&["LOCK"])
                || chunk.starts_with(&["UNLOCK"])
                || chunk.starts_with(&["DROP", "VIEW"])
                || chunk.starts_with(&["CREATE", "DATABASE"])
                || chunk.is_create_view()
            {
                continue;
            }
            let partitioned = chunk.cut_partitions();
            let invisible = chunk.cut_invisible();
            match chunk.parse() {
                Ok(Statement::CreateTable(create)) => {
                    let name = last_name(&create.name);
                    let mut table = read_table(&create).map_err(|e| format!("line {at}: {e}"))?;
                    table.partitioned = partitioned;
                    let (hidden, usable) = std::mem::take(&mut table.indexes)
                        .into_iter()
                        .partition(|i| invisible.contains(&i.name.to_lowercase()));
                    (table.invisible, table.indexes) = (hidden, usable);
                    if catalog.tables.insert(name.clone(), table).is_some() {
                        return Err(format!("line {at}: table `{name}` is defined twice"));
                    }
                }
                Ok(Statement::Drop {
                    object_type: ast::ObjectType::Table,
                    names,
                    ..
                }) => names.iter().for_each(|n| {
                    catalog.tables.remove(&last_name(n));
                }),
                // Anything skipped here could change the schema, so refuse it.
                Ok(other) => {
                    let text: String = other.to_string().chars().take(60).collect();
                    return Err(format!("line {at}: statement is not supported: {text}"));
                }
                Err(e) => return Err(format!("line {at}: {e}")),
            }
        }
        Ok(catalog)
    }
}

fn read_table(create: &ast::CreateTable) -> Result<Table, String> {
    let default_collation = table_collation(&create.table_options.to_string());
    let name = last_name(&create.name);
    let mut table = Table::default();
    let mut primary = None;
    let mut others = vec![];

    for def in &create.columns {
        let name = def.name.value.to_lowercase();
        let mut nullable = true;
        let mut has_default = false;
        let mut generated = false;
        let mut collation = None;
        let mut charset = None;
        for option in &def.options {
            let own_index = |label: &str, unique| Index {
                name: label.to_string(),
                primary: false,
                unique,
                parts: vec![IndexPart {
                    column: name.clone(),
                    desc: false,
                }],
                complete: true,
                seek: vec![SeekPart {
                    key: name.clone(),
                    label: name.clone(),
                }],
            };
            match &option.option {
                ColumnOption::NotNull => nullable = false,
                ColumnOption::Default(_) => has_default = true,
                ColumnOption::Generated { .. } => (generated, has_default) = (true, true),
                ColumnOption::DialectSpecific(tokens) => {
                    let auto = |t: &Token| t.to_string().eq_ignore_ascii_case("auto_increment");
                    has_default |= tokens.iter().any(auto);
                }
                ColumnOption::PrimaryKey(_) => {
                    primary = Some(Index {
                        primary: true,
                        ..own_index("PRIMARY", true)
                    })
                }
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
            .map(|c| full_collation(&c))
            .unwrap_or_else(|| default_collation.clone());
        let data_type = def.data_type.to_string().to_lowercase();
        let class = classify(&data_type, collation);
        let is_enum = data_type.starts_with("enum");
        table.columns.push(Column {
            name,
            class,
            data_type,
            nullable,
            // An ENUM falls back to its first member even if it is NOT NULL.
            has_default: has_default || is_enum,
            generated,
        });
    }

    let mut shell = Catalog::default();
    shell.tables.insert(name.clone(), table.clone());
    let read_index = |index: Option<String>, unique, columns: &[ast::IndexColumn]| {
        read_index(index, unique, columns, &name, &shell)
    };
    for constraint in &create.constraints {
        match constraint {
            TableConstraint::PrimaryKey(k) => {
                primary = Some(Index {
                    primary: true,
                    ..read_index(Some("PRIMARY".into()), true, &k.columns)
                })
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
            TableConstraint::ForeignKey(k) => {
                let list = |names: &[ast::Ident]| -> Vec<String> {
                    names.iter().map(|n| n.value.to_lowercase()).collect()
                };
                table.foreign_keys.push(ForeignKey {
                    columns: list(&k.columns),
                    table: last_name(&k.foreign_table),
                    references: list(&k.referred_columns),
                })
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

fn read_index(
    name: Option<String>,
    unique: bool,
    columns: &[ast::IndexColumn],
    table: &str,
    shell: &Catalog,
) -> Index {
    let seek = columns
        .iter()
        .map(|c| seek_part(&c.column, table, shell))
        .collect();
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
        primary: false,
        unique,
        parts,
        complete,
        seek,
    }
}

fn seek_part(part: &ast::OrderByExpr, table: &str, shell: &Catalog) -> SeekPart {
    let desc = matches!(part.options.sort, Some(ast::OrderBySort::Desc));
    let label = format!("{}{}", part.expr, if desc { " desc" } else { "" });
    let label = label.replace('`', "").to_lowercase();
    let key = match &part.expr {
        ast::Expr::Identifier(ident) => ident.value.to_lowercase(),
        // The parser reads the prefix `email(20)` as a function call.
        ast::Expr::Function(f) if is_prefix(f, table, shell) => last_name(&f.name),
        other => print::key(&lower_expression(other, table, shell)),
    };
    SeekPart { key, label }
}

fn is_prefix(f: &ast::Function, table: &str, shell: &Catalog) -> bool {
    let columns = shell.table(table);
    columns.is_some_and(|t| t.column(&last_name(&f.name)).is_some())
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
        .map(|c| full_collation(&c))
        .unwrap_or_else(|| "utf8mb4_0900_ai_ci".into())
}

/// Resolves a character set to its default collation in MySQL 8, so that
/// `CHARSET=utf8mb4` and `COLLATE=utf8mb4_0900_ai_ci` compare as equal.
fn full_collation(name: &str) -> String {
    let name = match name.strip_prefix("charset:") {
        None => name.to_string(),
        Some("utf8mb4") => "utf8mb4_0900_ai_ci".into(),
        Some("latin1") => "latin1_swedish_ci".into(),
        Some("binary") => "binary".into(),
        Some(charset) => format!("{charset}_general_ci"),
    };
    match name.strip_prefix("utf8_") {
        Some(rest) => format!("utf8mb3_{rest}"),
        None => name,
    }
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
