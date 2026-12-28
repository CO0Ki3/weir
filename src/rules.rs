//! Where databases differ in planning and in what they accept. Each entry was
//! measured on a real server; docs/support.md has the comparison.

use crate::catalog::TypeClass;
use sqlparser::dialect::{
    Dialect, MsSqlDialect, MySqlDialect, OracleDialect, PostgreSqlDialect, SQLiteDialect,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    MySql,
    MariaDb,
    PostgreSql,
    SqlServer,
    Sqlite,
    Oracle,
}

/// The other side of a comparison.
#[derive(Debug, Clone, Copy)]
pub enum Other<'a> {
    Column(&'a TypeClass),
    Number(&'a str),
    Boolean,
    /// A quoted value, which takes the type of the column in PostgreSQL.
    Text,
    /// `N'...'` of SQL Server and Oracle, which has a wider type than `varchar`.
    WideText,
    /// `TIMESTAMP '...'` of Oracle, which is finer than its DATE.
    Timestamp,
    /// `systimestamp` of Oracle, which has a time zone too.
    ZonedTimestamp,
}

#[derive(Debug)]
pub struct Rules {
    pub engine: Engine,
    pub name: &'static str,
    pub dialect: &'static (dyn Dialect + Sync),
    /// Secondary indexes end with the key that orders the table, without saying
    /// so: the primary key, or the clustered index of SQL Server.
    pub implied_key: bool,
    /// `ORDER BY id, name` needs no sort by `name` if `id` is unique.
    pub sort_knows_keys: bool,
    /// `a IS NULL` fixes `a` for sorting and grouping, as `a = 1` does.
    pub null_is_constant: bool,
    /// `a IS NULL` leaves an index on (a, b) in the order of `b`.
    pub null_skips_key: bool,
    /// A row whose key is all NULL is not in the index.
    pub null_keys_left_out: bool,
    /// GROUP BY without aggregates stops as DISTINCT does.
    pub group_stops_early: bool,
    /// A unique index allows a single NULL.
    pub unique_null: bool,
    /// Grouping by a key lets a query select the other columns.
    pub group_by_key: bool,
    /// NULL sorts as the largest value.
    pub nulls_last: bool,
    /// Rows that arrive ordered by the first sort keys are sorted in small
    /// batches, so a LIMIT can still stop early.
    pub incremental_sort: bool,
    /// Removing duplicates stops once a LIMIT has enough distinct rows.
    pub distinct_stops_early: bool,
    /// The same for the duplicates of a UNION.
    pub union_stops_early: bool,
    /// An index can give the order that a window function needs. Otherwise all
    /// rows are sorted, whatever the indexes are.
    pub windows_use_indexes: bool,
    /// `row_number() OVER ()` needs no sort and hands on its rows as they come.
    pub bare_window_streams: bool,
    /// `n <= 3` on a `row_number()` from a subquery ends the read like LIMIT.
    pub row_number_stops: bool,
    /// What happens to a query with a column that is not grouped, if it is
    /// accepted at all.
    pub ungrouped: &'static str,
    /// Functions whose comparison with a constant becomes a range on the column.
    pub seeking_functions: &'static [&'static str],
    /// Collation of a utf8mb4 column that names none.
    pub default_collation: &'static str,
    /// Whether an index on a text column serves `LIKE 'x%'` without having been
    /// made for it.
    pub like_uses_any_index: bool,
    /// Collations whose index does serve it, if not every one does.
    pub like_collations: &'static [&'static str],
    /// EXISTS is turned into a join, which can start inside.
    pub exists_joins: bool,
    /// A subquery in FROM hands on its rows as they come, unless its own work
    /// keeps it from doing so. Otherwise it is written out first.
    pub derived_streams: bool,
    /// An INSERT without a column list may give fewer values than columns.
    pub short_insert: bool,
    /// What an UPDATE or DELETE locks beyond the rows it changes.
    pub scan_locks: Option<&'static str>,
    /// Why an INSERT without a required column fails.
    pub required_column: &'static str,
    /// An INSERT without a column list skips identity and computed columns.
    pub skips_generated: bool,
    /// Whether two types compare at all.
    pub compares: fn(own: &TypeClass, other: Other) -> bool,
    /// Whether an index on a column serves a comparison with something of
    /// another type.
    pub index_serves: fn(own: &TypeClass, other: Other) -> bool,
}

