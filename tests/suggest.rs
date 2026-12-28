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

// The rest are cases that a review found, most of them by timing them on a server.

/// Suggestions of a query on tables of its own.
fn over(database: &str, schema: &str, sql: &str) -> Vec<String> {
    let catalog = Catalog::read(schema, Rules::named(database).unwrap()).unwrap();
    let statement = &lower_script(sql, "q.sql", &catalog).unwrap()[0];
    let mut found = analyze(statement, &catalog);
    assert!(!found.is_empty(), "no problem in {sql}");
    Suggester::new(&catalog).fill(statement, &mut found);
    let text = |s: weir::suggest::Suggestion| {
        let old = if s.replaces.is_empty() {
            String::new()
        } else {
            format!(" for {}", s.replaces.join(" "))
        };
        format!("{} ({}){old}", s.table, s.columns.join(", "))
    };
    let mut texts: Vec<String> = found
        .into_iter()
        .filter_map(|d| d.suggestion)
        .map(text)
        .collect();
    texts.sort();
    texts.dedup();
    texts
}

const SHOP: &str = "
create table users (id int not null primary key, city varchar(50) not null, email varchar(100) not null, deleted_at datetime,
  created_at datetime not null, unique key uq_email (email));
create table orders (id int not null primary key, user_id int not null, status varchar(20) not null, total int not null,
  deleted_at datetime, created_at datetime not null);
create table payments (id int not null primary key, order_id int not null, kind varchar(20) not null, key idx_order (order_id));";

fn shop(sql: &str) -> Vec<String> {
    over("mysql", SHOP, sql)
}

/// `orders (status)` alone would be read again for every user.
#[test]
fn what_a_join_compares_comes_first() {
    assert_eq!(
        shop(
            "select u.id, o.id from users u left join orders o on o.user_id = u.id and o.status = 'open' where u.city = 'x'"
        ),
        ["orders (user_id, status)", "users (city)"]
    );
    assert_eq!(
        shop(
            "select u.id, o.id from users u join orders o on o.user_id = u.id where u.email = 'x' and o.status = 'paid'"
        ),
        ["orders (user_id, status)"]
    );
    assert_eq!(
        shop(
            "select u.id, o.id from users u join orders o on o.user_id = u.id where u.email = 'x' and o.created_at > now()"
        ),
        ["orders (user_id, created_at)"]
    );
    // Here it is the other way round: orders are read first.
    assert_eq!(
        shop(
            "select u.id, o.id from users u join orders o on o.user_id = u.id where o.status = 'paid'"
        ),
        ["orders (status)"]
    );
}

#[test]
fn no_order_with_conditions_left() {
    for sql in [
        "select o.id from orders o left join payments p on p.order_id = o.id where p.id is null order by o.created_at limit 20",
        "select o.id from orders o where not exists (select 1 from payments p where p.order_id = o.id) order by o.created_at limit 20",
        "select o.id from orders o where o.total > 5 order by o.created_at, o.total limit 20",
    ] {
        assert!(
            shop(sql).iter().all(|s| !s.contains("created_at")),
            "{sql}: {:?}",
            shop(sql)
        );
    }
    // The type of a payment only decides what is joined.
    assert_eq!(
        shop(
            "select o.id from orders o left join payments p on p.order_id = o.id and p.kind = 'x' order by o.created_at limit 20"
        ),
        ["orders (created_at)"]
    );
    let dates = "select id from orders where user_id = 1 and date(created_at) = '2026-01-01' order by created_at limit 5";
    assert_eq!(
        shop(dates)
            .iter()
            .filter(|s| s.contains("created_at"))
            .count(),
        0,
        "{:?}",
        shop(dates)
    );
}

#[test]
fn a_range_on_the_sorted_column() {
    let page = "select id from orders where user_id = 1 and created_at < now() order by created_at desc limit 20";
    assert_eq!(shop(page), ["orders (user_id, created_at)"]);
}

#[test]
fn hinted_and_differently_sorted_indexes_stay() {
    let schema = "create table orders (id int not null primary key, user_id int not null, created_at datetime not null, key idx_user (user_id));";
    let sql = "select id from orders force index (idx_user) where user_id = 5 order by created_at desc limit 20";
    assert_eq!(over("mysql", schema, sql), [""; 0]);
    let schema = "create table t (id int primary key, p int, q int); create index hq on t (p desc nulls last);";
    let found = over(
        "postgresql",
        schema,
        "select id from t order by p desc, q limit 20",
    );
    assert!(found.iter().all(|s| !s.contains(" for ")), "{found:?}");
}

