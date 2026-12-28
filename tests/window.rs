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

// The rest are cases that a review found, each confirmed on a real server.

const SCHEMA_WITHOUT_A: &str = "
create table t (id int not null primary key, g int not null, a int, b int, s varchar(20));
create index iga on t (g, a);
";

fn silent(database: &str, sql: &str) {
    assert!(
        codes(database, sql).is_empty(),
        "{database}: {sql}: {:?}",
        codes(database, sql)
    );
}

fn warned(database: &str, sql: &str) {
    assert_eq!(
        codes(database, sql),
        ["limit-not-bounding"],
        "{database}: {sql}"
    );
}

#[test]
fn conditions_left_outside() {
    let mixed = "select id from (select id, g, row_number() over (partition by g order by a) n, sum(b) over (partition by g, b) m from t) x where g = 77";
    let union = "select g from (select g, row_number() over (partition by g order by a) n from t union all select g, 1 from t) x where g = 77";
    let grouped = "select g from (select g, row_number() over (partition by g order by count(*)) n from t group by g, a) x where g = 77";
    for (sql, alone) in [(mixed, "sqlite"), (grouped, "mariadb")] {
        for database in ALL {
            let catalog = catalog(database);
            let statements = lower_script(sql, "q.sql", &catalog).unwrap();
            let plan = serde_json::to_string(&statements[0].root).unwrap();
            let copies = plan.matches("\"77\"").count();
            assert_eq!(copies == 1, database == alone, "{database}: {sql}");
        }
    }
    // It gets as far as the union, but not into its parts.
    for database in ALL {
        let catalog = catalog(database);
        let statements = lower_script(union, "q.sql", &catalog).unwrap();
        let plan = serde_json::to_string(&statements[0].root).unwrap();
        let copies = plan.matches("\"77\"").count();
        assert_eq!(copies == 2, database == "sqlite", "{database}: {copies}");
    }
}

#[test]
fn order_of_a_numbered_subquery() {
    let page = |by: &str| {
        format!(
            "select id from (select id, a, row_number() over (order by a) n from t) x where n > 10 order by {by} limit 5"
        )
    };
    silent("sqlserver", &page("a"));
    silent("sqlserver", &page("n"));
    silent("postgresql", &page("a"));
    warned("postgresql", &page("n"));
    warned("sqlite", &page("a"));
    for function in ["rank()", "dense_rank()"] {
        silent(
            "sqlserver",
            &format!("select id, {function} over (order by a) n from t order by n limit 5"),
        );
    }
    warned(
        "sqlserver",
        "select id, row_number() over (order by a) n from t order by n desc limit 5",
    );
    warned(
        "sqlserver",
        "select id, count(*) over (order by a) n from t order by n limit 5",
    );
}

#[test]
fn limits_on_other_counters() {
    for function in ["rank()", "dense_rank()", "count(*)"] {
        let sql = |by: &str| {
            format!(
                "select id from (select id, {function} over (order by {by}) n from t) x where n <= 5"
            )
        };
        silent("postgresql", &sql("a"));
        warned("postgresql", &sql("b"));
    }
    let on = |kind: &str| {
        format!(
            "select y.id from t y {kind} join (select id, row_number() over (order by a) n from t) x on y.id = x.id and x.n <= 5"
        )
    };
    for kind in ["", "left"] {
        silent("sqlserver", &on(kind));
        silent("postgresql", &on(kind));
        warned("mysql", &on(kind));
    }
    let cte = "with x as materialized (select id, row_number() over (order by a) n from t) select id from x where n <= 5";
    warned("postgresql", cte);
}

#[test]
fn what_sqlite_reads_in_full() {
    for sql in [
        "select id, lead(b) over (order by a) n from t limit 5",
        "select id, row_number() over () n from t order by a limit 5",
        "select id, row_number() over (order by a) n from t order by a, id limit 5",
        "select id, row_number() over (partition by g order by a) n, count(*) over (partition by g) m from t limit 5",
    ] {
        warned("sqlite", sql);
        silent("postgresql", sql);
    }
    for sql in [
        "select id, lag(b) over (order by a) n from t limit 5",
        "select id, lead(b) over (partition by g order by a) n from t limit 5",
        "select id, rank() over (order by a) n, row_number() over (order by a) m from t limit 5",
        "select id, row_number() over (partition by g order by a) n from t order by g limit 5",
    ] {
        silent("sqlite", sql);
    }
    let first = "select id, first_value(b) over (order by a rows between unbounded preceding and unbounded following) n from t limit 5";
    warned("sqlite", first);
    warned("sqlserver", first);
    silent("postgresql", first);
}

#[test]
fn columns_of_a_partition() {
    let turned = "select id, count(*) over (partition by g) n from t order by g desc limit 5";
    let swapped = "select id, sum(id) over (partition by b, a) n from t limit 5";
    for database in ["postgresql", "sqlite"] {
        warned(database, turned);
        warned(database, swapped);
    }
    silent("sqlserver", turned);
    silent(
        "sqlserver",
        "select id, sum(id) over (partition by g, a) n, count(*) over (partition by a, g) m from t limit 5",
    );
}

#[test]
fn distinct_with_a_window() {
    silent(
        "postgresql",
        "select distinct a, row_number() over (order by a) n from t limit 5",
    );
    warned(
        "postgresql",
        "select distinct b, row_number() over (order by a) n from t limit 5",
    );
    let rules = Rules::named("postgresql").unwrap();
    let catalog = Catalog::read(SCHEMA_WITHOUT_A, rules).unwrap();
    let sql = "select distinct id, row_number() over (order by b) n from t limit 5";
    let statements = lower_script(sql, "q.sql", &catalog).unwrap();
    let found = analyze(&statements[0], &catalog);
    let limit = found
        .iter()
        .find(|d| d.code == "limit-not-bounding")
        .unwrap();
    assert!(
        limit.notes.iter().any(|n| n.contains("not enough")),
        "{limit}"
    );
}

#[test]
fn rare_syntax() {
    for (database, call) in [
        (
            "postgresql",
            "sum(b) over (order by a rows between 1 preceding and 1 following exclude current row)",
        ),
        (
            "sqlite",
            "sum(b) over (order by a groups between 1 preceding and current row exclude no others)",
        ),
        (
            "mysql",
            "nth_value(b, 2) from first respect nulls over (order by a)",
        ),
        ("mysql", "first_value(b) respect nulls over (order by a)"),
    ] {
        silent(database, &format!("select id, {call} n from t"));
    }
}