impl Rules {
    /// The database with this name on the command line.
    pub fn named(name: &str) -> Option<&'static Rules> {
        match name {
            "mysql" => Some(&MYSQL),
            "mariadb" => Some(&MARIADB),
            "postgresql" => Some(&POSTGRESQL),
            "sqlserver" => Some(&SQLSERVER),
            "sqlite" => Some(&SQLITE),
            "oracle" => Some(&ORACLE),
            _ => None,
        }
    }

    pub fn is_oracle(&self) -> bool {
        self.engine == Engine::Oracle
    }

    pub fn is_sqlite(&self) -> bool {
        self.engine == Engine::Sqlite
    }

    pub fn is_sqlserver(&self) -> bool {
        self.engine == Engine::SqlServer
    }

    pub fn is_mysql(&self) -> bool {
        matches!(self.engine, Engine::MySql | Engine::MariaDb)
    }

    pub fn is_postgres(&self) -> bool {
        self.engine == Engine::PostgreSql
    }
}

const MYSQL_RULES: Rules = Rules {
    engine: Engine::MySql,
    name: "MySQL",
    dialect: &MySqlDialect {},
    implied_key: true,
    sort_knows_keys: false,
    null_is_constant: false,
    null_skips_key: true,
    null_keys_left_out: false,
    group_stops_early: false,
    unique_null: false,
    group_by_key: true,
    nulls_last: false,
    incremental_sort: false,
    distinct_stops_early: true,
    union_stops_early: true,
    windows_use_indexes: false,
    bare_window_streams: true,
    row_number_stops: false,
    ungrouped: "ONLY_FULL_GROUP_BY rejects this query",
    seeking_functions: &[],
    default_collation: "utf8mb4_0900_ai_ci",
    like_uses_any_index: true,
    like_collations: &[],
    exists_joins: true,
    derived_streams: false,
    short_insert: false,
    scan_locks: Some(
        "locks every row it reads until the transaction ends, not only those that match \
         (under REPEATABLE READ, the default)",
    ),
    required_column: "the column is NOT NULL without a default, so MySQL rejects this in strict \
                      mode, the default",
    skips_generated: false,
    compares: |_, _| true,
    index_serves: mysql_index_serves,
};

pub static MYSQL: Rules = MYSQL_RULES;

/// A fork of MySQL. Only what was measured to differ is set here.
pub static MARIADB: Rules = Rules {
    engine: Engine::MariaDb,
    name: "MariaDB",
    union_stops_early: false,
    windows_use_indexes: false,
    bare_window_streams: false,
    row_number_stops: false,
    ungrouped: "MariaDB accepts this query unless ONLY_FULL_GROUP_BY is set",
    seeking_functions: &["date", "year"],
    default_collation: "utf8mb4_uca1400_ai_ci",
    required_column: "the column is NOT NULL without a default, so MariaDB rejects this in strict \
                      mode, the default",
    ..MYSQL_RULES
};

/// MySQL converts the column when the other side is no text, and then cannot
/// use its index. Two columns of one character set only compare if one is
/// `_bin`, which wins. Across character sets the narrower side is converted to
/// utf8mb4.
fn mysql_index_serves(own: &TypeClass, other: Other) -> bool {
    let TypeClass::String(own) = own else {
        return true;
    };
    let other = match other {
        Other::Column(TypeClass::String(other)) => other,
        Other::Column(TypeClass::Other) => return true,
        Other::Text | Other::WideText => return true,
        _ => return false,
    };
    let charset = |c: &str| c.split('_').next().unwrap_or_default().to_string();
    if own == other {
        true
    } else if charset(own) == charset(other) {
        own.ends_with("_bin")
    } else {
        charset(own) == "utf8mb4"
    }
}

pub static POSTGRESQL: Rules = Rules {
    engine: Engine::PostgreSql,
    name: "PostgreSQL",
    dialect: &PostgreSqlDialect {},
    implied_key: false,
    sort_knows_keys: false,
    null_is_constant: false,
    null_skips_key: false,
    null_keys_left_out: false,
    group_stops_early: false,
    unique_null: false,
    group_by_key: true,
    nulls_last: true,
    incremental_sort: true,
    distinct_stops_early: false,
    union_stops_early: false,
    windows_use_indexes: true,
    bare_window_streams: true,
    row_number_stops: true,
    ungrouped: "PostgreSQL rejects this query",
    seeking_functions: &[],
    default_collation: "default",
    // Unless the database uses the C collation, which a dump does not tell.
    like_uses_any_index: false,
    like_collations: &["c", "posix"],
    exists_joins: true,
    derived_streams: true,
    short_insert: true,
    // Only the rows that match.
    scan_locks: None,
    required_column: "the column is NOT NULL without a default, so PostgreSQL rejects this",
    skips_generated: false,
    compares: postgres_compares,
    index_serves: postgres_index_serves,
};

