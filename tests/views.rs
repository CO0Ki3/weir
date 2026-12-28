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
    let change = compare((&old[0], &before), (&new[0], &after), &Default::default());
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

// The rest are cases that a review found, each confirmed on a real server.

const PLAIN: &str = "create table t (id int not null primary key, g int not null, s varchar(9), u int generated always as (g + 1) stored);
    create index ig on t (g);
    create table c (id int not null primary key, n int);";

fn with(view: &str) -> Catalog {
    load("postgresql", &format!("{PLAIN} {view}"))
}

#[test]
fn a_view_can_share_its_name_with_a_table() {
    let dump = "CREATE TABLE public.orders (id integer NOT NULL, total integer);
        CREATE VIEW api.orders AS SELECT id FROM public.orders WHERE total > 0;
        CREATE VIEW rpt.orders AS SELECT DISTINCT total FROM public.orders;
        ALTER TABLE ONLY api.orders ALTER COLUMN id SET DEFAULT 1;
        ALTER TABLE ONLY public.orders ADD CONSTRAINT orders_pkey PRIMARY KEY (id);";
    let catalog = load("postgresql", dump);
    assert_eq!(catalog.views.len(), 2);
    for sql in [
        "select total from public.orders where id = 1",
        "select total from orders where id = 1",
        "select id from api.orders where id = 1",
        "insert into public.orders (id) values (1) on conflict (id) do nothing",
    ] {
        assert!(
            codes(&catalog, sql).is_empty(),
            "{sql}: {:?}",
            codes(&catalog, sql)
        );
    }
    assert_eq!(
        codes(&catalog, "update rpt.orders set total = 1"),
        ["read-only-view"]
    );
    assert!(
        codes(&catalog, "insert into public.orders (total) values (1)").contains(&"missing-value")
    );
}

