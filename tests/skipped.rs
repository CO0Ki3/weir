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
    assert_eq!(
        codes("mysql", &search("s, a", "in boolean mode")),
        ["missing-index"]
    );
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

// The rest are cases that a review found, each confirmed on a real server.

fn codes_in(database: &str, schema: &str, sql: &str) -> Vec<&'static str> {
    let catalog = Catalog::read(schema, Rules::named(database).unwrap()).unwrap();
    let statements = lower_script(sql, "q.sql", &catalog).unwrap();
    analyze(&statements[0], &catalog)
        .iter()
        .map(|d| d.code)
        .collect()
}

#[test]
fn a_pivot_is_no_group_by() {
    silent(
        "sqlserver",
        "select * from (select id, g, a from t) s pivot (sum(a) for g in ([1], [2])) p",
    );
    silent(
        "sqlserver",
        "select id, v from t unpivot (v for k in (a, b)) u where u.id = 5 and v = 1",
    );
    let schema = "create table t (id int, a int, b int);";
    let sql = "select id, v from t unpivot (v for k in (a, b)) u where u.id = 5";
    assert_eq!(codes_in("sqlserver", schema, sql), ["full-scan"]);
}

#[test]
fn the_short_not_binds_tighter() {
    for condition in [
        "!(c.n) is null",
        "!c.n is null",
        "!c.n = 1",
        "!isnull(c.n) = 0",
    ] {
        let sql = format!("select t.id from t left join c on c.t_id = t.id where {condition}");
        for database in ["mysql", "mariadb"] {
            assert!(
                !codes(database, &sql).contains(&"outer-join-nullified"),
                "{sql}"
            );
        }
    }
    let sql = "select t.id from t left join c on c.t_id = t.id where !(c.n in (1, 2)) limit 5";
    assert!(codes("mysql", sql).contains(&"outer-join-nullified"));
    silent(
        "mysql",
        "select !a, !isnull(a), !exists(select 1 from c where c.id = 1) from t where g = 1 and !a order by id",
    );
}

#[test]
fn searches_that_an_index_answers() {
    silent(
        "mysql",
        "select id from t where match (s) against ('x') > 0.5",
    );
    let schema = "create table m (id int not null primary key, j json, key mv ((cast(json_extract(`j`,_utf8mb4'$.a') as unsigned array))));";
    for condition in [
        "5 member of (j->'$.a')",
        "json_contains(j->'$.a', '[1]')",
        "json_overlaps(j->'$.a', '[1]')",
    ] {
        let sql = format!("select id from m where {condition}");
        assert!(codes_in("mysql", schema, &sql).is_empty(), "{sql}");
        assert_eq!(
            codes_in(
                "mysql",
                "create table m (id int not null primary key, j json);",
                &sql
            ),
            ["full-scan"]
        );
    }
    let boolean = "select id from m where match (s) against ('x' in boolean mode)";
    let table = |engine: &str| {
        format!("create table m (id int not null primary key, s text) ENGINE={engine};")
    };
    assert_eq!(
        codes_in("mysql", &table("InnoDB"), boolean),
        ["missing-index"]
    );
    assert!(codes_in("mysql", &table("MyISAM"), boolean).is_empty());
}

#[test]
fn names_that_are_keywords_elsewhere() {
    let schema =
        "create table e (id int not null primary key, `mod` int, `lock` int, key m (`mod`));";
    assert!(
        codes_in(
            "mysql",
            schema,
            "select e.mod, e.lock from e where e.mod = 3"
        )
        .is_empty()
    );
    silent(
        "postgresql",
        "select x.id from (select id, t_id from c where id = 1) cycle join t x using (id)",
    );
    silent(
        "postgresql",
        "select count(*) cycle from t join c using (id) where t.id = 1",
    );
    let with = "create table cy (id int primary key, cycle int, status int);";
    let sql = "update cy set status = 1 where cycle = 5 and id = 1";
    assert!(codes_in("postgresql", with, sql).is_empty());
    assert_eq!(
        codes_in("postgresql", &with.replace(", status int", ""), sql),
        ["not-understood"]
    );
}

#[test]
fn totals_over_a_primary_key() {
    let sql = "select id, s, count(*) from t group by id with rollup";
    assert_eq!(codes("mysql", sql), ["arbitrary-value"]);
    silent(
        "mysql",
        "select id, count(*) from t group by id with rollup",
    );
}

#[test]
fn more_common_statements() {
    for sql in [
        "select id from t (nolock) where g = 1",
        "select x.id from t x (nolock) join c (nolock) on c.t_id = x.id where x.g = 1",
    ] {
        assert!(
            codes("sqlserver", sql).iter().all(|c| *c == "not-modelled"),
            "{sql}"
        );
    }
    silent("sqlserver", "select next value for sq");
    silent(
        "mysql",
        "update t, c set t.a = c.n where c.t_id = t.id and t.g = 1",
    );
    silent(
        "postgresql",
        "select array(select id from c where c.t_id = 1)",
    );
}

#[test]
fn long_inserts_stay_fast() {
    let rows = vec!["(interval(3, 1, 2), char(65), !(1))"; 10_000].join(", ");
    let start = std::time::Instant::now();
    codes(
        "mysql",
        &format!("insert into c (id, t_id, n) values {rows}"),
    );
    // Far more than it takes, since a busy machine is no mistake.
    assert!(start.elapsed().as_secs() < 20);
}

#[test]
fn text_that_ends_too_early() {
    assert_eq!(
        codes("postgresql", "select id from t for no key"),
        ["not-understood"]
    );
}
