use weir::analyze::{Diagnostic, Severity, analyze};
use weir::catalog::Catalog;
use weir::{lower, print};

const SHOP: &str = "
CREATE TABLE users (
  id bigint NOT NULL PRIMARY KEY,
  email varchar(100) NOT NULL,
  nickname varchar(50) DEFAULT NULL,
  bio text,
  UNIQUE KEY uk_email (email),
  UNIQUE KEY uk_nickname (nickname),
  FULLTEXT KEY ft_bio (bio)
);
CREATE TABLE orders (
  id bigint NOT NULL PRIMARY KEY,
  user_id bigint NOT NULL,
  code varchar(20) NOT NULL,
  amount int NOT NULL,
  created_at datetime NOT NULL,
  KEY idx_user_created (user_id, created_at),
  UNIQUE KEY uk_code (code(8))
);";

fn run(schema: &str, sql: &str) -> Vec<Diagnostic> {
    let catalog = Catalog::parse(schema).unwrap();
    let statements = lower::lower_script(sql, "test.sql", &catalog).unwrap();
    assert_eq!(statements.len(), 1);
    analyze(&statements[0], &catalog)
}

fn codes(sql: &str) -> Vec<&'static str> {
    run(SHOP, sql).iter().map(|d| d.code).collect()
}

fn find<'a>(diagnostics: &'a [Diagnostic], code: &str) -> &'a Diagnostic {
    diagnostics
        .iter()
        .find(|d| d.code == code)
        .unwrap_or_else(|| panic!("no {code}"))
}

#[test]
fn removing_a_redundant_group_by_can_bound_the_limit() {
    let schema = "create table a (id int primary key, x int);
        create table b (id int primary key, a_id int not null);";
    let sql = "select a.id from a join b on b.a_id = a.id group by b.id order by a.id desc limit 5";
    let found = run(schema, sql);
    let limit = find(&found, "limit-not-bounding");
    assert!(
        limit.notes[1].contains("reading `a` first through PRIMARY"),
        "{limit}"
    );
    // Checked on MySQL 8.4: a second key from another table brings the sort back.
    let found = run(schema, &sql.replace("a.id desc", "a.id desc, b.id"));
    let limit = find(&found, "limit-not-bounding");
    assert!(
        limit.notes[1].contains("removing it is not enough"),
        "{limit}"
    );
}

#[test]
fn database_qualifier_is_accepted() {
    assert!(codes("select u.email from shop.users u where u.id = 1").is_empty());
}

#[test]
fn dropping_an_index_unbounds_the_limit() {
    let sql = "select id from orders where user_id = 1 order by created_at desc limit 20";
    assert!(codes(sql).is_empty());
    let schema = SHOP.replace("KEY idx_user_created (user_id, created_at),", "");
    assert_eq!(run(&schema, sql)[0].code, "limit-not-bounding");
}

#[test]
fn mixed_directions_need_a_matching_index() {
    let sql = "select id from orders order by user_id, created_at desc limit 5";
    assert_eq!(codes(sql), ["limit-not-bounding"]);
    let schema = SHOP.replace("(user_id, created_at)", "(user_id, created_at DESC)");
    assert!(run(&schema, sql).is_empty());
}

#[test]
fn group_by_unique_key_is_redundant() {
    let sql = "select u.id, max(u.email) from users u group by u.id";
    assert_eq!(codes(sql), ["redundant-aggregate"]);
    let sql =
        "select o.id, max(u.email) from orders o join users u on u.id = o.user_id group by o.id";
    assert_eq!(codes(sql), ["redundant-aggregate"]);
}

#[test]
fn group_by_is_kept_when_a_join_can_multiply_rows() {
    let sql =
        "select u.id, max(o.amount) from users u join orders o on o.user_id = u.id group by u.id";
    assert!(codes(sql).is_empty());
}

#[test]
fn nullable_unique_key_is_not_a_key() {
    let sql = "select nickname, count(*) from users group by nickname";
    assert!(codes(sql).is_empty());
    let sql = "select nickname, count(*) from users where nickname is not null group by nickname";
    assert_eq!(codes(sql), ["redundant-aggregate"]);
}

#[test]
fn prefix_unique_index_orders_nothing() {
    let sql = "select id from orders order by code limit 5";
    assert_eq!(codes(sql), ["limit-not-bounding"]);
}

#[test]
fn ungrouped_column_is_arbitrary() {
    let sql = "select user_id, amount, count(*) from orders group by user_id";
    assert_eq!(codes(sql), ["arbitrary-value"]);
}

#[test]
fn left_join_survives_an_is_null_test() {
    let sql = "select u.id from users u left join orders o on o.user_id = u.id where o.id is null";
    assert!(codes(sql).is_empty());
}

