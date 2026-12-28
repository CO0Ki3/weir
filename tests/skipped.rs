//! What Weir says about syntax that it used to skip.

use weir::analyze::analyze;
use weir::catalog::Catalog;
use weir::lower::lower_script;
use weir::rules::Rules;

fn codes(database: &str, sql: &str) -> Vec<&'static str> {
    let read = |name: &str| std::fs::read_to_string(format!("tests/corpus/{name}.sql")).unwrap();
    let schema = read(&format!("{database}-schema"));
    let catalog = Catalog::read(&schema, Rules::named(database).unwrap()).unwrap();
    let statements = lower_script(sql, "q.sql", &catalog).unwrap();
    assert_eq!(statements.len(), 1);
    analyze(&statements[0], &catalog)
        .iter()
        .map(|d| d.code)
        .collect()
}

fn silent(database: &str, sql: &str) {
    assert!(
        codes(database, sql).is_empty(),
        "{database}: {sql}: {:?}",
        codes(database, sql)
    );
}

#[test]
fn totals() {
    silent(
        "mysql",
        "select g, a, count(*) from t group by g, a with rollup limit 5",
    );
    silent(
        "sqlserver",
        "select top 5 g, a, count(*) n from t group by rollup (g, a)",
    );
    silent(
        "sqlserver",
        "select top 5 g, a, count(*) n from t group by g, a with rollup",
    );
    for (database, sql) in [
        (
            "mysql",
            "select a, g, count(*) from t group by a, g with rollup limit 5",
        ),
        (
            "mysql",
            "select g, count(*) from t group by g with rollup order by g limit 5",
        ),
        (
            "postgresql",
            "select g, a, count(*) from t group by rollup (g, a) limit 5",
        ),
        (
            "sqlserver",
            "select top 5 g, a, count(*) n from t group by cube (g, a)",
        ),
        (
            "sqlserver",
            "select top 5 g, a, count(*) n from t group by grouping sets ((g, a), (g), ())",
        ),
    ] {
        assert_eq!(codes(database, sql), ["limit-not-bounding"], "{sql}");
    }
    // Each group has one row, but the totals do not.
    silent(
        "mysql",
        "select id, count(*) from t group by id with rollup",
    );
    silent(
        "postgresql",
        "select id, count(*) from t group by cube (id)",
    );
    silent(
        "postgresql",
        "select g, a, count(*) from t group by grouping sets ((g), (a))",
    );
    assert_eq!(
        codes(
            "postgresql",
            "select b, count(*) from t group by rollup (g)"
        ),
        ["arbitrary-value"]
    );
    // The primary key fixes the other columns only where it is part of every group.
    for (keys, rejected) in [
        ("rollup (id)", true),
        ("grouping sets ((id), ())", true),
        ("grouping sets ((id, g), (id))", false),
        ("id, rollup (g)", false),
    ] {
        let sql = format!("select id, s, count(*) from t group by {keys}");
        assert_eq!(
            codes("postgresql", &sql) == ["arbitrary-value"],
            rejected,
            "{keys}"
        );
    }
    // The condition would remove rows from the totals of the others.
    let rules = Rules::named("postgresql").unwrap();
    let schema = std::fs::read_to_string("tests/corpus/postgresql-schema.sql").unwrap();
    let catalog = Catalog::read(&schema, rules).unwrap();
    let sql = "select n from (select g, count(*) n from t group by rollup (g)) x where g = 77";
    let plan = serde_json::to_string(&lower_script(sql, "q", &catalog).unwrap()[0].root).unwrap();
    assert_eq!(plan.matches("\"77\"").count(), 1);
}

#[test]
fn full_text() {
    let search = |columns: &str, mode: &str| {
        format!("select id from t where match ({columns}) against ('x' {mode})")
    };
    silent("mysql", &search("s", ""));
    silent("mysql", &search("t.s", "in boolean mode"));
    assert_eq!(codes("mysql", &search("s, a", "")), ["missing-index"]);
    // MyISAM needs no index for this one.
    silent("mysql", &search("s, a", "in boolean mode"));
    silent("sqlserver", "select id from t where contains(s, 'x')");
}