/// The index stays usable if the column itself is not converted.
fn postgres_index_serves(own: &TypeClass, other: Other) -> bool {
    if !postgres_compares(own, other) {
        return false;
    }
    match (own, other) {
        (TypeClass::Integer, Other::Column(TypeClass::Decimal)) => false,
        (TypeClass::Integer, Other::Number(n)) => !n.contains('.'),
        _ => true,
    }
}

/// Whether PostgreSQL has an operator for the comparison at all. True if the
/// types are not known well enough.
pub fn postgres_compares(own: &TypeClass, other: Other) -> bool {
    let family = |c: &TypeClass| match c {
        TypeClass::Integer | TypeClass::Decimal => Some("number".to_string()),
        TypeClass::String(_) => Some("text".into()),
        TypeClass::Named(n) if n.starts_with("date") || n.starts_with("timestamp") => {
            Some("date".into())
        }
        TypeClass::Named(n) => Some(n.clone()),
        TypeClass::Other => None,
    };
    let Some(own) = family(own) else {
        return true;
    };
    match other {
        Other::Column(c) => family(c).is_none_or(|other| own == other),
        Other::Number(_) => own == "number",
        Other::Boolean => own == "boolean",
        Other::Text | Other::WideText | Other::Timestamp | Other::ZonedTimestamp => true,
    }
}

/// Marks the collation of `nchar` and `nvarchar` columns.
pub const WIDE: &str = "wide ";

pub static SQLSERVER: Rules = Rules {
    engine: Engine::SqlServer,
    name: "SQL Server",
    dialect: &MsSqlDialect {},
    implied_key: true,
    sort_knows_keys: true,
    null_is_constant: true,
    null_skips_key: true,
    null_keys_left_out: false,
    group_stops_early: true,
    unique_null: true,
    group_by_key: false,
    nulls_last: false,
    incremental_sort: false,
    distinct_stops_early: true,
    union_stops_early: true,
    windows_use_indexes: true,
    bare_window_streams: true,
    row_number_stops: true,
    ungrouped: "SQL Server rejects this query",
    seeking_functions: &["cast_date"],
    default_collation: "default",
    like_uses_any_index: true,
    like_collations: &[],
    exists_joins: true,
    derived_streams: true,
    short_insert: false,
    // READ COMMITTED, the default, lets go of rows that do not match.
    scan_locks: None,
    required_column: "the column is NOT NULL without a default, so SQL Server rejects this",
    skips_generated: true,
    compares: sqlserver_compares,
    index_serves: sqlserver_index_serves,
};

/// Types that SQL Server does not convert to and from numbers.
fn sqlserver_compares(own: &TypeClass, other: Other) -> bool {
    let apart = |c: &TypeClass| {
        let names = ["uniqueidentifier", "date", "time", "datetimeoffset"];
        matches!(c, TypeClass::Named(n) if names.contains(&n.as_str()))
    };
    let number = |c: &TypeClass| matches!(c, TypeClass::Integer | TypeClass::Decimal);
    match other {
        Other::Column(other) => !(apart(own) && number(other) || number(own) && apart(other)),
        Other::Number(_) => !apart(own),
        _ => true,
    }
}

/// SQL Server converts the side whose type ranks lower: `varchar` gives way to
/// `nvarchar` and to numbers. An index on a converted column is not used to
/// look anything up, except that `nvarchar` sorts like `varchar` in the Windows
/// collations. The older ones, whose names start with SQL_, differ.
fn sqlserver_index_serves(own: &TypeClass, other: Other) -> bool {
    if !sqlserver_compares(own, other) {
        return false;
    }
    let TypeClass::String(own) = own else {
        return true;
    };
    let wide = own.starts_with(WIDE);
    let legacy = own.starts_with("sql_");
    match other {
        Other::Column(TypeClass::String(other)) => {
            let plain = |c: &str| c.strip_prefix(WIDE).unwrap_or(c).to_string();
            // Parameters take the collation of the column.
            let same = plain(own) == plain(other) || plain(other) == "default";
            same && (wide || !legacy || !other.starts_with(WIDE))
        }
        Other::Column(TypeClass::Other) | Other::Text => true,
        Other::WideText => wide || !legacy,
        _ => false,
    }
}