#[test]
fn patterns_that_no_index_can_narrow() {
    assert_eq!(
        codes("select id from users where email like '%kim'"),
        ["full-scan", "unindexable-pattern"]
    );
    assert!(codes("select id from users where email like 'kim%'").is_empty());
    let found = run(SHOP, "select id from users where bio regexp 'a+b'");
    let pattern = find(&found, "unindexable-pattern");
    assert!(
        pattern.notes.iter().any(|n| n.contains("FULLTEXT")),
        "{pattern}"
    );
    let sql = "select id from orders where date(created_at) = '2026-01-01'";
    assert_eq!(codes(sql), ["full-scan", "wrapped-column"]);
}

#[test]
fn or_on_one_column_is_fine() {
    assert!(codes("select id from orders where user_id = 1 or user_id = 2").is_empty());
}

#[test]
fn unsupported_input_is_reported() {
    for sql in [
        "truncate table users",
        "select row_number() over w from users",
        "select missing from users",
        "select id from nowhere",
        "select from where",
    ] {
        let found = run(SHOP, sql);
        assert!(
            found.iter().any(|d| d.severity == Severity::Unknown),
            "{sql}: {found:?}"
        );
    }
}

#[test]
fn a_broken_statement_does_not_hide_the_next_one() {
    let catalog = Catalog::parse(SHOP).unwrap();
    let sql = "selec 1;\n\nselect id from users;";
    let statements = lower::lower_script(sql, "test.sql", &catalog).unwrap();
    assert_eq!(statements.len(), 2);
    assert_eq!(statements[1].loc.line, 3);
    assert!(print::statement(&statements[1]).contains("scan @users"));
}

#[test]
fn schema_changes_are_refused_rather_than_ignored() {
    let error = Catalog::parse("create table a (id int);\nalter table a add b int;").unwrap_err();
    assert!(error.contains("line 2"), "{error}");
}

#[test]
fn full_scan_needs_a_leading_index_column() {
    assert_eq!(
        codes("select id from orders where amount = 3"),
        ["full-scan"]
    );
    assert_eq!(
        codes("select id from orders where created_at > '2026-01-01'"),
        ["full-scan"]
    );
    assert!(codes("select id from orders where user_id = 3 and amount = 3").is_empty());
}

#[test]
fn a_table_reached_through_a_join_is_not_a_full_scan() {
    let sql = "select o.id from users u join orders o on o.user_id = u.id where u.email = 'a'";
    assert!(codes(sql).is_empty());
    let sql = "select o.id from users u join orders o on o.amount = u.id where u.email = 'a'";
    assert_eq!(codes(sql), ["full-scan"]);
    // Something has to be read first, and nothing here says what.
    assert!(codes("select o.id from users u join orders o on o.user_id = u.id").is_empty());
}

#[test]
fn comparing_text_with_a_number_loses_the_index() {
    assert_eq!(
        codes("select id from users where email = 5"),
        ["full-scan", "converted-column"]
    );
    assert!(codes("select id from users where email = '5'").is_empty());
}

#[test]
fn distinct_stops_early_and_group_by_does_not() {
    assert!(codes("select distinct amount from orders limit 5").is_empty());
    assert_eq!(
        codes("select distinct amount from orders order by amount limit 5"),
        ["limit-not-bounding"]
    );
    assert_eq!(
        codes("select amount from orders group by amount limit 5"),
        ["limit-not-bounding"]
    );
}

#[test]
fn exists_can_look_up_the_outer_table() {
    // Checked on MySQL 8.4, MariaDB 11.4 and PostgreSQL 17.
    let exists = "exists (select 1 from users u where u.id = o.user_id and u.email = 'a')";
    assert!(
        codes(&format!(
            "select o.id from orders o where {exists} and o.amount = 1"
        ))
        .is_empty()
    );
    assert_eq!(
        codes(&format!(
            "select o.id from orders o where not {exists} and o.amount = 1"
        )),
        ["full-scan"]
    );
    let other = "exists (select 1 from users u where u.id = o.amount and u.email = 'a')";
    assert_eq!(
        codes(&format!("select o.id from orders o where {other}")),
        ["full-scan"]
    );
}

/// Seen on MySQL 8.4 and MariaDB 11.4: the index is read in the order of what
/// follows, but the column does not count as fixed where the query names it.
#[test]
fn is_null_keeps_the_order_of_an_index() {
    let schema =
        "create table o (id int not null primary key, d datetime, c int not null, key kd (d, c));";
    let blocked = |sql: &str| {
        let found = run(schema, sql);
        found.iter().any(|d| d.code == "limit-not-bounding")
    };
    assert!(!blocked(
        "select id from o where d is null order by c desc limit 5"
    ));
    assert!(!blocked(
        "select c, count(*) from o where d is null group by c limit 5"
    ));
    assert!(blocked(
        "select id from o where d is null order by c, d limit 5"
    ));
    assert!(blocked(
        "select id from o where d is not null order by c limit 5"
    ));
}
