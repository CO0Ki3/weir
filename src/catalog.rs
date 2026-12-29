//! Schema information, read from `CREATE TABLE` statements such as those
//! printed by `SHOW CREATE TABLE`.

use crate::chunk::{split_statements, without_routines};
use crate::lower::{last_name, lower_expression, schema_of};
use crate::plan::Expr;
use crate::print;
use crate::rules::{self, Engine, Rules, WIDE};
use serde::Serialize;
use sqlparser::ast::{self, ColumnOption, Statement, TableConstraint};
use sqlparser::tokenizer::Token;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TypeClass {
    Integer,
    Decimal,
    /// Carries the collation, since equality depends on it.
    String(String),
    /// Compares as itself only with the type of this name, such as `date` or `uuid`.
    Named(String),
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
    /// An IDENTITY of SQL Server. Setting it takes SET IDENTITY_INSERT, and an
    /// INSERT that names no columns skips it.
    pub identity: bool,
    pub auto_increment: bool,
    /// Generated, and computed whenever it is read.
    pub computed: bool,
}

impl Column {
    /// True if every INSERT has to give a value.
    pub fn is_required(&self) -> bool {
        !self.nullable && !self.has_default
    }

    pub fn collation(&self) -> Option<&str> {
        match &self.class {
            TypeClass::String(c) => Some(c.strip_prefix(WIDE).unwrap_or(c)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKey {
    pub columns: Vec<String>,
    /// As written. `table` is the key in the catalog.
    pub schema: Option<String>,
    pub table: String,
    pub references: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Method {
    /// B-tree: exact values, ranges, and an order.
    Ordered,
    /// Exact values only.
    Hash,
    /// GIN, GiST and the like. What they serve depends on the operator.
    Search,
    /// BRIN: skips blocks, which narrows less than a B-tree.
    Block,
}

impl Method {
    pub fn is_ordered(&self) -> bool {
        *self == Method::Ordered
    }
}

#[derive(Debug, Clone)]
pub struct IndexPart {
    pub column: String,
    pub desc: bool,
    pub nulls_first: bool,
}

#[derive(Debug, Clone)]
pub struct Index {
    pub name: String,
    pub primary: bool,
    /// SQL Server stores the rows in the order of this index.
    pub clustered: bool,
    pub unique: bool,
    /// Leading parts that are whole columns. Parts from the first prefix or
    /// expression part onwards are cut, because they give no usable order.
    pub parts: Vec<IndexPart>,
    /// False if `parts` was cut short, so a unique index proves nothing.
    pub complete: bool,
    pub method: Method,
    /// Condition of a partial index, over the table alone.
    pub predicate: Option<Expr>,
    /// False if a unique index allows only one NULL.
    pub nulls_distinct: bool,
    /// Columns that are only stored along.
    pub include: Vec<String>,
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
    /// Made for LIKE with a fixed start, and for no order.
    pub pattern: bool,
    /// The column behind a key with another collation, if LIKE can use it.
    pub like: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Table {
    /// The schema it is in, where the dump says so.
    pub schema: Option<String>,
    pub columns: Vec<Column>,
    /// The primary key, if any, comes first.
    pub indexes: Vec<Index>,
    pub fulltext: Vec<Vec<String>>,
    /// Kept by MyISAM or Aria instead of InnoDB.
    pub myisam: bool,
    /// Never used for reading, but unique ones still hold.
    pub invisible: Vec<Index>,
    pub foreign_keys: Vec<ForeignKey>,
    /// Names of constraints without an index that is read.
    pub constraints: BTreeSet<String>,
    pub partitioned: bool,
    /// The columns that decide about the partition, where they are known.
    pub partition_by: Vec<String>,
    /// How many partitions there are, or zero if that is not known.
    pub partitions: usize,
    /// Stored in no order at all, which SQL Server allows.
    pub heap: bool,
    /// Other tables add their rows to it, beyond the reach of its keys.
    pub inherited: bool,
    /// A trigger runs before an INSERT and may fill in columns.
    pub filled_by_trigger: bool,
    /// What a new text column gets, in MySQL.
    pub collation: String,
    /// Columns that a CHECK reads.
    pub checked: BTreeSet<String>,
    /// Columns that a CHECK keeps from being NULL.
    pub proven: BTreeSet<String>,
    /// The same by the name of the CHECK, if old rows have not been checked.
    pub unproven: BTreeMap<String, String>,
}

impl Index {
    /// Whether a constant is part of the key, which keeps every row in the index.
    pub fn has_constant(&self) -> bool {
        let constant = |c: char| c.is_ascii_digit() || c == '\'';
        self.seek.iter().any(|s| s.key.starts_with(constant))
    }

    /// The condition of a partial index.
    pub fn describe_filter(&self) -> Option<String> {
        self.predicate.as_ref().map(print::key)
    }

    /// What sets this index apart, apart from its name.
    pub fn describe(&self) -> String {
        let parts: Vec<&str> = self.seek.iter().map(|p| p.label.as_str()).collect();
        let mut text = format!("({})", parts.join(", "));
        match self.method {
            Method::Ordered => {}
            Method::Hash => text.push_str(" using hash"),
            Method::Search => text.push_str(" using a search method"),
            Method::Block => text.push_str(" using brin"),
        }
        if !self.include.is_empty() {
            text.push_str(&format!(" include ({})", self.include.join(", ")));
        }
        if let Some(predicate) = &self.predicate {
            text.push_str(&format!(" where {}", print::key(predicate)));
        }
        text
    }
}

impl Table {
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| c.name == name)
    }

    /// The index that the rows are stored by.
    pub fn ordering(&self) -> Option<&Index> {
        let clustered = self.indexes.iter().find(|i| i.clustered);
        clustered.or_else(|| self.primary().filter(|_| !self.heap))
    }

    /// Notes how the table is partitioned.
    pub fn divide(&mut self, by: Option<Partitioning>) {
        let Some(by) = by else {
            return;
        };
        self.partitioned = true;
        self.partitions = by.count;
        let known = |w: &String| self.column(w).is_some();
        self.partition_by = by.words.into_iter().filter(known).collect();
        // `PARTITION BY KEY ()` means the primary key.
        if by.key && self.partition_by.is_empty() {
            let key = self.primary().into_iter().flat_map(|k| &k.parts);
            self.partition_by = key.map(|p| p.column.clone()).collect();
        }
    }

    pub fn primary(&self) -> Option<&Index> {
        self.indexes.iter().find(|i| i.primary)
    }
}

/// What follows PARTITION BY.
pub struct Partitioning {
    /// Whether it is `KEY`, which can do without columns.
    pub key: bool,
    /// Words in the parentheses, among them the columns.
    pub words: Vec<String>,
    pub count: usize,
}

/// A query that the schema gives a name.
#[derive(Debug, Clone)]
pub struct View {
    /// `None` if the parser does not know its text.
    pub query: Option<Box<ast::Query>>,
    /// Names from `CREATE VIEW v (a, b)`, if it lists any.
    pub columns: Vec<ast::Ident>,
    /// Stored as a table, with indexes of its own.
    pub stored: bool,
    /// `ALGORITHM=TEMPTABLE`: computed before the query around it.
    pub separate: bool,
    /// The schema it is in, where the dump says so.
    pub schema: Option<String>,
    /// WITH READ ONLY.
    pub read_only: bool,
    /// Columns that the view itself gives a default.
    pub defaults: BTreeSet<String>,
    /// Kinds of writes that a trigger or a rule carries out, in upper case.
    pub redirected: BTreeSet<String>,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct Catalog {
    pub rules: &'static Rules,
    tables: BTreeMap<String, Table>,
    /// For names that several schemas use, or did, those schemas.
    shared: BTreeMap<String, BTreeSet<String>>,
    /// Functions of the schema that aggregate, and those that return sets.
    pub aggregates: BTreeSet<String>,
    pub set_returning: BTreeSet<String>,
    /// Domains that bring a default.
    pub defaulting: BTreeSet<String>,
    pub views: BTreeMap<String, View>,
    /// Virtual tables of SQLite.
    pub virtual_tables: BTreeSet<String>,
}

impl Default for Catalog {
    fn default() -> Self {
        Catalog::new(&rules::MYSQL)
    }
}

/// Built-in functions of PostgreSQL that return sets.
const SET_RETURNING: &[&str] = &[
    "unnest",
    "generate_series",
    "generate_subscripts",
    "json_array_elements",
    "json_array_elements_text",
    "json_each",
    "json_each_text",
    "json_object_keys",
    "json_populate_recordset",
    "json_to_recordset",
    "jsonb_array_elements",
    "jsonb_array_elements_text",
    "jsonb_each",
    "jsonb_each_text",
    "jsonb_object_keys",
    "jsonb_path_query",
    "jsonb_populate_recordset",
    "jsonb_to_recordset",
    "regexp_matches",
    "regexp_split_to_table",
    "string_to_table",
    "ts_stat",
];

impl Catalog {
    pub fn new(rules: &'static Rules) -> Catalog {
        Catalog {
            rules,
            tables: BTreeMap::new(),
            shared: BTreeMap::new(),
            aggregates: BTreeSet::new(),
            set_returning: BTreeSet::new(),
            defaulting: BTreeSet::new(),
            views: BTreeMap::new(),
            virtual_tables: BTreeSet::new(),
        }
    }

    /// The schema that a name without one means first.
    fn default_schema(&self) -> Option<&'static str> {
        match self.rules.engine {
            Engine::PostgreSql => Some("public"),
            Engine::SqlServer => Some("dbo"),
            _ => None,
        }
    }

    fn is_default(&self, schema: Option<&str>) -> bool {
        schema.is_none_or(|s| self.default_schema() == Some(s))
    }

    /// Adds a table under its last name. If several schemas have one of that name,
    /// only that of the default schema keeps it, and the others go by both parts.
    /// False if the table is there already.
    pub fn place(&mut self, name: &str, table: Table) -> bool {
        let full = |t: &Table| format!("{}.{name}", t.schema.as_deref().unwrap_or_default());
        let default = self.is_default(table.schema.as_deref());
        let known = self.tables.get(name);
        if known.is_some() || self.shared.contains_key(name) {
            let schemas = self.shared.entry(name.to_string()).or_default();
            schemas.extend(known.and_then(|t| t.schema.clone()));
            schemas.extend(table.schema.clone());
        }
        let key = match known {
            Some(old) if old.schema == table.schema || old.schema.is_none() && default => {
                return false;
            }
            Some(old) if !self.is_default(old.schema.as_deref()) => {
                let key = full(old);
                let old = self.tables.remove(name).expect("just found");
                self.tables.insert(key, old);
                if default {
                    name.to_string()
                } else {
                    full(&table)
                }
            }
            Some(_) if default => return false,
            None if default || self.schemas_with(name).is_empty() => name.to_string(),
            _ => full(&table),
        };
        self.tables.insert(key, table).is_none()
    }

    /// The schemas of the tables with this name, if they need them to be told apart.
    pub fn schemas_with(&self, name: &str) -> Vec<&str> {
        // Hardly any name is shared, so most lookups end here.
        let schemas = self.shared.get(name).into_iter().flatten();
        let there = |s: &&String| self.tables.contains_key(&format!("{s}.{name}"));
        schemas.filter(there).map(|s| s.as_str()).collect()
    }

    /// The key of the table that a name means. A schema that is not in the dump does
    /// not count, since two test databases often have different names.
    pub fn table_key(&self, schema: Option<&str>, name: &str) -> Option<String> {
        if let Some(schema) = schema {
            let full = format!("{schema}.{name}");
            if self.tables.contains_key(&full) {
                return Some(full);
            }
        }
        let table = self.tables.get(name)?;
        let same = schema.is_none() || table.schema.as_deref() == schema;
        let other = || table.schema.is_none() || self.schemas_with(name).is_empty();
        (same || other()).then(|| name.to_string())
    }

    /// Lets foreign keys name their tables like everything else.
    fn settle(&mut self) {
        let shell = self.clone();
        for table in self.tables.values_mut() {
            for key in &mut table.foreign_keys {
                let schema = key.schema.as_deref().or(table.schema.as_deref());
                if let Some(found) = shell.table_key(schema, &key.table) {
                    key.table = found;
                }
            }
        }
    }

    /// Names tables alike in two versions of a schema, of which one can have a
    /// second table of the same name.
    pub fn align(&mut self, other: &mut Catalog) {
        let shared = |c: &Catalog| -> BTreeSet<String> {
            let keys = c.tables.iter().filter_map(|(key, t)| {
                let rest = key.strip_prefix(t.schema.as_deref()?)?.strip_prefix('.')?;
                Some(rest.to_string())
            });
            keys.collect()
        };
        let names: BTreeSet<String> = shared(self).union(&shared(other)).cloned().collect();
        for name in names {
            self.qualify(&name);
            other.qualify(&name);
        }
    }

    fn qualify(&mut self, name: &str) {
        let schema = self.tables.get(name).and_then(|t| t.schema.clone());
        let Some(schema) = schema.filter(|s| !self.is_default(Some(s))) else {
            return;
        };
        let schemas = self.shared.entry(name.to_string()).or_default();
        schemas.insert(schema.clone());
        let full = format!("{schema}.{name}");
        let table = self.tables.remove(name).expect("just found");
        self.tables.insert(full.clone(), table);
        let keys = self.tables.values_mut().flat_map(|t| &mut t.foreign_keys);
        keys.filter(|k| k.table == name)
            .for_each(|k| k.table = full.clone());
    }

    /// Names are matched without case. See `table_key` for the schema.
    pub fn table(&self, name: &str) -> Option<&Table> {
        self.tables.get(name)
    }

    /// Replaces the indexes of a table, to try others.
    pub fn set_indexes(&mut self, table: &str, indexes: Vec<Index>) {
        if let Some(table) = self.tables.get_mut(table) {
            table.indexes = indexes;
        }
    }

    /// Tables and views go by their last name. Only a view that shares it with
    /// one of another schema goes by both parts.
    pub fn add_view(&mut self, name: String, view: View) {
        let taken = self
            .views
            .get(&name)
            .is_some_and(|v| v.schema != view.schema);
        let key = match &view.schema {
            Some(schema) if taken => format!("{schema}.{name}"),
            _ => name,
        };
        self.views.insert(key, view);
    }

    /// The key of the view that `schema.name` means, unless that is a table.
    pub fn view_key(&self, schema: Option<&str>, name: &str) -> Option<String> {
        if let Some(schema) = schema {
            let full = format!("{schema}.{name}");
            if self.views.contains_key(&full) {
                return Some(full);
            }
        }
        let view = self.views.get(name)?;
        if let Some(table) = self.table(name) {
            let named = schema.is_some() && view.schema.as_deref() == schema;
            if view.stored || !named || table.schema.as_deref() == schema {
                return None;
            }
        }
        Some(name.to_string())
    }

    /// Whether an expression can turn one row into several.
    pub fn may_multiply(&self, expr: &Expr) -> bool {
        let mut found = false;
        expr.walk(&mut |e| {
            if let Expr::Call { name, .. } = e {
                found |=
                    SET_RETURNING.contains(&name.as_str()) || self.set_returning.contains(name);
            }
        });
        found
    }

    /// Tables of SQL Server without a clustered index.
    pub fn mark_heaps(&mut self) {
        for table in self.tables.values_mut() {
            table.heap = !table.indexes.iter().any(|i| i.clustered);
        }
    }

    pub fn table_mut(&mut self, name: &str) -> Option<&mut Table> {
        self.tables.get_mut(name)
    }

    pub fn insert(&mut self, name: String, table: Table) -> Option<Table> {
        self.tables.insert(name, table)
    }

    pub fn remove(&mut self, name: &str) -> Option<Table> {
        self.tables.remove(name)
    }

    pub fn tables(&self) -> impl Iterator<Item = (&String, &Table)> {
        self.tables.iter()
    }

    /// Reads the schema in the form that the tools of a database write it.
    pub fn read(sql: &str, rules: &'static Rules) -> Result<Catalog, String> {
        let mut catalog = match rules.engine {
            Engine::MySql | Engine::MariaDb => Catalog::parse_mysql(sql, rules),
            Engine::PostgreSql | Engine::SqlServer | Engine::Sqlite | Engine::Oracle => {
                Catalog::parse_definitions(sql, rules)
            }
        }?;
        catalog.settle();
        Ok(catalog)
    }

    pub fn parse(sql: &str) -> Result<Catalog, String> {
        Catalog::read(sql, &rules::MYSQL)
    }

    /// Reads `CREATE TABLE` statements, or a whole `mysqldump --no-data`.
    fn parse_mysql(sql: &str, rules: &'static Rules) -> Result<Catalog, String> {
        let mut catalog = Catalog::new(rules);
        let (sql, filled) = without_routines(sql);
        // Of a dump with several databases
        let mut database: Option<String> = None;
        for mut chunk in split_statements(&sql, rules)? {
            let at = chunk.line;
            // mysqldump writes a placeholder for each view first. The last one counts.
            if chunk.is_create_view() {
                if let Some((name, view)) = chunk.view() {
                    catalog.add_view(name, view);
                }
                continue;
            }
            if chunk.starts_with(&["USE"]) {
                database = chunk.name_after("USE");
                continue;
            }
            // Session settings do not change any table.
            if chunk.starts_with(&["SET"])
                || chunk.starts_with(&["LOCK"])
                || chunk.starts_with(&["UNLOCK"])
                // Sequences of MariaDB
                || chunk.starts_with(&["DO"])
                || chunk.starts_with(&["CREATE", "SEQUENCE"])
                || chunk.starts_with(&["DROP", "SEQUENCE"])
                || chunk.starts_with(&["DROP", "VIEW"])
                || chunk.starts_with(&["CREATE", "DATABASE"])
            {
                continue;
            }
            // How mysqldump, unlike mariadb-dump, writes a sequence of MariaDB.
            if chunk.is_sequence() {
                continue;
            }
            let partitioning = chunk.cut_partitions();
            chunk.cut_versioning();
            let invisible = chunk.cut_invisible();
            match chunk.parse() {
                Ok(Statement::CreateTable(create)) => {
                    let name = last_name(&create.name);
                    let mut table =
                        read_table(&create, rules).map_err(|e| format!("line {at}: {e}"))?;
                    table.divide(partitioning);
                    let (hidden, usable) = std::mem::take(&mut table.indexes)
                        .into_iter()
                        .partition(|i| invisible.contains(&i.name.to_lowercase()));
                    (table.invisible, table.indexes) = (hidden, usable);
                    table.schema = table.schema.or(database.clone());
                    if !catalog.place(&name, table) {
                        return Err(format!("line {at}: table `{name}` is defined twice"));
                    }
                }
                Ok(Statement::Drop {
                    object_type: ast::ObjectType::Table,
                    names,
                    ..
                }) => names.iter().for_each(|n| {
                    let schema = schema_of(n).or(database.clone());
                    if let Some(key) = catalog.table_key(schema.as_deref(), &last_name(n)) {
                        catalog.tables.remove(&key);
                    }
                }),
                // Anything skipped here could change the schema, so refuse it.
                Ok(other) => {
                    let text: String = other.to_string().chars().take(60).collect();
                    return Err(format!("line {at}: statement is not supported: {text}"));
                }
                Err(e) => return Err(format!("line {at}: {e}")),
            }
        }
        for name in filled {
            if let Some(table) = catalog.tables.get_mut(&name) {
                table.filled_by_trigger = true;
            }
        }
        Ok(catalog)
    }
}

pub fn read_table(create: &ast::CreateTable, rules: &'static Rules) -> Result<Table, String> {
    let default_collation = match rules.engine {
        Engine::MySql | Engine::MariaDb => {
            table_collation(&create.table_options.to_string(), rules)
        }
        Engine::PostgreSql | Engine::SqlServer | Engine::Sqlite | Engine::Oracle => {
            rules.default_collation.into()
        }
    };
    let name = last_name(&create.name);
    let options = create
        .table_options
        .to_string()
        .to_lowercase()
        .replace(' ', "");
    let mut table = Table {
        myisam: options.contains("engine=myisam") || options.contains("engine=aria"),
        schema: schema_of(&create.name),
        collation: default_collation.clone(),
        ..Table::default()
    };
    let mut primary = None;
    let mut others = vec![];

    for def in &create.columns {
        let name = def.name.value.to_lowercase();
        let mut nullable = true;
        let mut has_default = false;
        let mut generated = false;
        let mut identity = false;
        let mut auto_increment = false;
        let mut computed = false;
        let mut collation = None;
        let mut charset = None;
        for option in &def.options {
            let own_index = |label: &str, unique| Index {
                name: label.to_string(),
                primary: false,
                clustered: false,
                unique,
                parts: vec![IndexPart {
                    column: name.clone(),
                    desc: false,
                    nulls_first: true,
                }],
                complete: true,
                method: Method::Ordered,
                predicate: None,
                nulls_distinct: true,
                include: vec![],
                seek: vec![SeekPart {
                    key: name.clone(),
                    label: name.clone(),
                    pattern: false,
                    like: None,
                }],
            };
            match &option.option {
                ColumnOption::NotNull => nullable = false,
                ColumnOption::Default(_) => has_default = true,
                ColumnOption::Generated {
                    generation_expr,
                    generated_as,
                    generation_expr_mode,
                    ..
                } => {
                    let stored = Some(ast::GeneratedExpressionMode::Stored);
                    computed = generation_expr.is_some() && *generation_expr_mode != stored;
                    has_default = true;
                    identity =
                        generation_expr.is_none() && (rules.is_sqlserver() || rules.is_oracle());
                    let always = matches!(generated_as, ast::GeneratedAs::Always);
                    generated = !identity || (rules.is_oracle() && always);
                }
                ColumnOption::DialectSpecific(tokens) => {
                    let auto = |t: &Token| {
                        let text = t.to_string().to_lowercase();
                        text == "auto_increment" || text == "autoincrement"
                    };
                    auto_increment |= tokens.iter().any(auto);
                    has_default |= auto_increment;
                }
                ColumnOption::PrimaryKey(_) => {
                    primary = Some(Index {
                        primary: true,
                        ..own_index("PRIMARY", true)
                    })
                }
                ColumnOption::Unique(_) => others.push(own_index(&name, true)),
                ColumnOption::Check(_) => {
                    table.checked.insert(name.clone());
                }
                ColumnOption::Collation(c) => collation = Some(c.to_string().to_lowercase()),
                ColumnOption::CharacterSet(c) => {
                    charset = Some(format!("charset:{}", c.to_string().to_lowercase()))
                }
                _ => {}
            }
        }
        let collation = collation
            .or(charset)
            .map(|c| match rules.engine {
                Engine::MySql | Engine::MariaDb => full_collation(&c, rules),
                Engine::PostgreSql | Engine::SqlServer | Engine::Sqlite | Engine::Oracle => {
                    c.rsplit('.').next().unwrap_or(&c).replace('"', "")
                }
            })
            .unwrap_or_else(|| default_collation.clone());
        let mut data_type = def.data_type.to_string().to_lowercase();
        // `"char"` is another type than `char`.
        if rules.is_postgres() && data_type != "\"char\"" {
            data_type = data_type.replace('"', "").replace("public.", "");
        }
        let wide = data_type.starts_with("nvarchar") || data_type.starts_with("nchar");
        let collation = if wide {
            format!("{WIDE}{collation}")
        } else {
            collation
        };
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
            identity,
            auto_increment,
            computed,
        });
    }

    let mut shell = Catalog::new(rules);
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
            TableConstraint::ForeignKey(k) => table.foreign_keys.push(read_foreign_key(k)),
            TableConstraint::Check(k) => {
                let words = k.expr.to_string().to_lowercase();
                let words = words.split(|c: char| !c.is_alphanumeric() && c != '_');
                let words: BTreeSet<&str> = words.collect();
                let read = table.columns.iter().map(|c| c.name.clone());
                let read: Vec<String> = read.filter(|c| words.contains(c.as_str())).collect();
                table.checked.extend(read);
                let mut condition = &*k.expr;
                while let ast::Expr::Nested(inside) = condition {
                    condition = inside;
                }
                if let ast::Expr::IsNotNull(column) = condition
                    && let ast::Expr::Identifier(column) = &**column
                {
                    table.proven.insert(column.value.to_lowercase());
                }
            }
            _ => {}
        }
    }

