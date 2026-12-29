//! Lookups that have to go through every partition. How often MySQL 8.4 and
//! PostgreSQL 17 looked was counted for the same queries.

use weir::analyze::analyze;
use weir::catalog::Catalog;
use weir::lower::lower_script;
use weir::replay::Replay;
use weir::rules::{MYSQL, POSTGRESQL, Rules};

const RANGE: &str = "create table o (id int not null, d int not null, u int, primary key (id, d), key by_u (u))
    partition by range (d) (partition p0 values less than (10), partition p1 values less than (20), partition p2 values less than maxvalue);
    create table h (id int not null, u int, primary key (id), key by_u (u)) partition by key () partitions 8;
    create table n (id int primary key, o int, d int, key by_d (d));";

fn found(schema: &str, rules: &'static Rules, sql: &str) -> Vec<String> {
    let catalog = Catalog::read(schema, rules).unwrap();
    let statement = lower_script(sql, "q.sql", &catalog).unwrap().remove(0);
    let all = analyze(&statement, &catalog).into_iter();
    all.filter(|d| d.code == "every-partition")
        .map(|d| d.message)
        .collect()
}

#[test]
fn a_condition_on_the_key_leaves_few_partitions() {
    for all in [
        "select * from o where id = 5",
        "select * from o where u = 7 order by id limit 1",
        "select count(*) from o where u in (1, 2, 3)",
        "select o.u from n join o on o.id = n.o where n.d = 1",
        "update o set u = 1 where id = 5",
    ] {
        assert_eq!(
            found(RANGE, &MYSQL, all),
            ["`o` is looked up in each of its 3 partitions"],
            "{all}"
        );
    }
    assert_eq!(
        found(RANGE, &MYSQL, "select id from h where u = 7"),
        ["`h` is looked up in each of its 8 partitions"]
    );
    for few in [
        "select * from o where id = 5 and d = 5",
        "select * from o where u = 7 and d between 5 and 25",
        "select * from o where u = 7 and d + 1 > 5",
        "select o.u from n join o on o.id = n.o and o.d = n.d where n.d = 1",
        "select u from h where id = 5",
        "select id from n where d = 5",
    ] {
        assert!(found(RANGE, &MYSQL, few).is_empty(), "{few}");
    }
}

#[test]
fn a_full_read_is_reported_as_such() {
    for full in [
        "select * from o",
        "select id from o where u + 1 = 4",
        "select count(*) from o",
    ] {
        assert!(found(RANGE, &MYSQL, full).is_empty(), "{full}");
    }
}

#[test]
fn partitions_of_migrations_are_counted() {
    let sql =
        "create table o (id int, d date, u int) partition by range (d); create index i on o (u);
        create table o1 partition of o for values from ('2025-01-01') to ('2026-01-01');
        create table o2 partition of o for values from ('2026-01-01') to ('2027-01-01');";
    let mut replay = Replay::new(&POSTGRESQL).unwrap();
    replay.read(sql).unwrap();
    let query = "select id from o where u = 1";
    assert_eq!(
        found(&replay.script().unwrap(), &POSTGRESQL, query),
        ["`o` is looked up in each of its 2 partitions"]
    );
}
