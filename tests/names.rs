//! Names that mean something else than they seem to: USING, CTEs, aliases.

use weir::analyze::analyze;
use weir::catalog::Catalog;
use weir::diff::{Change, compare};
use weir::lower::lower_script;

const SCHEMA: &str = "
create table users (id bigint primary key auto_increment, email varchar(100) null, order_id bigint, status int, unique key uk (email));
create table orders (id bigint primary key auto_increment, user_id bigint not null, status int not null default 0, made datetime, key ku (user_id));
create table en (id int primary key auto_increment, kind enum('a','b') not null, n int default 0);
create table req (id int primary key auto_increment, n int not null, m int default 0);
create table copy3 (id int, a int, b int);
create table j1 (id int primary key, a int);
create table j2 (id int primary key, b int);";

fn codes(sql: &str) -> Vec<&'static str> {
    let catalog = Catalog::parse(SCHEMA).unwrap();
    let statements = lower_script(sql, "q.sql", &catalog).unwrap();
    analyze(&statements[0], &catalog)
        .iter()
        .map(|d| d.code)
        .collect()
}

fn diff(from: &str, to: &str, sql: &str) -> Change {
    assert!(SCHEMA.contains(from), "{from}");
    let before = Catalog::parse(SCHEMA).unwrap();
    let after = Catalog::parse(&SCHEMA.replacen(from, to, 1)).unwrap();
    let old = lower_script(sql, "q.sql", &before).unwrap();
    let new = lower_script(sql, "q.sql", &after).unwrap();
    compare((&old[0], &before), (&new[0], &after), &Default::default())
}

fn worse(from: &str, to: &str, sql: &str) -> Vec<&'static str> {
    diff(from, to, sql).worse.iter().map(|d| d.code).collect()
}

const KU: &str = ", key ku (user_id)";

#[test]
fn using_sees_the_names_of_a_derived_table() {
    assert!(codes("select distinct u.id from users u join (select id oid, user_id id from orders) t using (id)").is_empty());
    let sql =
        "select u.id from users u join (select user_id id from orders) t using (id) where u.id = 1";
    assert_eq!(worse(KU, "", sql), ["full-scan"]);
    let sql = "select t.x from users u join (select a.id, b.id x from j1 a join j2 b on a.id = b.id) t using (id) where u.id = 1";
    assert!(codes(sql).is_empty());
}

#[test]
fn using_shows_a_column_once() {
    assert!(codes("insert into copy3 select * from j1 join j2 using (id)").is_empty());
    assert!(
        codes("select id from j1 join j2 using (id) join users using (id) where id = 1").is_empty()
    );
}

#[test]
fn a_cte_used_twice_is_not_judged_by_one_use() {
    let sql = "with t as (select u.id, o.status from users u left join orders o on o.user_id = u.id) select t.id from t where t.status = 1";
    assert!(codes(sql).contains(&"outer-join-nullified"));
    assert!(
        !codes(&format!("{sql} union all select t.id from t")).contains(&"outer-join-nullified")
    );
    let sql = "with t as (select distinct email from users) select email from t where email > ''";
    assert!(codes(sql).contains(&"redundant-aggregate"));
    assert!(
        !codes(&format!("{sql} union all select email from t")).contains(&"redundant-aggregate")
    );
}

#[test]
fn values_determined_through_a_derived_table() {
    for sql in [
        "select u.id, t.status, count(*) from users u left join (select * from orders where status = 1) t on t.id = u.order_id group by u.id",
        "select u.id, t.made, count(*) from users u left join (select * from orders where id = 5) t on t.user_id = u.id group by u.id",
        "select t.user_id, u.email from (select user_id, count(*) n from orders group by user_id) t join users u on u.id = t.user_id group by t.user_id",
    ] {
        assert!(!codes(sql).contains(&"arbitrary-value"), "{sql}");
    }
}

#[test]
fn inserts_that_mysql_accepts() {
    for sql in [
        "insert into en (n) values (1)",
        "insert ignore into req (m) values (1)",
        "insert into req (id, n) values (default, 1)",
        "update req set m = default where id = 1",
        "insert into req (id, n) values (1, 2) as new on duplicate key update m = new.n",
        "insert into req (id, n) values (1, 2) as new (a, b) on duplicate key update m = b",
        "insert into req (n) select 1 from dual where not exists (select 1 from req where id = 1)",
        "insert into req (n) select id from users where id = 1 on duplicate key update m = users.status",
    ] {
        assert!(codes(sql).is_empty(), "{sql}: {:?}", codes(sql));
    }
    assert!(
        worse(
            "n int default 0)",
            "n int default 0, k enum('x') not null)",
            "insert into en (n) values (1)"
        )
        .is_empty()
    );
}