#[test]
fn one_condition_without_an_index_does_not_stop_the_others() {
    for condition in [
        "date(created_at) = '2026-01-01'",
        "lower(status) = 'x'",
        "note = 'x'",
    ] {
        let schema = "create table orders (id int not null primary key, user_id int not null, status varchar(20) not null, note text, created_at datetime not null);";
        let sql = format!("select id from orders where user_id = 5 and {condition}");
        assert_eq!(
            over("mysql", schema, &sql),
            ["orders (user_id)"],
            "{condition}"
        );
    }
}

#[test]
fn types() {
    let table = |t: &str| {
        format!(
            "create table orders (id int not null primary key, user_id int not null, a {t}, b {t});"
        )
    };
    let both = "select id from orders where a = 'x' and b = 'y'";
    for database in ["postgresql", "sqlite"] {
        assert_eq!(
            over(database, &table("text"), both),
            ["orders (a, b)"],
            "{database}"
        );
    }
    assert_eq!(
        over("mysql", &table("varchar(255)"), both),
        ["orders (a, b)"]
    );
    // The second does not fit any more.
    assert_eq!(over("mysql", &table("varchar(500)"), both), ["orders (a)"]);
    assert_eq!(over("mysql", &table("varchar(1000)"), both), [""; 0]);
    let mixed = "select id from orders where user_id = 1 and a = 'paid'";
    assert_eq!(
        over("mysql", &table("enum('text','charged','paid')"), mixed),
        ["orders (user_id, a)"]
    );
}

#[test]
fn soft_deletes() {
    assert_eq!(
        shop(
            "select id from orders where user_id = 5 and deleted_at is null order by created_at desc limit 20"
        ),
        ["orders (user_id, deleted_at, created_at)"]
    );
    assert_eq!(
        shop("select id from users where deleted_at is null order by created_at desc limit 20"),
        ["users (deleted_at, created_at)"]
    );
}

#[test]
fn a_joined_table_with_a_single_row() {
    for condition in ["u.id = 5", "u.email = 'x'"] {
        let sql = format!(
            "select o.id, u.city from orders o join users u on u.id = o.user_id where {condition} order by o.created_at desc limit 20"
        );
        assert_eq!(shop(&sql), ["orders (user_id, created_at)"], "{condition}");
    }
}

#[test]
fn what_a_subquery_finds_comes_last() {
    let schema = "create table products (id int not null primary key, sku varchar(20) not null, price int not null);
        create table items (id int not null primary key, sku varchar(20) not null);";
    let sql = "select p.id from products p where p.price < 10 and exists (select 1 from items i where i.sku = p.sku)";
    assert_eq!(
        over("mysql", schema, sql),
        ["items (sku)", "products (price)"]
    );
}

/// MyBatis mappers are full of these.
#[test]
fn patterns_put_together() {
    for (database, pattern) in [
        ("mysql", "concat('%', ?, '%')"),
        ("mysql", "concat(concat('%', ?), '%')"),
        ("mysql", "'%x'"),
        ("mysql", "?"),
        ("postgresql", "'%' || $1 || '%'"),
        ("sqlserver", "'%' + @p1 + '%'"),
        ("sqlserver", "N'%' + @p1"),
        ("sqlserver", "N'%x%'"),
        ("sqlserver", "concat('', N'%', @p1)"),
        ("sqlite", "'%' || ? || '%'"),
        ("oracle", "'%' || :1 || '%'"),
    ] {
        let sql = format!("select id from orders where status like {pattern}");
        assert_eq!(on(database, &sql), [""; 0], "{database} {pattern}");
    }
    assert_eq!(
        suggested("select id from orders where status like concat('x', ?)"),
        ["orders (status)"]
    );
    let codes: Vec<&str> = all(
        "mysql",
        "select id from orders where status like concat('%', ?, '%')",
        "",
    )
    .iter()
    .map(|d| d.code)
    .collect();
    assert!(codes.contains(&"unindexable-pattern"), "{codes:?}");
}
