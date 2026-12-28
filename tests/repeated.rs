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
    assert_eq!(runs(&mixed(9), &MYSQL).len(), 10);
    assert!(runs(&mixed(10), &MYSQL).is_empty());
}

#[test]
fn connections_and_transactions_are_apart() {
    let [a, b, c] = ["1", "2", "3"].map(|i| format!("select id from orders where user_id = {i}"));
    assert!(runs(&log(&[(1, &a), (2, &b), (3, &c)]), &MYSQL).is_empty());
    let other = "select id from users where id = 1";
    for end in ["COMMIT", "rollback", "START TRANSACTION", "begin"] {
        let tests = [
            (1, other),
            (1, &a),
            (1, end),
            (1, other),
            (1, &b),
            (1, end),
            (1, other),
            (1, &c),
        ];
        assert!(runs(&log(&tests), &MYSQL).is_empty(), "{end}");
        // Without a transaction around them, each query has its own.
        let own = [
            (1, "SET autocommit=0"),
            (1, &a),
            (1, end),
            (1, &b),
            (1, end),
            (1, &c),
            (1, end),
        ];
        assert_eq!(runs(&log(&own), &MYSQL).len(), 1, "{end}");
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
        (change.worse.len(), change.better.len(), change.is_worse())
    };
    let same = |a: weir::diff::Side, b: weir::diff::Side| compare(a, b, &Default::default());
    assert_eq!(change("", "-- runs: 3\n", same), (1, 0, false));
    assert_eq!(change("-- runs: 2\n", "-- runs: 3\n", same), (0, 0, false));
    assert_eq!(
        change("-- runs: 12\n", "-- runs: 13\n", same),
        (0, 0, false)
    );
    assert_eq!(
        change("-- runs: 12\n", "-- runs: 24\n", same),
        (1, 0, false)
    );
    assert_eq!(change("-- runs: 12\n", "", same), (0, 1, false));
    // Fewer is not fixed.
    assert_eq!(
        change("-- runs: 40\n", "-- runs: 20\n", same),
        (0, 0, false)
    );
    assert_eq!(change("", "-- runs: 40 same\n", same), (0, 0, false));
    let rewritten =
        |a: weir::diff::Side, b: weir::diff::Side| compare_rewritten(a, b, &Default::default());
    assert_eq!(change("", "-- runs: 3\n", rewritten), (1, 0, false));
    // The same rule as for a query that did not change.
    assert_eq!(
        change("-- runs: 3\n", "-- runs: 300\n", rewritten),
        (1, 0, false)
    );
    assert_eq!(
        change("-- runs: 2\n", "-- runs: 3\n", rewritten),
        (0, 0, false)
    );
}

// The rest are cases that a review found.

#[test]
fn a_write_comes_before_another_test() {
    let test = |i: u32| {
        vec![
            format!("insert into orders (id, user_id) values ({i}, {i})"),
            format!("select id from orders where user_id = {i}"),
        ]
    };
    assert!(runs(&on_one(&[test(1), test(2), test(3)].concat()), &MYSQL).is_empty());
    let cte = |i: u32| {
        format!(
            "with x as (select {i} as id) update orders set user_id = 1 where id in (select id from x)"
        )
    };
    assert!(runs(&on_one(&[cte(1), cte(2), cte(3)]), &MYSQL).is_empty());
}

#[test]
fn lists_of_values_are_read_at_once() {
    let batch = |i: u32| {
        format!(
            "select id from orders where user_id in ({i}, {}, {})",
            i + 1,
            i + 2
        )
    };
    assert!(runs(&on_one(&[batch(1), batch(4), batch(7)]), &MYSQL).is_empty());
    let one = |i: u32| format!("select id from orders where user_id in ({i})");
    assert_eq!(runs(&on_one(&[one(1), one(4), one(7)]), &MYSQL).len(), 1);
}

#[test]
fn comments_are_no_values() {
    let query = |i: u32| format!("select id from orders where user_id = 1 /* trace={i} */");
    assert!(runs(&on_one(&[query(1), query(2), query(3)]), &MYSQL)[0].starts_with("3 same"));
}

#[test]
fn drivers_of_sql_server() {
    let log = |calls: &[String]| {
        calls
            .iter()
            .map(|c| serde_json::json!({"session": 51, "sql": c}).to_string() + "\n")
            .collect::<String>()
    };
    // The length of a text is part of its type.
    let text = |v: &str| {
        format!(
            "exec sp_executesql N'select id from users where name = @p0',N'@p0 nvarchar({})',@p0=N'{v}'",
            v.len()
        )
    };
    let found = runs(&log(&[text("a"), text("bb"), text("ccc")]), &SQLSERVER);
    assert!(found.iter().any(|q| q.starts_with("3 ")), "{found:?}");
    let first = "declare @p1 int set @p1=7 exec sp_prepexec @p1 output,N'@p0 int',N'select id from orders where user_id = @p0',@p0=1 select @p1".to_string();
    let next = |i: u32| format!("exec sp_execute 7,{i}");
    let found = runs(&log(&[first, next(2), next(3), next(4)]), &SQLSERVER);
    assert!(found[0].starts_with("4 "), "{found:?}");
    let page = |i: u32| {
        vec![
            "select id from users where id = 1".to_string(),
            format!("select id from orders where user_id = {i}"),
            "IF @@TRANCOUNT > 0 COMMIT TRAN".into(),
        ]
    };
    assert!(runs(&log(&[page(1), page(2), page(3)].concat()), &SQLSERVER).is_empty());
}

#[test]
fn it_fails_the_check_only_if_asked() {
    let folder = std::env::temp_dir().join(format!("weir-repeated-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let write = |name: &str, text: &str| std::fs::write(folder.join(name), text).unwrap();
    write("schema.sql", SCHEMA);
    write("old.sql", "select id from orders where user_id = 1;");
    write(
        "new.sql",
        "-- runs: 40\nselect id from orders where user_id = 1;",
    );
    let diff = |more: &[&str]| {
        let args = [
            "diff",
            "--before",
            "schema.sql",
            "--after",
            "schema.sql",
            "--before-queries",
            "old.sql",
            "--after-queries",
            "new.sql",
        ];
        let run = std::process::Command::new(env!("CARGO_BIN_EXE_weir"))
            .args(args)
            .args(more)
            .current_dir(&folder)
            .output()
            .unwrap();
        (run.status.code(), String::from_utf8(run.stdout).unwrap())
    };
    let (code, text) = diff(&[]);
    assert!(
        code == Some(0)
            && text.contains("new.sql:2 runs more often")
            && text.contains("0 got worse"),
        "{code:?} {text}"
    );
    assert_eq!(diff(&["--strict"]).0, Some(1));
    write(
        "weir.toml",
        "[[ignore]]\ntables = ['orders']\nproblems = ['repeated-query']\nreason = 'r'",
    );
    assert_eq!(diff(&["--strict"]).0, Some(0));
    std::fs::remove_dir_all(&folder).unwrap();
}