pub static SQLITE: Rules = Rules {
    engine: Engine::Sqlite,
    name: "SQLite",
    dialect: &SQLiteDialect {},
    // The rowid, which an INTEGER PRIMARY KEY is another name for.
    implied_key: true,
    sort_knows_keys: true,
    null_is_constant: true,
    null_skips_key: true,
    null_keys_left_out: false,
    group_stops_early: false,
    unique_null: false,
    group_by_key: true,
    nulls_last: false,
    incremental_sort: true,
    distinct_stops_early: true,
    union_stops_early: false,
    windows_use_indexes: true,
    bare_window_streams: true,
    row_number_stops: false,
    ungrouped: "SQLite accepts this query and takes the value from some row",
    seeking_functions: &[],
    default_collation: "binary",
    // LIKE ignores case, so it needs an index that does.
    like_uses_any_index: false,
    like_collations: &["nocase"],
    exists_joins: false,
    derived_streams: true,
    short_insert: false,
    // A write locks the whole database either way.
    scan_locks: None,
    required_column: "the column is NOT NULL without a default, so SQLite rejects this",
    skips_generated: true,
    compares: |_, _| true,
    index_serves: sqlite_index_serves,
};

/// A value is converted to the type of the column. Between two columns, text
/// gives way to numbers.
fn sqlite_index_serves(own: &TypeClass, other: Other) -> bool {
    let text = |c: &TypeClass| matches!(c, TypeClass::String(_));
    match other {
        Other::Column(TypeClass::Other) => true,
        Other::Column(other) => !text(own) || text(other),
        _ => true,
    }
}

pub static ORACLE: Rules = Rules {
    engine: Engine::Oracle,
    name: "Oracle",
    dialect: &OracleDialect {},
    implied_key: false,
    sort_knows_keys: false,
    null_is_constant: false,
    null_skips_key: false,
    null_keys_left_out: true,
    group_stops_early: false,
    unique_null: false,
    group_by_key: false,
    nulls_last: true,
    incremental_sort: false,
    // It reads everything, even with an index on the column.
    distinct_stops_early: false,
    union_stops_early: false,
    windows_use_indexes: true,
    bare_window_streams: true,
    row_number_stops: true,
    ungrouped: "Oracle rejects this query",
    seeking_functions: &[],
    default_collation: "binary",
    like_uses_any_index: true,
    like_collations: &[],
    exists_joins: true,
    derived_streams: true,
    short_insert: false,
    scan_locks: None,
    required_column: "the column is NOT NULL without a default, so Oracle rejects this",
    skips_generated: false,
    // ORA-22848
    compares: |own, _| !matches!(own, TypeClass::Named(n) if n == "clob"),
    index_serves: oracle_index_serves,
};

/// Text gives way to numbers and dates, `varchar2` to `nvarchar2`, and DATE to
/// TIMESTAMP.
fn oracle_index_serves(own: &TypeClass, other: Other) -> bool {
    let wide = |c: &str| c.starts_with(WIDE);
    let is_timestamp =
        |c: &TypeClass| matches!(c, TypeClass::Named(n) if n.starts_with("timestamp"));
    match own {
        TypeClass::String(own) => match other {
            Other::Number(_) | Other::Timestamp | Other::ZonedTimestamp => false,
            Other::WideText => wide(own),
            Other::Column(TypeClass::String(other)) => wide(own) || !wide(other),
            Other::Column(TypeClass::Other) => true,
            Other::Column(_) => false,
            Other::Boolean | Other::Text => true,
        },
        TypeClass::Named(name) if name == "date" => match other {
            Other::Timestamp | Other::ZonedTimestamp => false,
            Other::Column(other) => !is_timestamp(other),
            _ => true,
        },
        // One with a time zone keeps its index in UTC.
        TypeClass::Named(name) if name == "timestamp" => match other {
            Other::ZonedTimestamp => false,
            Other::Column(TypeClass::Named(other)) => other != "timestamptz",
            _ => true,
        },
        _ => true,
    }
}
