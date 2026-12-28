use weir::analyze::analyze;
use weir::catalog::Catalog;
use weir::diff::{compare, schema_changes};
use weir::lower::lower_script;
use weir::rules::Rules;

/// Written by the tools of each database for the same views.
const DUMPS: [(&str, &str); 4] = [
    ("mysql", include_str!("dumps/views-mysql.sql")),
    ("mariadb", include_str!("dumps/views-mariadb.sql")),
    ("postgresql", include_str!("dumps/views-postgresql.sql")),
    ("sqlserver", include_str!("dumps/views-sqlserver.sql")),
];

fn load(database: &str, schema: &str) -> Catalog {
    Catalog::read(schema, Rules::named(database).unwrap()).unwrap()
}

fn codes(catalog: &Catalog, sql: &str) -> Vec<&'static str> {
    let statements = lower_script(sql, "q.sql", catalog).unwrap();
    analyze(&statements[0], catalog)
        .iter()
        .map(|d| d.code)
        .collect()
}

fn unclear(catalog: &Catalog, sql: &str) -> bool {
    let found = codes(catalog, sql);
    !found.is_empty() && found.iter().all(|c| *c == "not-understood")
}

#[test]
fn dumps_load() {
    for (database, dump) in DUMPS {
        let catalog = load(database, dump);
        for name in ["v1", "vj", "vg", "vv", "vu", "vr"] {
            assert!(catalog.views[name].query.is_some(), "{database}: {name}");
        }
    }
}

#[test]
fn views_are_looked_through() {
    for (database, dump) in DUMPS {
        let catalog = load(database, dump);
        for sql in [
            "select id from v1 where g = 7",
            "select n from vg where g = 7",
            "select id from vv where g = 7 and a = 1",
            "select id from vu where g = 7",
            "select id from vr where g = 7 and n = 1",
            "select w.id from v1 w join v1 z on z.id = w.id where w.g = 7",
            "with x as (select id from v1 where g = 7) select id from x",
            "update v1 set a = 1 where g = 7",
            "delete from v1 where g = 7",
            "insert into v1 (id, g) values (1, 2)",
        ] {
            assert!(
                codes(&catalog, sql).is_empty(),
                "{database}: {sql}: {:?}",
                codes(&catalog, sql)
            );
        }
        // `a` is no key of the groups or partitions in between.
        assert_eq!(
            codes(&catalog, "select x from vj where z = 'a'"),
            ["full-scan"]
        );
        assert_eq!(
            codes(&catalog, "insert into v1 (id) values (1)"),
            ["missing-value"]
        );
        assert!(codes(&catalog, "select nope from v1").contains(&"not-understood"));
    }
}

#[test]
fn stored_views_have_their_own_indexes() {
    for (database, dump, view) in [
        ("postgresql", DUMPS[2].1, "mv"),
        ("sqlserver", DUMPS[3].1, "vs"),
    ] {
        let catalog = load(database, dump);
        assert_eq!(catalog.table(view).unwrap().indexes.len(), 1);
        assert!(codes(&catalog, &format!("select g from {view} where g = 7")).is_empty());
        let column = if view == "mv" { "s" } else { "a" };
        let sql = format!("select g from {view} where {column} = '7'");
        assert_eq!(codes(&catalog, &sql), ["full-scan"]);
    }
}

#[test]
fn triggers_take_over_writes() {
    let catalog = load("sqlserver", DUMPS[3].1);
    assert!(unclear(&catalog, "insert into vo (id) values (1)"));
    let catalog = load(
        "sqlite",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, g INT NOT NULL);
        CREATE VIEW v AS SELECT id FROM t;
        CREATE TRIGGER tr INSTEAD OF INSERT ON v BEGIN INSERT INTO t VALUES (new.id, 1); END;",
    );
    assert!(unclear(&catalog, "insert into v (id) values (1)"));
}

const TABLE: &str = "create table t (id int primary key, g int not null, s varchar(9));
    create index ig on t (g);";

/// What `weir diff` reports for a query between two schemas.
fn worse(before: &str, after: &str, sql: &str) -> (Vec<String>, Vec<&'static str>) {
    let (before, after) = (load("postgresql", before), load("postgresql", after));
    let old = lower_script(sql, "q.sql", &before).unwrap();
    let new = lower_script(sql, "q.sql", &after).unwrap();
    let change = compare((&old[0], &before), (&new[0], &after));
    (change.schema, change.worse.iter().map(|d| d.code).collect())
}

#[test]
fn a_new_definition_can_make_queries_slower() {
    let view = |body: &str| format!("{TABLE} create view v as {body};");
    let plain = view("select id, g, s from t");
    let sql = "select id from v where g = 7";
    let changed = "view v was changed".to_string();
    let (schema, codes) = worse(&plain, &view("select id, g + 1 as g, s from t"), sql);
    assert_eq!(
        (schema, codes),
        (vec![changed.clone()], vec!["full-scan", "wrapped-column"])
    );
    // Relations are numbered differently, which must not matter.
    let joined = view("select t.id, t.g, t.s from t o join t on t.id = o.id");
    let (schema, codes) = worse(&plain, &joined, sql);
    assert_eq!((schema, codes), (vec![changed], vec![]));
    let (schema, codes) = worse(&plain, TABLE, sql);
    assert_eq!(schema, ["view v was dropped"]);
    assert!(codes.iter().all(|c| *c == "not-understood") && !codes.is_empty());
    assert_eq!(worse(&plain, &plain, sql), (vec![], vec![]));
}

#[test]
fn view_changes_are_listed() {
    let list = |before: &str, after: &str| -> Vec<String> {
        let changes = schema_changes(&load("postgresql", before), &load("postgresql", after));
        changes.into_iter().flat_map(|c| c.changes).collect()
    };
    let view = format!("{TABLE} create view v as select id from t;");
    let renamed = format!("{TABLE} create view v (n) as select id from t;");
    let stored = format!("{TABLE} create materialized view v as select id from t with no data;");
    assert_eq!(list(TABLE, &view), ["view v was added"]);
    assert_eq!(list(&view, &renamed), ["view v was changed"]);
    assert_eq!(list(TABLE, &stored), ["table v was added"]);
    assert_eq!(list(&view, &stored), ["table v was added"]);
}

#[test]
fn views_keep_to_themselves() {
    // The text of a view is not the query's to change.
    let schema = format!(
        "{TABLE} create table c (id int primary key, name varchar(9));
        create index cn on c (name);
        create view v as select distinct t.id, c.name from t left join c on c.id = t.g;"
    );
    let catalog = load("postgresql", &schema);
    assert!(codes(&catalog, "select id from v where name = 'a'").is_empty());
    // A CTE or an alias around it does not reach inside.
    let sql = "with t as (select 1 as x) select v.id from v, t where v.id = t.x";
    assert!(codes(&catalog, sql).is_empty());
    let odd =
        format!("{TABLE} create view a as select id from b; create view b as select id from a;");
    assert!(unclear(&load("postgresql", &odd), "select id from a"));
}