#[test]
fn units_are_no_columns() {
    silent(
        "sqlserver",
        "select datediff(day, d, getdate()) n from t where g = 1",
    );
    assert_eq!(
        codes(
            "sqlserver",
            "select id from t where dateadd(day, 1, d) > getdate()"
        ),
        ["full-scan", "wrapped-column"]
    );
    assert_eq!(
        codes("sqlserver", "select dateadd(day, 1, nope) n from t"),
        ["not-understood"]
    );
}

#[test]
fn any_and_all() {
    for database in ["mysql", "mariadb", "postgresql", "sqlserver"] {
        // Over no rows, ALL is true even for the NULL of an unmatched row.
        silent(
            database,
            "select t.id from t left join c on c.t_id = t.id where c.n > all (select n from c z where z.t_id = 1)",
        );
        assert_eq!(
            codes(
                database,
                "select id from t where a > any (select n from c where name = 'x')"
            ),
            ["full-scan", "full-scan"]
        );
    }
}

#[test]
fn natural_joins() {
    silent(
        "postgresql",
        "select t.g from t natural join (select id from c where t_id = 1) x",
    );
    // It joins by every shared column, of which there is only `id`.
    assert_eq!(
        codes(
            "postgresql",
            "select t.g from t natural join c group by t.id"
        ),
        ["redundant-aggregate"]
    );
}

#[test]
fn writes() {
    silent("postgresql", "update t set (a, b) = (1, 2) where g = 1");
    assert_eq!(
        codes("postgresql", "update t set (a, nope) = (1, 2) where g = 1"),
        ["not-understood"]
    );
    assert_eq!(
        codes("sqlserver", "update top (10) t set a = 1 where b = 1"),
        ["full-scan"]
    );
    assert_eq!(
        codes("sqlserver", "delete top (10) percent from t where b = 1"),
        ["full-scan"]
    );
    assert_eq!(
        codes(
            "sqlserver",
            "delete x output deleted.id from t x where x.b = 1"
        ),
        ["full-scan"]
    );
    assert_eq!(
        codes("mysql", "select id from t where b = 1 lock in share mode"),
        ["full-scan"]
    );
}

#[test]
fn turned_tables() {
    let pivot = |condition: &str| {
        format!(
            "select q.g, q.[1] from (select g, a, b from t where {condition}) p pivot (sum(b) for a in ([1], [2])) q"
        )
    };
    silent("sqlserver", &pivot("g = 1"));
    assert_eq!(codes("sqlserver", &pivot("b = 1")), ["full-scan"]);
    assert_eq!(
        codes("sqlserver", &pivot("g = 1").replace("q.g", "q.a")),
        ["not-understood"]
    );
    let unpivot =
        "select id, k, v from (select id, a, b from t where g = 1) p unpivot (v for k in (a, b)) q";
    silent("sqlserver", unpivot);
    assert_eq!(
        codes("sqlserver", &unpivot.replace("id, k, v", "id, a")),
        ["not-understood"]
    );
}

#[test]
fn tables_from_json() {
    let sql = "select x.v from t, json_table(t.j, '$[*]' columns (v int path '$.v', nested path '$.w' columns (w int path '$'))) x where t.g = 1 and x.w = 1";
    silent("mysql", sql);
    silent("mariadb", sql);
    assert_eq!(
        codes("mysql", &sql.replace("x.w", "x.z")),
        ["not-understood"]
    );
}

#[test]
fn words_that_only_look_like_syntax() {
    // Columns can carry these names.
    for (database, sql) in [
        (
            "mysql",
            "select mod(a, 2), char(65), a mod 2 from t where g = 1",
        ),
        (
            "mysql",
            "select x.charset from (select s as charset from t where g = 1) x",
        ),
        (
            "postgresql",
            "select x.cycle, x.search from (select a as cycle, b as search from t where g = 1) x",
        ),
        (
            "sqlserver",
            "select x.[top], x.hash from (select a as [top], b as hash from t where g = 1) x",
        ),
        (
            "sqlite",
            "select x.materialized from (select a as materialized from t where g = 1) x",
        ),
    ] {
        silent(database, sql);
    }
}
