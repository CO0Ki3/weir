use weir::catalog::Catalog;
use weir::collect::collect;
use weir::diff::{Match, find};
use weir::mysql::lower_script;

const LOG: &str = "/usr/sbin/mysqld, Version: 8.4.13 (MySQL Community Server - GPL). started with:
Tcp port: 3306  Unix socket: /var/run/mysqld/mysqld.sock
Time                 Id Command    Argument
2026-12-28T01:00:00.000001Z\t   10 Connect\troot@localhost on shop using TCP/IP
2026-12-28T01:00:00.000002Z\t   10 Query\tSELECT @@session.transaction_isolation
2026-12-28T01:00:00.000003Z\t   10 Query\tselect id from orders
where user_id = 1
2026-12-28T01:00:00.000004Z\t   10 Query\tselect id from orders where user_id = 27
2026-12-28T01:00:00.000005Z\t   10 Prepare\tselect id from users where email = ?
2026-12-28T01:00:00.000006Z\t   10 Execute\tselect id from users where email = 'a;b'
2026-12-28T01:00:00.000007Z\t   10 Query\tselect * from DATABASECHANGELOG where ID = 'x'
2026-12-28T01:00:00.000008Z\t   10 Query\tselect table_name from information_schema.tables
2026-12-28T01:00:00.000009Z\t   10 Query\tinsert into users values (1, 'a')
2026-12-28T01:00:00.000010Z\t   10 Quit\t
";

#[test]
fn keeps_each_application_query_once() {
    let found = collect(&[LOG.to_string()]);
    assert_eq!(
        found.queries,
        [
            "insert into users values (1, 'a')",
            "select id from orders\nwhere user_id = 1",
            "select id from users where email = 'a;b'",
        ]
    );
    assert_eq!(found.unreadable, 0);
}

fn same(a: &str, b: &str) -> bool {
    let lower = |sql| lower_script(sql, "q.sql", &Catalog::default()).unwrap();
    lower(a)[0].fingerprint == lower(b)[0].fingerprint
}

#[test]
fn values_do_not_matter() {
    assert!(same(
        "select a from t where b = 1",
        "SELECT `a`  FROM t WHERE b = ?"
    ));
    assert!(same(
        "select a from t where b in (1)",
        "select a from t where b in (1, 2, 3)"
    ));
    assert!(same(
        "select a from t limit 10",
        "select a from t /* x */ limit 20"
    ));
}

#[test]
fn what_changes_the_plan_does() {
    assert!(!same(
        "select a from t where b like 'x%'",
        "select a from t where b like '%x'"
    ));
    assert!(!same(
        "select a, b from t order by 1",
        "select a, b from t order by 2"
    ));
    assert!(!same("select f(1) from t", "select f(1, 2) from t"));
    assert!(!same(
        "select a from t",
        "select /*+ JOIN_PREFIX(t) */ a from t"
    ));
}

#[test]
fn queries_are_matched_by_text_and_then_by_name() {
    let lower = |sql| lower_script(sql, "q.sql", &Catalog::default()).unwrap();
    let old = lower("select a from t where b = 1; -- name: recent\nselect a from t;");
    let new =
        lower("select a from t where b = 2; -- name: recent\nselect a, b from t; select c from t;");
    assert!(matches!(find(&new[0], &old), Match::Same(o) if o.loc.line == 1));
    assert!(matches!(find(&new[1], &old), Match::Renewed(o) if o.loc.line == 2));
    assert!(matches!(find(&new[2], &old), Match::Added));
}
