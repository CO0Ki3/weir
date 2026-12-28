use weir::analyze::analyze;
use weir::catalog::Catalog;
use weir::lower::lower_script;
use weir::rules::Rules;

const SCHEMA: &str = "
create table t (id int not null primary key, g int not null, a int, b int, s varchar(20));
create index iga on t (g, a);
create index ia on t (a);
";

/// MySQL dumps indexes as part of the table.
const MYSQL_SCHEMA: &str = "
create table t (id int not null primary key, g int not null, a int, b int, s varchar(20),
  key iga (g, a), key ia (a));
";

fn catalog(database: &str) -> Catalog {
    let rules = Rules::named(database).unwrap();
    let schema = if rules.is_mysql() {
        MYSQL_SCHEMA
    } else {
        SCHEMA
    };
    Catalog::read(schema, rules).unwrap()
}

const ALL: [&str; 5] = ["mysql", "mariadb", "postgresql", "sqlserver", "sqlite"];
const STREAMING: [&str; 3] = ["postgresql", "sqlserver", "sqlite"];

/// `limit` is written as TOP for SQL Server.
fn codes(database: &str, sql: &str) -> Vec<&'static str> {
    let catalog = catalog(database);
    let mut sql = sql.to_string();
    if database == "sqlserver" && sql.ends_with(" limit 5") {
        sql = sql
            .trim_end_matches(" limit 5")
            .replacen("select", "select top 5", 1);
        sql = sql.replacen("select top 5 distinct", "select distinct top 5", 1);
    }
    let statements = lower_script(&sql, "q.sql", &catalog).unwrap();
    analyze(&statements[0], &catalog)
        .iter()
        .map(|d| d.code)
        .collect()
}

#[test]
fn an_index_gives_the_order() {
    for sql in [
        "select id, row_number() over (order by a) n from t limit 5",
        "select id, row_number() over (partition by g order by a) n from t limit 5",
        "select id, sum(b) over (partition by g) n from t limit 5",
        "select id, row_number() over (order by a) n from t order by a limit 5",
        "select id, row_number() over w n, rank() over w m from t window w as (order by a) limit 5",
        "select g, sum(count(*)) over (order by g) n from t group by g limit 5",
        "select distinct g, count(*) over (partition by g) n from t limit 5",
    ] {
        for database in STREAMING {
            assert!(codes(database, sql).is_empty(), "{database}: {sql}");
        }
        for database in ["mysql", "mariadb"] {
            assert_eq!(
                codes(database, sql),
                ["limit-not-bounding"],
                "{database}: {sql}"
            );
        }
    }
}

#[test]
fn every_row_is_sorted() {
    for sql in [
        "select id, row_number() over (order by b) n from t limit 5",
        "select id, count(*) over () n from t limit 5",
        "select id, sum(b) over (order by a rows between unbounded preceding and unbounded following) n from t limit 5",
        "select id, row_number() over (order by a) n, row_number() over (order by b) m from t limit 5",
        "select id, row_number() over (order by a) n from t order by b limit 5",
        "select id, row_number() over (order by a) n from t order by a desc limit 5",
        "select g, row_number() over (order by count(*)) n from t group by g limit 5",
    ] {
        for database in ALL {
            assert_eq!(
                codes(database, sql),
                ["limit-not-bounding"],
                "{database}: {sql}"
            );
        }
    }
}

#[test]
fn databases_differ() {
    // Only SQL Server knows that row_number() counts upwards.
    let sql = "select id, row_number() over (order by a) n from t order by n limit 5";
    assert!(codes("sqlserver", sql).is_empty());
    assert_eq!(codes("postgresql", sql), ["limit-not-bounding"]);
    assert_eq!(codes("sqlite", sql), ["limit-not-bounding"]);
    // The others sort one partition at a time.
    let sql = "select id, row_number() over (partition by g order by a desc) n from t limit 5";
    assert_eq!(codes("sqlserver", sql), ["limit-not-bounding"]);
    assert!(codes("postgresql", sql).is_empty());
    assert!(codes("sqlite", sql).is_empty());
    let sql = "select id, row_number() over () n from t limit 5";
    assert!(codes("mysql", sql).is_empty());
    assert_eq!(codes("mariadb", sql), ["limit-not-bounding"]);
}

#[test]
fn numbered_pages() {
    let page = |order: &str, condition: &str| {
        format!(
            "select id from (select id, row_number() over (order by {order}) n from t) x where {condition}"
        )
    };
    for condition in [
        "n <= 20",
        "n > 10 and n <= 20",
        "n between 11 and 20",
        "20 >= n",
        "n = 3",
    ] {
        for database in ["postgresql", "sqlserver"] {
            assert!(
                codes(database, &page("a", condition)).is_empty(),
                "{condition}"
            );
            assert_eq!(
                codes(database, &page("b", condition)),
                ["limit-not-bounding"]
            );
        }
        for database in ["mysql", "mariadb", "sqlite"] {
            assert_eq!(
                codes(database, &page("a", condition)),
                ["limit-not-bounding"]
            );
        }
    }
    // The first rows of every partition need them all, which is what was asked for.
    let sql = "select id from (select id, row_number() over (partition by g order by a) n from t) x where n = 1";
    for database in ALL {
        assert!(codes(database, sql).is_empty(), "{database}");
        assert!(
            codes(database, &page("a", "n > 10")).is_empty(),
            "{database}"
        );
    }
}

#[test]
fn conditions_enter_whole_partitions_only() {
    let latest = |condition: &str| {
        format!(
            "select id from (select id, g, a, row_number() over (partition by g order by a) n from t) x where n = 1 and {condition}"
        )
    };
    for database in ALL {
        let catalog = catalog(database);
        let plan = |sql: &str| {
            let statements = lower_script(sql, "q.sql", &catalog).unwrap();
            serde_json::to_string(&statements[0].root).unwrap()
        };
        // Once outside, and once more inside if it was copied there.
        let count = |sql: &str| plan(sql).matches("\"77\"").count();
        assert_eq!(count(&latest("g = 77")), 2, "{database}");
        assert_eq!(count(&latest("a = 77")), 1, "{database}");
        assert_eq!(count(&latest("id = 77")), 1, "{database}");
    }
}
