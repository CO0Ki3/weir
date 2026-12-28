//! Queries that run once for each row of another one.

use weir::analyze::analyze;
use weir::catalog::Catalog;
use weir::collect::collect;
use weir::diff::{Change, compare, compare_rewritten};
use weir::lower::lower_script;
use weir::plan::Statement;
use weir::rules::{MYSQL, ORACLE, POSTGRESQL, Rules, SQLITE, SQLSERVER};

const SCHEMA: &str = "create table users (id int not null primary key); create table orders (id int not null primary key, user_id int not null, key k (user_id));";

/// A general log of statements, each with its connection.
fn log(statements: &[(u32, &str)]) -> String {
    let line =
        |(id, sql): &(u32, &str)| format!("2026-12-28T01:00:00.000001Z\t   {id} Query\t{sql}\n");
    statements.iter().map(line).collect()
}

/// The lines about runs, with the query that each is for.
fn runs(log: &str, rules: &'static Rules) -> Vec<String> {
    let queries = collect(&[log.to_string()], rules).queries.into_iter();
    let found = queries.filter_map(|q| Some(q.split_once("-- runs: ")?.1.replace('\n', " ")));
    found.collect()
}

fn each(ids: &[u32]) -> Vec<String> {
    ids.iter()
        .map(|i| format!("select id from orders where user_id = {i}"))
        .collect()
}

fn on_one(queries: &[String]) -> String {
    log(&queries.iter().map(|q| (7, q.as_str())).collect::<Vec<_>>())
}

#[test]
fn one_query_for_each_row() {
    assert_eq!(
        runs(&on_one(&each(&[1, 2, 3, 4])), &MYSQL),
        ["4 select id from orders where user_id = 1"]
    );
    assert_eq!(
        runs(&on_one(&each(&[5, 5, 5])), &MYSQL),
        ["3 same select id from orders where user_id = 5"]
    );
    assert!(runs(&on_one(&each(&[1])), &MYSQL).is_empty());
}

#[test]
fn others_can_stand_in_between() {
    let mixed = |between: usize| {
        let others: Vec<String> = (0..between)
            .map(|i| format!("select id, {i} as n{i} from users where id = 1"))
            .collect();
        on_one(
            &each(&[1, 2, 3])
                .into_iter()
                .flat_map(|q| [vec![q], others.clone()].concat())
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(runs(&mixed(3), &MYSQL).len(), 4);
    assert!(runs(&mixed(4), &MYSQL).is_empty());
}

#[test]
fn connections_and_transactions_are_apart() {
    let [a, b, c] = ["1", "2", "3"].map(|i| format!("select id from orders where user_id = {i}"));
    assert!(runs(&log(&[(1, &a), (2, &b), (3, &c)]), &MYSQL).is_empty());
    for end in ["COMMIT", "rollback", "START TRANSACTION", "begin"] {
        assert!(
            runs(
                &log(&[(1, &a), (1, end), (1, &b), (1, end), (1, &c)]),
                &MYSQL
            )
            .is_empty(),
            "{end}"
        );
    }
    let one = log(&[(1, &a)]);
    let both = collect(&[one.clone(), one], &MYSQL).queries;
    assert!(!both[0].contains("runs"));
}

#[test]
fn only_reads_count() {
    let insert = |i: u32| format!("insert into users (id) values ({i})");
    assert!(runs(&on_one(&[insert(1), insert(2), insert(3)]), &MYSQL).is_empty());
}

#[test]
fn logs_of_other_databases() {
    let postgres = |message: &str, detail: &str| {
        serde_json::json!({"session_id": "a.1", "message": message, "detail": detail}).to_string()
    };
    let sql = "select id from orders where user_id = $1";
    let lines: Vec<String> = (1..4)
        .map(|i| {
            postgres(
                &format!("execute <unnamed>: {sql}"),
                &format!("Parameters: $1 = '{i}'"),
            )
        })
        .collect();
    assert_eq!(runs(&lines.join("\n"), &POSTGRESQL), [format!("3 {sql}")]);
    // A cursor reads one result in several steps.
    let steps: Vec<String> = (1..4)
        .map(|_| postgres(&format!("execute fetch from S_1/C_1: {sql}"), ""))
        .collect();
    assert!(runs(&steps.join("\n"), &POSTGRESQL).is_empty());

    let call = |i: u32| {
        serde_json::json!({"session": 51, "sql": format!("exec sp_executesql N'select id from orders where user_id = @p0',N'@p0 int',@p0={i}")}).to_string()
    };
    let calls = [call(1), call(2), call(3)].join("\n");
    assert!(
        runs(&calls, &SQLSERVER)[0].starts_with("3 "),
        "{:?}",
        runs(&calls, &SQLSERVER)
    );

    let line = |i: u32| {
        serde_json::json!({"sql": "select id from orders where user_id = ?", "values": [i]})
            .to_string()
    };
    let lines = [line(1), line(2), line(3)].join("\n");
    assert_eq!(
        runs(&lines, &SQLITE),
        ["3 select id from orders where user_id = ?"]
    );
    assert!(runs(&lines, &ORACLE).is_empty());
}

fn statement(runs: &str, catalog: &Catalog) -> Statement {
    let sql = format!("{runs}select id from orders where user_id = 1");
    lower_script(&sql, "q.sql", catalog).unwrap().remove(0)
}

#[test]
fn few_runs_say_nothing() {
    let catalog = Catalog::read(SCHEMA, &MYSQL).unwrap();
    let found = |runs: &str| analyze(&statement(runs, &catalog), &catalog);
    assert!(
        found("").is_empty()
            && found("-- runs: 2\n").is_empty()
            && found("-- runs: many\n").is_empty()
    );
    let three = found("-- from: a.rb:1\n-- runs: 3\n");
    assert_eq!(
        (three[0].code, three[0].message.as_str()),
        ("repeated-query", "runs 3 times in a row")
    );
    assert!(three[0].tables.contains("orders") && three[0].notes[0].contains("join"));
    assert!(found("-- runs: 3 same\n")[0].notes[0].contains("first result"));
}

#[test]
fn more_runs_than_before_are_worse() {
    let catalog = Catalog::read(SCHEMA, &MYSQL).unwrap();
    let change = |old: &str, new: &str, by: fn(weir::diff::Side, weir::diff::Side) -> Change| {
        let (old, new) = (statement(old, &catalog), statement(new, &catalog));
        let change = by((&old, &catalog), (&new, &catalog));
        (change.worse.len(), change.better.len())
    };
    let same = |a: weir::diff::Side, b: weir::diff::Side| compare(a, b, &Default::default());
    assert_eq!(change("", "-- runs: 3\n", same), (1, 0));
    assert_eq!(change("-- runs: 2\n", "-- runs: 3\n", same), (0, 0));
    assert_eq!(change("-- runs: 12\n", "-- runs: 13\n", same), (0, 0));
    assert_eq!(change("-- runs: 12\n", "-- runs: 24\n", same), (1, 0));
    assert_eq!(change("-- runs: 12\n", "", same), (0, 1));
    let rewritten =
        |a: weir::diff::Side, b: weir::diff::Side| compare_rewritten(a, b, &Default::default());
    assert_eq!(change("", "-- runs: 3\n", rewritten), (1, 0));
}
