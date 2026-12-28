use weir::catalog::Catalog;
use weir::diff::{Change, compare};
use weir::lower::lower_script;

const SCHEMA: &str = "
CREATE TABLE users (id bigint NOT NULL PRIMARY KEY, email varchar(100) NOT NULL, UNIQUE KEY uk_email (email));
CREATE TABLE orders (
  id bigint NOT NULL PRIMARY KEY,
  user_id bigint NOT NULL,
  status varchar(10) NOT NULL,
  created_at datetime NOT NULL,
  KEY idx_user_created (user_id, created_at),
  KEY idx_status (status)
);";

/// Compares one query across SCHEMA and SCHEMA with `from` replaced by `to`.
fn diff(from: &str, to: &str, sql: &str) -> Change {
    assert!(SCHEMA.contains(from));
    let (before, after) = (Catalog::parse(SCHEMA).unwrap(), {
        Catalog::parse(&SCHEMA.replace(from, to)).unwrap()
    });
    let old = lower_script(sql, "q.sql", &before).unwrap();
    let new = lower_script(sql, "q.sql", &after).unwrap();
    compare((&old[0], &before), (&new[0], &after), &Default::default())
}

fn codes(change: &Change) -> Vec<&str> {
    change.worse.iter().map(|d| d.code).collect()
}

const INDEX: &str = "KEY idx_user_created (user_id, created_at),";

#[test]
fn same_schema_changes_nothing() {
    let change = diff(
        "",
        "",
        "select id from orders where created_at > '2026-01-01'",
    );
    assert!(change.worse.is_empty() && change.better.is_empty() && change.schema.is_empty());
}

#[test]
fn dropped_index_turns_a_lookup_into_a_full_scan() {
    let change = diff(INDEX, "", "select id from orders where user_id = 1");
    assert_eq!(codes(&change), ["full-scan"]);
    assert_eq!(
        change.schema,
        ["index orders.idx_user_created (user_id, created_at) was dropped"]
    );
}

#[test]
fn dropped_index_unbounds_a_limit() {
    let sql = "select id from orders where user_id = 1 order by created_at desc limit 20";
    let change = diff("(user_id, created_at)", "(user_id)", sql);
    assert_eq!(codes(&change), ["limit-not-bounding"]);
}

#[test]
fn shortened_index_narrows_less() {
    let sql = "select id from orders where user_id = 1 and created_at > '2026-01-01'";
    let change = diff("(user_id, created_at)", "(user_id)", sql);
    assert_eq!(codes(&change), ["index-lost"]);
    assert_eq!(change.worse[0].notes, ["what is left: (user_id)"]);
}

#[test]
fn losing_an_index_the_query_never_uses_is_fine() {
    assert!(
        diff(INDEX, "", "select id from orders where status = 'x'")
            .worse
            .is_empty()
    );
    let sql = "select id from orders where id = 1 and user_id = 2";
    assert!(diff(INDEX, "", sql).worse.is_empty());
}

#[test]
fn diff_covers_subqueries() {
    let sql = "select id from users u where exists (select 1 from orders o where o.user_id = u.id)";
    assert_eq!(codes(&diff(INDEX, "", sql)), ["full-scan"]);
}

#[test]
fn renamed_index_is_no_change() {
    let change = diff(
        "idx_user_created",
        "ix_new",
        "select id from orders where user_id = 1",
    );
    assert!(change.worse.is_empty() && change.schema.is_empty());
}

#[test]
fn dropped_column_that_is_still_read() {
    let from = "status varchar(10) NOT NULL,\n  created_at datetime NOT NULL,\n  KEY idx_user_created (user_id, created_at),\n  KEY idx_status (status)";
    let to = "created_at datetime NOT NULL,\n  KEY idx_user_created (user_id, created_at)";
    let change = diff(from, to, "select status from orders where id = 1");
    assert_eq!(codes(&change), ["not-understood"]);
    assert!(
        diff(from, to, "select id from orders where id = 1")
            .worse
            .is_empty()
    );
}

#[test]
fn losing_a_unique_key_matters_even_if_the_column_stays_indexed() {
    let sql = "select id from users where email = 'a'";
    let change = diff("UNIQUE KEY uk_email", "KEY uk_email", sql);
    assert_eq!(codes(&change), ["index-lost"]);
}

#[test]
fn added_index_is_an_improvement() {
    let sql = "select id from orders where created_at > '2026-01-01'";
    let change = diff(INDEX, "KEY k (created_at),", sql);
    assert!(change.worse.is_empty());
    assert_eq!(change.better[0].code, "full-scan");
}

/// Compares one query across two whole schemas.
fn across(before: &str, after: &str, sql: &str) -> Change {
    let (before, after) = (
        Catalog::parse(before).unwrap(),
        Catalog::parse(after).unwrap(),
    );
    let old = lower_script(sql, "q.sql", &before).unwrap();
    let new = lower_script(sql, "q.sql", &after).unwrap();
    compare((&old[0], &before), (&new[0], &after), &Default::default())
}

/// `users` and `orders` with extra index definitions, each led by a comma.
fn shop(users: &str, orders: &str) -> String {
    format!(
        "create table users(id bigint not null primary key, email varchar(100) not null, v int not null{users});
         create table orders(id bigint not null primary key, user_id bigint not null, status varchar(10) not null, created_at datetime not null, kind int not null{orders});"
    )
}