#[test]
fn inserts_name_the_columns_of_the_view() {
    let catalog = with(
        "create view v as select id as key, s as val, g from t; create view w as select id, n from c;",
    );
    for sql in [
        "insert into v (key, val, g) values (1, 'a', 2) on conflict (key) do update set val = excluded.val returning key",
        "insert into v values (1, 'a', 2)",
        "insert into w values (5)",
    ] {
        assert!(
            codes(&catalog, sql).is_empty(),
            "{sql}: {:?}",
            codes(&catalog, sql)
        );
    }
    assert_eq!(
        codes(
            &catalog,
            "insert into v (key, g) values (1, 2) on conflict (g) do nothing"
        ),
        ["missing-index"]
    );
    assert_eq!(
        codes(&catalog, "insert into v values (1, 'a')"),
        ["missing-value"]
    );
    // The table has the column, but the view does not show it.
    assert!(unclear(
        &catalog,
        "insert into v (key, g, s) values (1, 2, 'a')"
    ));
    let catalog = load("sqlserver", "create table t (id int not null generated always as identity, g int not null, s varchar(9));
        create view v as select id, g as a, s from t;");
    assert!(codes(&catalog, "insert into v values (1, 'a')").is_empty());
    assert!(codes(&catalog, "insert into v (a) output inserted.a values (1)").is_empty());
    let catalog = load(
        "mysql",
        "create table t (id int not null primary key, s varchar(9)); create view v as select id, s as val from t;",
    );
    assert!(
        codes(
            &catalog,
            "insert into v (id, val) values (1, 'a') on duplicate key update val = values(val)"
        )
        .is_empty()
    );
}

#[test]
fn defaults_rules_and_triggers_of_views() {
    let view = "create view v as select id, g, u from t;";
    let filled = with(&format!(
        "{view} ALTER TABLE ONLY public.v ALTER COLUMN g SET DEFAULT 7;"
    ));
    assert!(codes(&filled, "insert into v (id) values (1)").is_empty());
    let update = "update v set u = 8 where id = 1";
    assert_eq!(codes(&with(view), update), ["generated-column"]);
    for instead in [
        "CREATE RULE r AS ON UPDATE TO public.v DO INSTEAD NOTHING;",
        "CREATE TRIGGER tr INSTEAD OF INSERT OR UPDATE ON public.v FOR EACH ROW EXECUTE FUNCTION f();",
    ] {
        assert!(
            codes(&with(&format!("{view} {instead}")), update).is_empty(),
            "{instead}"
        );
    }
    let rule = format!(
        "{view} CREATE RULE r AS ON INSERT TO public.v DO INSTEAD INSERT INTO t (id, g) VALUES (new.id, 1);"
    );
    assert!(unclear(&with(&rule), "insert into v (id) values (1)"));
}

#[test]
fn views_that_reject_writes() {
    for (body, all) in [
        ("select distinct id, g from t", true),
        ("select g, count(*) as id from t group by g", true),
        ("select t.id, t.g from t join c on c.id = t.id", false),
    ] {
        let catalog = with(&format!("create view v as {body};"));
        for sql in [
            "update v set g = 1",
            "delete from v",
            "insert into v (id, g) values (1, 2)",
        ] {
            assert_eq!(codes(&catalog, sql), ["read-only-view"], "{body}: {sql}");
        }
        let schema = format!(
            "create table t (id int not null primary key, g int); create table c (id int not null primary key); create view v as {body};"
        );
        for database in ["mysql", "mariadb", "sqlserver", "sqlite"] {
            let catalog = load(database, &schema);
            assert_eq!(
                codes(&catalog, "delete from v where id = 1"),
                ["read-only-view"],
                "{database}: {body}"
            );
            let updates =
                codes(&catalog, "update v set g = 1 where id = 1").contains(&"read-only-view");
            assert_eq!(updates, all || database == "sqlite", "{database}: {body}");
        }
    }
}

#[test]
fn top_100_percent_is_no_limit() {
    let catalog = load(
        "sqlserver",
        "create table t (id int not null primary key, g int); create index ig on t (g);
        create view v as select top (100) percent id, g from t order by id;
        create view w as select top 100 percent id, g from t order by g;",
    );
    for sql in [
        "select id from v where g = 5",
        "select id from v where id = 5",
        "select id from w where id = 5",
    ] {
        assert!(
            codes(&catalog, sql).is_empty(),
            "{sql}: {:?}",
            codes(&catalog, sql)
        );
    }
}

#[test]
fn another_wording_is_no_change() {
    let quiet = |before: &str, after: &str, sql: &str| {
        let view = |body: &str| format!("{PLAIN} create view v as {body};");
        let (_, codes) = worse(&view(before), &view(after), sql);
        assert!(codes.is_empty(), "{after}: {codes:?}");
    };
    quiet(
        "select a.id, a.g from t a join t b on b.id = a.g",
        "select a.id, a.g from t b join t a on b.id = a.g",
        "select id from v where g = 1",
    );
    quiet(
        "select id, g from t where lower(t.s) = 'a'",
        "select id, g from t x where lower(x.s) = 'a'",
        "select id from v",
    );
    quiet(
        "select id from t where g = 1 union all select id from t where id = 1",
        "select id from t where id = 1 union all select id from t where g = 1",
        "select id from v",
    );
}

#[test]
fn a_changed_view_hides_no_lost_index() {
    let before = format!("{PLAIN} create view v as select t.id, t.g from t join c on c.id = t.id;");
    let after = before
        .replace("create index ig on t (g);", "")
        .replace("from t join c", "from c join t");
    for sql in [
        "select id from v where g = 1 and id in (select id from c where n = 1)",
        "select id from v where g = 1 and id > 5",
    ] {
        let (_, codes) = worse(&before, &after, sql);
        assert!(
            codes.contains(&"full-scan") || codes.contains(&"index-lost"),
            "{sql}: {codes:?}"
        );
    }
    let shown = |body: &str| format!("{PLAIN} create view v as select {body} from t;");
    let (_, codes) = worse(
        &shown("id, g"),
        &shown("id"),
        "insert into v (id, g) values (1, 2)",
    );
    assert!(codes.contains(&"not-understood"), "{codes:?}");
    let (_, codes) = worse(
        &shown("id, g"),
        &shown("distinct id, g"),
        "delete from v where id = 1",
    );
    assert!(codes.contains(&"read-only-view"), "{codes:?}");
}

#[test]
fn text_that_dumps_contain() {
    let catalog = load("mariadb", "CREATE TABLE `t` (`id` int NOT NULL, `g` int, PRIMARY KEY (`id`));
        CREATE VIEW `v` AS select `t`.`id` AS `id` from `t` where !exists(select 1 from `t` `z` where `z`.`id` = `t`.`g` limit 1) and !(`t`.`id` in (1,2)) and !(`t`.`g` <=> 3);");
    assert!(catalog.views["v"].query.is_some());
    let catalog = load(
        "sqlserver",
        "create table t (id int not null primary key);
        -- view: [dbo].[new name]\ncreate view oldname as select id from t\n;",
    );
    assert!(codes(&catalog, "select id from [new name] where id = 1").is_empty());
}

#[test]
fn nested_views_stay_small() {
    let mut schema = PLAIN.to_string();
    for i in 1..30 {
        let from = if i == 1 {
            "t".to_string()
        } else {
            format!("v{}", i - 1)
        };
        schema += &format!(
            "create view v{i} as select id, case when g = 1 then g + 1 when g = 2 then g + 3 else g end as g from {from};"
        );
    }
    let start = std::time::Instant::now();
    codes(
        &load("postgresql", &schema),
        "select id from v29 where id = 1 and g = 3",
    );
    assert!(start.elapsed().as_secs() < 5);
}
