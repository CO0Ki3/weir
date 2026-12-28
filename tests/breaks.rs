//! Queries of the running version that a new schema rejects.

use weir::breaks::breaks;
use weir::catalog::Catalog;
use weir::ignore::Ignores;
use weir::lower::lower_script;
use weir::rules::{MYSQL, POSTGRESQL, Rules};

fn with(ignores: &str, rules: &'static Rules, old: &str, new: &str, query: &str) -> Vec<String> {
    let ignores = Ignores::read(ignores, rules).unwrap();
    let (old, new) = (
        Catalog::read(old, rules).unwrap(),
        Catalog::read(new, rules).unwrap(),
    );
    let lower = |catalog: &Catalog| lower_script(query, "q.sql", catalog).unwrap().remove(0);
    let (before, after) = (lower(&old), lower(&new));
    let found = breaks((&before, &old), (&after, &new), &ignores).into_iter();
    found
        .filter(|d| d.ignored.is_none())
        .map(|d| d.message)
        .collect()
}

fn found(old: &str, new: &str, query: &str) -> Vec<String> {
    with("", &MYSQL, old, new, query)
}

const USERS: &str = "create table users (id int primary key, email varchar(99), old int);
    create table orders (id int primary key, user_id int);";
const WITHOUT_OLD: &str = "create table users (id int primary key, email varchar(99));
    create table orders (id int primary key, user_id int);";

#[test]
fn names_a_column_wherever_it_is_used() {
    for query in [
        "select old from users",
        "select id from users where old = 1",
        "select id from users order by old",
        "select o.id from orders o join users u on u.id = o.user_id and u.old = 1",
        "select id from orders where user_id in (select id from users where old = 1)",
        "select * from (select old from users) x",
        "update users set old = 1 where id = 2",
        "insert into users (id, old) values (1, 2)",
    ] {
        let found = found(USERS, WITHOUT_OLD, query);
        assert_eq!(found, ["column `users.old` is gone"], "{query}");
    }
}

#[test]
fn what_does_not_use_the_column_goes_on() {
    for query in [
        "select * from users",
        "select id, email from users",
        "insert into users (id, email) values (1, 'a')",
        "delete from users where id = 1",
        "select id from orders",
    ] {
        assert!(found(USERS, WITHOUT_OLD, query).is_empty(), "{query}");
    }
    // It never worked, so nothing gets worse.
    assert!(found(USERS, WITHOUT_OLD, "select nothing from users").is_empty());
}

#[test]
fn counts_values_without_a_column_list() {
    let query = "insert into users values (1, 'a', 2)";
    let found = found(USERS, WITHOUT_OLD, query);
    assert_eq!(found, ["INSERT gives 3 values for 2 columns"]);
}

#[test]
fn tables_and_views_can_go_as_well() {
    let table = "create table users (id int primary key, email varchar(99), old int);";
    let query = "select id, user_id from orders where id = 1";
    assert_eq!(found(USERS, table, query), ["table `orders` is gone"]);

    let view = |columns: &str| format!("{USERS} create view v as select {columns} from users;");
    let query = "select id, email from v";
    let found_in = |new: &str| found(&view("id, email"), new, query);
    assert_eq!(found_in(USERS), ["view `v` is gone"]);
    assert_eq!(found_in(&view("id, old")), ["column `email` is gone"]);
    assert!(found_in(&view("id, email, old")).is_empty());
}

#[test]
fn a_new_column_can_make_a_name_ambiguous() {
    let new = USERS.replace("user_id int", "user_id int, email int");
    let query = "select email from orders o join users u on u.id = o.user_id";
    let ambiguous = "column `email` is ambiguous, since another table has it now";
    assert_eq!(found(USERS, &new, query), [ambiguous]);
}

#[test]
fn postgres_rejects_a_comparison_of_other_types() {
    let schema = |t: &str| format!("create table t (id int primary key, a {t}, b int);");
    let query = "select id from t where a = b";
    let found = with("", &POSTGRESQL, &schema("int"), &schema("text"), query);
    assert_eq!(found.len(), 1, "{found:?}");
}

#[test]
fn can_be_ignored_for_a_table() {
    let ignore = "[[ignore]]\ntables = ['users']\nproblems = ['breaks-running-version']\nreason = 'stopped for the release'";
    let query = "select old from users";
    assert!(with(ignore, &MYSQL, USERS, WITHOUT_OLD, query).is_empty());
}

/// Runs `weir diff` on files of these contents and returns its output and exit code.
fn diff(name: &str, database: &str, new_queries: &str) -> (String, i32) {
    let folder = std::env::temp_dir().join(format!("weir-breaks-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let files = [
        ("a.sql", USERS),
        ("b.sql", WITHOUT_OLD),
        ("old.sql", "select old from users; select id from users;"),
        ("new.sql", new_queries),
    ];
    for (name, text) in files {
        std::fs::write(folder.join(name), text).unwrap();
    }
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_weir"))
        .args(["diff", "--database", database])
        .args(["--before", "a.sql", "--after", "b.sql"])
        .args(["--before-queries", "old.sql", "--after-queries", "new.sql"])
        .current_dir(&folder)
        .output()
        .unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    (text, output.status.code().unwrap())
}

#[test]
fn fails_the_comparison_once() {
    let (text, code) = diff("changed", "mysql", "select id from users");
    assert!(text.contains("fails in the version that is still running"));
    assert_eq!(code, 1);
    // The branch still sends it, so it is reported as a query that got worse.
    let (text, code) = diff("kept", "mysql", "select old from users");
    assert!(!text.contains("breaks-running-version") && text.contains("1 got worse"));
    assert_eq!(code, 1);
    // An application brings its SQLite along, so there is no other version.
    let (text, code) = diff("sqlite", "sqlite", "select id from users");
    assert!(!text.contains("breaks-running-version"));
    assert_eq!(code, 0);
}