#[test]
fn losing_the_way_into_a_join() {
    let orders = ", key k(user_id), key st(status)";
    let change = across(
        &shop(", unique key e(email)", orders),
        &shop("", orders),
        "select o.id from users u join orders o on o.user_id=u.id where u.email='x' and o.status='paid'",
    );
    assert_eq!(codes(&change), ["index-lost"]);
    assert!(change.worse[0].message.contains("`u`"), "{change:?}");
}

#[test]
fn latest_row_per_parent() {
    let (good, bad) = (
        shop("", ", key k(user_id, created_at)"),
        shop("", ", key k(user_id)"),
    );
    let sql = "select u.id, (select o.id from orders o where o.user_id=u.id order by o.created_at desc limit 1) a from users u where u.id=5";
    assert_eq!(codes(&across(&good, &bad, sql)), ["limit-not-bounding"]);
    assert!(across(&bad, &good, sql).worse.is_empty());
}

#[test]
fn second_unbounded_subquery_is_not_hidden_by_the_first() {
    let sql = "select (select o.id from orders o where o.user_id=u.id order by o.created_at limit 1) a,
        (select p.id from orders p where p.user_id=u.id order by p.kind limit 1) b from users u where u.id=5";
    let change = across(
        &shop("", ", key k(user_id, created_at)"),
        &shop("", ", key k(user_id)"),
        sql,
    );
    assert_eq!(codes(&change), ["limit-not-bounding"]);
}

#[test]
fn hinted_index_was_renamed() {
    let change = across(
        &shop("", ", key idx_user(user_id)"),
        &shop("", ", key ix_new(user_id)"),
        "select id from orders force index (idx_user) where user_id=1",
    );
    assert_eq!(codes(&change), ["missing-index"]);
}

#[test]
fn column_read_only_by_group_concat_order_was_dropped() {
    let before = shop("", ", key k(user_id)");
    let change = across(
        &before,
        &before.replace("created_at datetime not null, ", ""),
        "select user_id, group_concat(id order by created_at) from orders where user_id=1 group by user_id",
    );
    assert_eq!(codes(&change), ["not-understood"]);
}

#[test]
fn collations_that_no_longer_match() {
    let schema = |x: &str, y: &str| {
        format!(
            "create table x(id int primary key, code varchar(20) {x} not null, key c(code));
             create table y(id int primary key, code varchar(20) {y} not null, key c(code));"
        )
    };
    let sql = "select y.id from x join y on x.code=y.code where x.id=1";
    let same = schema("", "");
    let change = across(&same, &schema("collate utf8mb4_general_ci", ""), sql);
    assert_eq!(codes(&change), ["full-scan"]);
    let old = schema("character set utf8mb3", "character set utf8mb3");
    let change = across(
        &old,
        &schema("character set utf8mb4", "character set utf8mb3"),
        sql,
    );
    assert_eq!(codes(&change), ["full-scan"]);
    // Only the utf8mb3 side is converted, so the index on the other one stays.
    let change = across(
        &old,
        &schema("character set utf8mb3", "character set utf8mb4"),
        sql,
    );
    assert!(change.worse.is_empty(), "{change:?}");
}

#[test]
fn text_search_on_a_column_that_became_a_number() {
    let before = "create table d(id int primary key, no varchar(20) not null, key n(no))";
    let after = before.replace("varchar(20)", "bigint");
    let change = across(before, &after, "select id from d where no like '2024%'");
    assert_eq!(codes(&change), ["full-scan"]);
}

#[test]
fn prefix_and_expression_indexes_can_be_used() {
    let schema =
        |key: &str| format!("create table f(id int primary key, email varchar(100) not null{key})");
    let none = schema("");
    let sql = "select id from f where email='x'";
    assert_eq!(
        codes(&across(&schema(", key e(email(20))"), &none, sql)),
        ["full-scan"]
    );
    let change = across(
        &schema(", key e(email)"),
        &schema(", key e(email(20))"),
        sql,
    );
    assert!(change.worse.is_empty(), "{change:?}");
    assert_eq!(change.schema[0], "index f.e (email) was dropped");
    let sql = "select id from f where lower(email)='x'";
    let change = across(&schema(", key e((lower(email)))"), &none, sql);
    assert_eq!(codes(&change), ["full-scan", "wrapped-column"]);
}

#[test]
fn lost_index_is_shown_next_to_an_old_full_scan() {
    let change = across(
        &shop("", ", key k(user_id, kind)"),
        &shop("", ", key k(user_id)"),
        "select o.id from users u join orders o on o.user_id=u.id where u.v=1 and o.kind=3",
    );
    assert_eq!(codes(&change), ["index-lost"]);
}

#[test]
fn adding_an_index_is_never_worse() {
    let bare = shop("", "");
    let sql = "select o.id from users u join orders o on o.user_id=u.id where u.v=1";
    assert!(
        across(&bare, &shop("", ", key k(user_id)"), sql)
            .worse
            .is_empty()
    );
    let sql = "select distinct email from users";
    assert!(
        across(&bare, &shop(", unique key e(email)", ""), sql)
            .worse
            .is_empty()
    );
}

#[test]
fn primary_key_suffix_is_implied() {
    let change = across(
        &shop("", ", key k(user_id, id)"),
        &shop("", ", key k(user_id)"),
        "select id from orders where user_id=1 and id>100",
    );
    assert!(change.worse.is_empty(), "{change:?}");
}

#[test]
fn subquery_repeated_by_an_alias_is_reported_once() {
    let change = across(
        &shop("", ", key k(user_id, kind)"),
        &shop("", ", key k(user_id)"),
        "select (select max(o.id) from orders o where o.user_id=u.id and o.kind=1) a from users u where u.id=5 order by a",
    );
    assert_eq!(codes(&change), ["index-lost"]);
}
