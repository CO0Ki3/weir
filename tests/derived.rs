use weir::analyze::analyze;
use weir::catalog::Catalog;
use weir::diff::compare;
use weir::lower::lower_script;

const SCHEMA: &str = "
create table users (id bigint primary key, email varchar(100) not null, unique key uk (email));
create table orders (id bigint primary key, user_id bigint not null, status int not null, made datetime not null, key ku (user_id, made));";

fn codes(sql: &str) -> Vec<&'static str> {
    let catalog = Catalog::parse(SCHEMA).unwrap();
    let statements = lower_script(sql, "q.sql", &catalog).unwrap();
    analyze(&statements[0], &catalog)
        .iter()
        .map(|d| d.code)
        .collect()
}

#[test]
fn simple_derived_tables_are_merged() {
    // Conditions outside and indexes inside meet.
    assert!(
        codes("select t.id from (select id, user_id u from orders) t where t.u = 1").is_empty()
    );
    assert!(
        codes(
            "select t.id from (select * from orders) t where t.user_id = 1 order by t.made limit 5"
        )
        .is_empty()
    );
    assert_eq!(
        codes("select t.id from (select * from orders) t where t.status = 1"),
        ["full-scan"]
    );
}

#[test]
fn inside_of_a_derived_table_is_checked() {
    let sql = "select t.n from (select user_id, count(*) n from orders where status = 1 group by user_id) t";
    assert_eq!(codes(sql), ["full-scan"]);
}

#[test]
fn conditions_reach_into_groups_by_key_only() {
    let grouped = "(select user_id, max(status) s from orders where status > 0 group by user_id) t";
    assert!(codes(&format!("select t.s from {grouped} where t.user_id = 1")).is_empty());
    assert_eq!(
        codes(&format!("select t.s from {grouped} where t.s = 1")),
        ["full-scan"]
    );
}

#[test]
fn limit_waits_for_what_is_built_first() {
    let sql =
        "select t.user_id from (select user_id, count(*) n from orders group by user_id) t limit 5";
    assert_eq!(codes(sql), ["limit-not-bounding"]);
    let sql = "select t.id from (select id from orders order by id limit 5) t limit 3";
    assert!(codes(sql).is_empty());
    let sql = "select t.n from (select user_id, count(*) n from orders group by user_id) t order by t.n limit 5";
    assert_eq!(codes(sql), ["limit-not-bounding"]);
}

#[test]
fn unions() {
    let both =
        |op: &str| format!("select id from orders where user_id = 1 {op} select id from users");
    assert!(codes(&both("union")).is_empty());
    // Stops at five distinct rows, checked on MySQL 8.4.
    assert!(codes(&format!("{} limit 5", both("union"))).is_empty());
    let sql = format!("select t.id from ({}) t limit 5", both("union"));
    assert_eq!(codes(&sql), ["limit-not-bounding"]);
    assert!(codes(&format!("{} limit 5", both("union all"))).is_empty());
    assert_eq!(
        codes(&format!("{} order by id limit 5", both("union all"))),
        ["limit-not-bounding"]
    );
    assert_eq!(
        codes("select id from users union all select id from orders where status = 1"),
        ["full-scan"]
    );
    assert_eq!(
        codes(
            "select id from users where id in (select id from orders where status = 1 union select 5 from users)"
        ),
        ["full-scan"]
    );
}

#[test]
fn common_table_expressions() {
    let sql = "with recent as (select * from orders where user_id = 1) select r.id from recent r where r.made > '2026-01-01'";
    assert!(codes(sql).is_empty());
    let sql = "with a (x) as (select status from orders where status = 1), b as (select x from a) select x from b";
    assert_eq!(codes(sql), ["full-scan"]);
    let sql = "with recursive t as (select 1 n union all select n + 1 from t where n < 5) select n from t";
    assert!(!codes(sql).contains(&"not-understood"), "{:?}", codes(sql));
}

#[test]
fn columns_are_still_checked() {
    assert_eq!(
        codes("select t.nope from (select id from orders) t"),
        ["not-understood"]
    );
    assert_eq!(
        codes("select id from (select nope from orders) t").first(),
        Some(&"not-understood")
    );
    // The derived table does not see its neighbor, but LATERAL does.
    assert!(
        codes("select t.id from users u join (select u.id from orders) t on t.id = u.id")
            .contains(&"not-understood")
    );
    let sql = "select t.id from users u join lateral (select o.id from orders o where o.user_id = u.id order by o.made desc limit 1) t where u.id = 1";
    assert!(codes(sql).is_empty(), "{:?}", codes(sql));
}

#[test]
fn diff_reaches_into_derived_tables() {
    let before = Catalog::parse(SCHEMA).unwrap();
    let after = Catalog::parse(&SCHEMA.replace(", key ku (user_id, made)", "")).unwrap();
    let sql = "select t.n from (select count(*) n from orders where user_id = 1) t union select 1 from users";
    let old = lower_script(sql, "q.sql", &before).unwrap();
    let new = lower_script(sql, "q.sql", &after).unwrap();
    let change = compare((&old[0], &before), (&new[0], &after), &Default::default());
    assert_eq!(
        change.worse.iter().map(|d| d.code).collect::<Vec<_>>(),
        ["full-scan"]
    );
}
