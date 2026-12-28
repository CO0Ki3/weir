//! `scripts/fuzz.py` creates suggested indexes on MySQL to see whether they are used.

use weir::analyze::{Diagnostic, analyze};
use weir::catalog::Catalog;
use weir::ignore::Ignores;
use weir::lower::lower_script;
use weir::rules::Rules;
use weir::suggest::Suggester;

const SCHEMA: &str = "
create table users (id int not null primary key, email varchar(100) not null, bio text, active boolean not null);
create table orders (id int not null primary key, user_id int not null, status varchar(20) not null,
  total int not null, note varchar(2000), created_at timestamp not null);
create index idx_user on orders (user_id);";

/// mysqldump writes indexes inside of the table.
fn catalog(rules: &'static Rules) -> Catalog {
    let own = SCHEMA.replace("\ncreate index idx_user on orders (user_id);", "");
    let own = own.replace(
        "created_at timestamp not null",
        "created_at timestamp not null, key idx_user (user_id)",
    );
    Catalog::read(if rules.is_mysql() { &own } else { SCHEMA }, rules).unwrap()
}

fn all(database: &str, sql: &str, ignored: &str) -> Vec<Diagnostic> {
    let rules = Rules::named(database).unwrap();
    let catalog = catalog(rules);
    let statement = &lower_script(sql, "q.sql", &catalog).unwrap()[0];
    let mut found = analyze(statement, &catalog);
    Ignores::read(ignored, rules)
        .unwrap()
        .mark(statement, &mut found);
    Suggester::new(&catalog).fill(statement, &mut found);
    found
}

fn on(database: &str, sql: &str) -> Vec<String> {
    let found = all(database, sql, "");
    assert!(!found.is_empty(), "no problem in {sql}");
    let mut texts: Vec<String> = found
        .into_iter()
        .filter_map(|d| d.suggestion)
        .map(|s| {
            format!(
                "{} ({}) {}",
                s.table,
                s.columns.join(", "),
                s.replaces.join(" ")
            )
            .trim()
            .to_string()
        })
        .collect();
    texts.dedup();
    texts
}

fn suggested(sql: &str) -> Vec<String> {
    on("mysql", sql)
}

#[test]
fn values_come_before_a_range() {
    assert_eq!(
        suggested("select id from orders where status = 'x'"),
        ["orders (status)"]
    );
    assert_eq!(
        suggested("select id from orders where total > 5 and status = 'x' and created_at < now()"),
        ["orders (status, total)"]
    );
    assert_eq!(
        suggested("select id from orders where status in ('x', 'y') and total = 1"),
        ["orders (total, status)"]
    );
}

#[test]
fn a_sort_comes_after_the_values() {
    let sql = "select id from orders where user_id = 1 order by created_at desc limit 5";
    for database in [
        "mysql",
        "mariadb",
        "postgresql",
        "sqlserver",
        "sqlite",
        "oracle",
    ] {
        assert_eq!(
            on(database, sql),
            ["orders (user_id, created_at) idx_user"],
            "{database}"
        );
    }
    // An index cannot be read in both directions at once.
    assert_eq!(
        suggested("select id from orders order by created_at desc, total limit 5"),
        ["orders (created_at desc, total)"]
    );
}

#[test]
fn joins_and_subqueries() {
    assert_eq!(
        suggested("select u.id from users u join orders o on o.total = u.id where u.id = 1"),
        ["orders (total)"]
    );
    assert_eq!(
        suggested(
            "select u.id, (select max(o.note) from orders o where o.total = u.id) from users u where u.id = 1"
        ),
        ["orders (total)"]
    );
}

#[test]
fn nothing_where_it_would_not_help() {
    for sql in [
        // A pattern could be checked on every row, in the order of the index.
        "select id from orders where note like '%x%' order by created_at limit 5",
        "select id from orders where user_id in (1, 2) order by created_at limit 5",
        // The keys are in two tables.
        "select o.id from orders o join users u on u.id = o.user_id order by u.email, o.total limit 5",
        // Too long, no plain index at all, and half of the rows.
        "select id from orders where note = 'x'",
        "select id from users where bio = 'x'",
        "select id from users where active = true",
        // Nearly every row.
        "select id from orders where status <> 'x'",
        "select id from orders where note is not null",
    ] {
        assert_eq!(suggested(sql), [""; 0], "{sql}");
    }
}

#[test]
fn ignored_problems_need_none() {
    let ignored = "[[ignore]]\ntables = ['orders']\nproblems = ['full-scan']\nreason = 'small'";
    let found = all("mysql", "select id from orders where status = 'x'", ignored);
    assert!(
        found
            .iter()
            .all(|d| d.ignored.is_some() && d.suggestion.is_none())
    );
}

/// Suggestions for one query say nothing about the next.
#[test]
fn the_schema_stays_as_it_is() {
    let rules = Rules::named("mysql").unwrap();
    let catalog = catalog(rules);
    let mut suggester = Suggester::new(&catalog);
    let sql = "select id from orders where status = 'x'; select id from orders where status = 'x' and total = 1";
    for (statement, columns) in lower_script(sql, "q.sql", &catalog)
        .unwrap()
        .iter()
        .zip([1, 2])
    {
        let mut found = analyze(statement, &catalog);
        suggester.fill(statement, &mut found);
        assert_eq!(found[0].suggestion.as_ref().unwrap().columns.len(), columns);
    }
}