#[test]
fn schema_changes_that_break_inserts() {
    let sql = "insert into req (n) select id from users on duplicate key update m = m + 1";
    assert!(worse(", m int default 0", "", sql).contains(&"not-understood"));
    let generated = "m int generated always as (n + 1)";
    let sql = "insert into req (n, m) values (1, 2)";
    let change = diff("m int default 0", generated, sql);
    assert_eq!(change.worse[0].code, "generated-column");
    assert_eq!(change.schema, ["column req.m is now generated"]);
    assert!(
        worse(
            "m int default 0",
            generated,
            "insert into req (n, m) values (1, default)"
        )
        .is_empty()
    );
    assert_eq!(
        worse(
            "m int default 0",
            generated,
            "update req set m = 1 where id = 1"
        ),
        ["generated-column"]
    );
    let before = "n int not null, m int default 0";
    let sql = "insert into req () values ()";
    assert_eq!(codes(sql), ["missing-value"]);
    assert_eq!(
        worse(before, "n int not null, m int not null", sql),
        ["missing-value"]
    );
}

#[test]
fn a_cte_does_not_see_the_query_that_uses_it() {
    let sql = "with c as (select id from orders where status = 1) select u.id from users u where u.id in (select c.id from c)";
    assert!(worse("status int not null default 0, ", "", sql).contains(&"not-understood"));
}

#[test]
fn conditions_in_on_are_pushed_down() {
    let sql = "select u.id, t.n from users u join (select user_id, count(*) n from orders group by user_id) t on t.user_id = u.id and t.user_id = 1";
    assert_eq!(worse(KU, "", sql), ["full-scan"]);
}

#[test]
fn a_cte_may_share_its_name_with_a_table() {
    let sql = "with orders as (select * from orders where user_id = 1) select id from orders";
    assert!(codes(sql).is_empty());
    assert_eq!(worse(KU, "", sql), ["full-scan"]);
    assert!(codes("with recent as (select id, 'recent' tag from orders where user_id = 1) select id from recent").is_empty());
}

#[test]
fn nesting_and_long_unions_stay_small() {
    let mut chain = String::from("with c0 as (select id a from users)");
    for i in 1..40 {
        chain += &format!(", c{i} as (select a + a a from c{})", i - 1);
    }
    let catalog = Catalog::parse(SCHEMA).unwrap();
    let sql = format!("{chain} select a from c39");
    let statement = &lower_script(&sql, "q.sql", &catalog).unwrap()[0];
    assert!(weir::print::statement(statement).len() < 200_000);
    let union = vec!["select id from users where id = 1"; 1000].join(" union all ");
    assert!(codes(&union).is_empty());
}

#[test]
fn the_database_in_front_of_a_name_does_not_matter() {
    let print = |sql: &str| {
        let catalog = weir::catalog::Catalog::default();
        let statements = weir::lower::lower_script(sql, "q.sql", &catalog).unwrap();
        statements[0].fingerprint.clone()
    };
    for (a, b) in [
        (
            "select `base`.`o`.`id` from `base`.`o` left join `base`.`u` as j on (`j`.`id`) = (`base`.`o`.`uid`)",
            "select `new`.`o`.`id` from `new`.`o` left join `new`.`u` as j on (`j`.`id`) = (`new`.`o`.`uid`)",
        ),
        (
            "insert into base.o (a) values (1)",
            "insert into o (a) values (2)",
        ),
        ("update base.o set a = 1", "update new.o set a = 1"),
        (
            "select x.a from base.o x, base.u y",
            "select x.a from new.o x, new.u y",
        ),
    ] {
        assert_eq!(print(a), print(b));
    }
    // An alias is not a database.
    let year = |t: &str| {
        print(&format!(
            "select 1 from o join u on o.id = u.id where extract(year from {t}.made) = 1"
        ))
    };
    assert_ne!(year("o"), year("u"));
    assert_ne!(
        print("select o.a from o join u"),
        print("select u.a from o join u")
    );
}
