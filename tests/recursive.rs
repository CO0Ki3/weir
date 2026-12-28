use weir::analyze::analyze;
use weir::catalog::Catalog;
use weir::lower::lower_script;
use weir::rules::Rules;

const ALL: [&str; 5] = ["mysql", "mariadb", "postgresql", "sqlserver", "sqlite"];

fn codes_with(database: &str, index: bool, sql: &str) -> Vec<&'static str> {
    let rules = Rules::named(database).unwrap();
    let table = "create table c (id int not null primary key, parent_id int, name varchar(20)";
    let schema = match (rules.is_mysql(), index) {
        (true, true) => format!("{table}, key ip (parent_id));"),
        (false, true) => format!("{table}); create index ip on c (parent_id);"),
        (_, false) => format!("{table});"),
    };
    let catalog = Catalog::read(&schema, rules).unwrap();
    let mut sql = sql.to_string();
    if database == "sqlserver" {
        sql = sql.replace("with recursive", "with");
        if sql.ends_with(" limit 5") {
            sql = sql
                .trim_end_matches(" limit 5")
                .replace(") select", ") select top 5");
        }
    }
    let statements = lower_script(&sql, "q.sql", &catalog).unwrap();
    analyze(&statements[0], &catalog)
        .iter()
        .map(|d| d.code)
        .collect()
}

fn codes(database: &str, sql: &str) -> Vec<&'static str> {
    codes_with(database, true, sql)
}

const TREE: &str = "with recursive r as (select id, name, 1 as depth from c where id = 1
    union all select c.id, c.name, r.depth + 1 from c join r on c.parent_id = r.id)";

#[test]
fn each_round_needs_the_index() {
    for database in ALL {
        for sql in [
            format!("{TREE} select id from r"),
            format!("{TREE} select r.id from r join c on c.id = r.id where r.depth < 3"),
            format!("{TREE} select a.id from r a join r b on a.id = b.id"),
            TREE.replace(" as (", "(id, name, depth) as (") + " select depth from r",
            TREE.replace(
                "c join r on c.parent_id = r.id",
                "r, c where c.parent_id = r.id",
            ) + " select id from r",
        ] {
            assert!(
                codes(database, &sql).is_empty(),
                "{database}: {sql}: {:?}",
                codes(database, &sql)
            );
            assert!(
                codes_with(database, false, &sql).contains(&"full-scan"),
                "{database}: {sql}"
            );
        }
    }
}

#[test]
fn upwards_needs_only_the_key() {
    let sql = "with recursive r as (select id, parent_id from c where id = 9
        union all select c.id, c.parent_id from c join r on c.id = r.parent_id) select id from r";
    for database in ALL {
        assert!(codes_with(database, false, sql).is_empty(), "{database}");
    }
}

#[test]
fn a_limit_can_end_the_recursion() {
    let sql = format!("{TREE} select id from r limit 5");
    for database in ["postgresql", "sqlserver", "sqlite"] {
        assert!(codes(database, &sql).is_empty(), "{database}");
    }
    for database in ["mysql", "mariadb"] {
        assert_eq!(codes(database, &sql), ["limit-not-bounding"], "{database}");
    }
    // A recursion with UNION stops as well, unlike other unions.
    let sql = sql.replace("union all", "union");
    assert!(codes("postgresql", &sql).is_empty());
    assert!(codes("sqlite", &sql).is_empty());
    let sorted = format!("{TREE} select id from r order by depth limit 5");
    for database in ALL {
        assert_eq!(
            codes(
                database,
                &sorted.replace(
                    " order by depth",
                    if database == "sqlserver" {
                        ""
                    } else {
                        " order by depth"
                    }
                )
            )
            .is_empty(),
            database == "sqlserver"
        );
    }
}

#[test]
fn series_and_names() {
    for database in ALL {
        let series = "with recursive n (i) as (select 1 union all select i + 1 from n where i < 10) select i from n";
        assert!(codes(database, series).is_empty(), "{database}");
        // Without a reference to itself it is an ordinary CTE, open to conditions.
        let plain =
            "with recursive x as (select id, name as x from c) select id from x where id = 7";
        assert!(codes(database, plain).is_empty(), "{database}");
        let missing = format!("{TREE} select nope from r");
        assert_eq!(codes(database, &missing), ["not-understood"], "{database}");
        let inside = TREE.replace("c.name, r", "r.nope, r") + " select id from r";
        assert_eq!(codes(database, &inside), ["not-understood"], "{database}");
    }
    // Two of them, one built on the other, and one inside a view.
    let two = format!(
        "{TREE}, s as (select id from r union all select c.id from c join s on c.parent_id = s.id) select id from s"
    );
    assert!(codes("postgresql", &two).is_empty());
    let rules = Rules::named("postgresql").unwrap();
    let schema = format!(
        "create table c (id int primary key, parent_id int, name varchar(20));
        create view tree as {TREE} select id, depth from r;"
    );
    let catalog = Catalog::read(&schema, rules).unwrap();
    let statements = lower_script("with recursive r as (select id from tree union all select id + 1 from r where id < 3) select id from r", "q.sql", &catalog).unwrap();
    let found: Vec<_> = analyze(&statements[0], &catalog)
        .iter()
        .map(|d| d.code)
        .collect();
    assert_eq!(found, ["full-scan"]);
}

#[test]
fn conditions_stay_outside() {
    // `id = 7` in the first part would end the walk before it begins.
    let rules = Rules::named("postgresql").unwrap();
    let schema = "create table c (id int primary key, parent_id int, name varchar(20));";
    let catalog = Catalog::read(schema, rules).unwrap();
    let sql = format!("{TREE} select id from r where id = 77");
    let statements = lower_script(&sql, "q.sql", &catalog).unwrap();
    let plan = serde_json::to_string(&statements[0].root).unwrap();
    assert_eq!(plan.matches("\"77\"").count(), 1);
}