    let mut null_key = false;
    if rules.is_sqlite() {
        let text = create.to_string().to_uppercase();
        let options = text.rsplit(')').next().unwrap_or_default();
        let stored = options.contains("WITHOUT ROWID");
        let strict = options.contains("STRICT");
        let mut parts = primary.iter().flat_map(|k| &k.parts);
        let only = match (parts.next(), parts.next()) {
            (Some(only), None) => Some(only.column.clone()),
            _ => None,
        };
        // INTEGER PRIMARY KEY is the rowid, which SQLite numbers by itself. An
        // old quirk leaves out the form with DESC.
        let rowid = table
            .columns
            .iter_mut()
            .find(|c| Some(&c.name) == only.as_ref() && c.data_type == "integer");
        let alias = !stored && rowid.is_some() && !text.contains("PRIMARY KEY DESC");
        rowid.into_iter().for_each(|c| c.has_default |= alias);
        table.heap = !stored && !alias;
        null_key = !stored && !alias && !strict;
    }
    // Only SQLite lets other primary keys hold NULL.
    if let Some(key) = primary.as_ref().filter(|_| !null_key) {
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
        let Some(column) = plain_column(&c.column.expr, table, shell) else {
            break;
        };
        let desc = matches!(c.column.options.sort, Some(ast::OrderBySort::Desc));
        parts.push(IndexPart {
            column,
            desc,
            // MySQL sorts NULL as the smallest value.
            nulls_first: !desc,
        });
    }
    let complete = parts.len() == columns.len();
    let name = name
        .or_else(|| parts.first().map(|p| p.column.clone()))
        .unwrap_or_else(|| "(expression)".into());
    Index {
        name,
        primary: false,
        clustered: false,
        unique,
        parts,
        complete,
        method: Method::Ordered,
        predicate: None,
        nulls_distinct: true,
        include: vec![],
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
        other if plain_column(other, table, shell).is_some() => {
            plain_column(other, table, shell).expect("just checked")
        }
        other => print::key(&lower_expression(other, table, shell)),
    };
    SeekPart {
        key,
        label,
        pattern: false,
        like: None,
    }
}

