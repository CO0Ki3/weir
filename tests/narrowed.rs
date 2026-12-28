//! What matters only while a table is read in full.

use weir::analyze::{Severity, analyze};
use weir::catalog::Catalog;
use weir::lower::lower_script;
use weir::rules::Rules;

const SHOP: &str = "
create table users (id int not null primary key, email varchar(100) not null, nickname varchar(50), blocked tinyint);
create table orders (id int not null primary key, user_id int not null, status varchar(20) not null, memo varchar(200),
  created_at datetime not null, shipped_at datetime, key idx_user_created (user_id, created_at), key idx_created (created_at));
";

fn found(sql: &str) -> Vec<(&'static str, bool)> {
    let catalog = Catalog::read(SHOP, Rules::named("mysql").unwrap()).unwrap();
    let statements = lower_script(sql, "q.sql", &catalog).unwrap();
    let found = analyze(&statements[0], &catalog);
    found
        .iter()
        .map(|d| (d.code, d.severity == Severity::Warning))
        .collect()
}

#[test]
fn conditions_after_an_index_lookup() {
    for (condition, code) in [
        ("(status = 'PAID' or memo is null)", "or-across-columns"),
        ("ifnull(status, '') = 'PAID'", "wrapped-column"),
        ("memo like '%gift%'", "unindexable-pattern"),
    ] {
        // Few rows are left to check once the user is known.
        let narrowed = found(&format!(
            "select id from orders where user_id = 7 and {condition}"
        ));
        assert_eq!(narrowed, [(code, false)], "{condition}");
        let alone = found(&format!("select id from orders where {condition}"));
        assert!(
            alone.contains(&(code, true)) && alone.contains(&("full-scan", true)),
            "{alone:?}"
        );
    }
    // The same index could narrow it further.
    let sql = "select id from orders where user_id = 7 and date(created_at) = '2026-01-01'";
    assert_eq!(found(sql), [("wrapped-column", true)]);
    // Another table being read in full says nothing about this one.
    let sql = "select o.id from users u left join orders o on o.user_id = u.id and (o.status = 'PAID' or o.memo is null) where u.blocked = 1";
    assert_eq!(
        found(sql),
        [("full-scan", true), ("or-across-columns", false)]
    );
}

#[test]
fn a_subquery_is_judged_by_its_own_tables() {
    let sql = "select id from users where blocked = 1 and exists (
        select 1 from orders where orders.user_id = 7 and (status = 'PAID' or memo is null))";
    let found = found(sql);
    assert!(
        found.contains(&("full-scan", true)) && found.contains(&("or-across-columns", false)),
        "{found:?}"
    );
}

#[test]
fn a_limit_on_one_row_is_no_problem() {
    assert!(found("select count(*) from orders where user_id = 7 limit 1").is_empty());
    assert!(found("select max(created_at) from orders limit 1").is_empty());
}

#[test]
fn a_sequence_in_a_dump_of_mysqldump() {
    let dump = "CREATE TABLE `order_no` (`value` bigint(21) NOT NULL) ENGINE=InnoDB SEQUENCE=1;
      CREATE TABLE `sequence` (`sequence` int NOT NULL, PRIMARY KEY (`sequence`)) ENGINE=InnoDB;";
    let catalog = Catalog::read(dump, Rules::named("mariadb").unwrap()).unwrap();
    let names: Vec<_> = catalog.tables().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["sequence"]);
}
