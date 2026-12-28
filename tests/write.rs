use weir::analyze::{Diagnostic, analyze};
use weir::catalog::Catalog;
use weir::diff::compare;
use weir::lower::lower_script;

const SCHEMA: &str = "
create table users (id bigint primary key auto_increment, email varchar(100) not null, nick varchar(20), made datetime not null default current_timestamp, unique key uk (email));
create table orders (id bigint primary key auto_increment, user_id bigint not null, status int not null, key ku (user_id));";

fn run(sql: &str) -> Vec<Diagnostic> {
    let catalog = Catalog::parse(SCHEMA).unwrap();
    analyze(&lower_script(sql, "q.sql", &catalog).unwrap()[0], &catalog)
}

fn codes(sql: &str) -> Vec<&'static str> {
    run(sql).iter().map(|d| d.code).collect()
}

/// Problems that appear when `from` in SCHEMA becomes `to`.
fn worse(from: &str, to: &str, sql: &str) -> Vec<&'static str> {
    assert!(SCHEMA.contains(from));
    let (before, after) = (
        Catalog::parse(SCHEMA).unwrap(),
        Catalog::parse(&SCHEMA.replace(from, to)).unwrap(),
    );
    let old = lower_script(sql, "q.sql", &before).unwrap();
    let new = lower_script(sql, "q.sql", &after).unwrap();
    let change = compare((&old[0], &before), (&new[0], &after), &Default::default());
    change.worse.iter().map(|d| d.code).collect()
}

#[test]
fn writes_that_scan_say_what_they_lock() {
    let found = run("update orders set status = 2 where status = 1");
    assert_eq!(found[0].code, "full-scan");
    assert!(
        found[0].notes[1].contains("UPDATE locks every row"),
        "{found:?}"
    );
    assert_eq!(codes("delete from orders where status = 1"), ["full-scan"]);
    assert!(codes("update orders set status = 2 where user_id = 1").is_empty());
    assert!(codes("delete from orders where id in (1, 2)").is_empty());
    // Meant to touch every row.
    assert!(codes("update orders set status = 2").is_empty());
}

#[test]
fn joined_writes() {
    assert!(
        codes("delete o from orders o join users u on u.id = o.user_id where u.email = 'a'")
            .is_empty()
    );
    assert_eq!(
        codes(
            "update orders o join users u on u.id = o.user_id set o.status = 1 where u.nick = 'a'"
        ),
        ["full-scan"]
    );
    assert_eq!(
        codes(
            "update orders set status = (select count(*) from users where nick = 'a') where id = 1"
        ),
        ["full-scan"]
    );
}

#[test]
fn insert_needs_every_required_column() {
    assert!(codes("insert into users (email) values ('a')").is_empty());
    assert_eq!(
        codes("insert into users (nick) values ('a')"),
        ["missing-value"]
    );
    assert!(codes("insert into orders set user_id = 1, status = 1").is_empty());
    assert_eq!(codes("insert into orders values (1, 2)"), ["missing-value"]);
    assert!(codes("insert into orders values (1, 2, 3), (2, 2, 3)").is_empty());
    assert_eq!(
        codes("insert into orders (user_id, status) select id from users"),
        ["missing-value"]
    );
    assert_eq!(
        codes("insert into orders (nope) values (1)"),
        ["not-understood", "missing-value", "missing-value"]
    );
    let sql = "insert into users (email) values ('a') on duplicate key update nick = values(nick)";
    assert!(codes(sql).is_empty());
}

#[test]
fn schema_changes_that_break_writes() {
    let insert = "insert into orders (user_id, status) values (1, 2)";
    let status = "status int not null";
    assert_eq!(
        worse(status, "status int not null, note int not null", insert),
        ["missing-value"]
    );
    assert!(
        worse(
            status,
            "status int not null, note int not null default 0",
            insert
        )
        .is_empty()
    );
    assert!(worse(status, "status int not null, note int", insert).is_empty());
    assert_eq!(
        worse(", status int not null", "", insert),
        ["not-understood"]
    );
    assert_eq!(
        worse(
            ", status int not null",
            "",
            "update orders set status = 1 where id = 1"
        ),
        ["not-understood"]
    );
    assert_eq!(
        worse(
            ", key ku (user_id)",
            "",
            "delete from orders where user_id = 1"
        ),
        ["full-scan"]
    );
}

#[test]
fn row_count_of_an_insert_does_not_matter() {
    let lower = |sql| {
        lower_script(sql, "q.sql", &Catalog::default()).unwrap()[0]
            .fingerprint
            .clone()
    };
    assert_eq!(
        lower("insert into t (a, b) values (1, 2)"),
        lower("insert into t (a, b) values (1, 2), (3, 4), (5, 6)")
    );
    assert_ne!(
        lower("insert into t values (1, 2)"),
        lower("insert into t values (1)")
    );
}
