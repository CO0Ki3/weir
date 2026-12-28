use weir::catalog::Catalog;
use weir::diff::{Change, compare};
use weir::mysql::lower_script;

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
    compare((&old[0], &before), (&new[0], &after))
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