/// The column that an index part is, also if it repeats its collation.
pub fn plain_column(part: &ast::Expr, table: &str, catalog: &Catalog) -> Option<String> {
    match part {
        ast::Expr::Identifier(ident) => Some(ident.value.to_lowercase()),
        ast::Expr::Collate { expr, collation } => {
            let ast::Expr::Identifier(ident) = &**expr else {
                return None;
            };
            let name = ident.value.to_lowercase();
            let column = catalog.table(table)?.column(&name)?;
            (column.collation() == Some(last_name(collation).as_str())).then_some(name)
        }
        _ => None,
    }
}

fn is_prefix(f: &ast::Function, table: &str, shell: &Catalog) -> bool {
    let columns = shell.table(table);
    columns.is_some_and(|t| t.column(&last_name(&f.name)).is_some())
}

pub fn read_foreign_key(key: &ast::ForeignKeyConstraint) -> ForeignKey {
    let list = |names: &[ast::Ident]| names.iter().map(|n| n.value.to_lowercase()).collect();
    ForeignKey {
        columns: list(&key.columns),
        schema: schema_of(&key.foreign_table),
        table: last_name(&key.foreign_table),
        references: list(&key.referred_columns),
    }
}

fn table_collation(options: &str, rules: &Rules) -> String {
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
        .map(|c| full_collation(&c, rules))
        .unwrap_or_else(|| rules.default_collation.into())
}

/// Resolves a character set to its default collation, so that in MySQL
/// `CHARSET=utf8mb4` and `COLLATE=utf8mb4_0900_ai_ci` compare as equal.
fn full_collation(name: &str, rules: &Rules) -> String {
    let name = match name.strip_prefix("charset:") {
        None => name.to_string(),
        Some("utf8mb4") => rules.default_collation.into(),
        Some("latin1") => "latin1_swedish_ci".into(),
        Some("binary") => "binary".into(),
        Some(charset) => format!("{charset}_general_ci"),
    };
    match name.strip_prefix("utf8_") {
        Some(rest) => format!("utf8mb3_{rest}"),
        None => name,
    }
}

pub fn classify(data_type: &str, collation: String) -> TypeClass {
    let head: String = data_type
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    match head.as_str() {
        _ if data_type.ends_with(']') => TypeClass::Other,
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "bool" | "serial"
        | "bigserial" | "smallserial" => TypeClass::Integer,
        // An integer in MySQL, but a type of its own in PostgreSQL.
        "boolean" => TypeClass::Named(head),
        "decimal" | "numeric" | "dec" | "number" => TypeClass::Decimal,
        "bit" => TypeClass::Integer,
        "nchar" | "nvarchar" | "ntext" | "char" | "varchar" | "character" | "tinytext" | "text"
        | "mediumtext" | "longtext" | "enum" => TypeClass::String(collation),
        "nclob" | "clob" => TypeClass::Named("clob".into()),
        "date" | "datetime" | "datetimeoffset" | "smalldatetime" | "year" | "uuid" | "inet"
        | "uniqueidentifier" => TypeClass::Named(head),
        "timestamp" | "timestamptz" | "time" | "timetz" => {
            let zone = head.ends_with("tz") || data_type.contains("with time zone");
            TypeClass::Named(format!(
                "{}{}",
                head.trim_end_matches("tz"),
                if zone { "tz" } else { "" }
            ))
        }
        _ => TypeClass::Other,
    }
}
