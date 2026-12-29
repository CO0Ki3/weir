use weir::catalog::Catalog;
use weir::collect::collect;
use weir::diff::{Match, Queries};
use weir::lower::lower_script;
use weir::rules::{MARIADB, MYSQL, POSTGRESQL, SQLSERVER};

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
    let found = collect(&[LOG.to_string()], &MYSQL);
    assert_eq!(
        found.queries,
        [
            "insert into users values (1, 'a')",
            "-- runs: 2\nselect id from orders\nwhere user_id = 1",
            "select id from users where email = 'a;b'",
        ]
    );
    assert_eq!(found.unreadable, 0);
}

#[test]
fn quotes_inside_values_survive() {
    for sql in [
        "select id from t where s = 'it''s'",
        r"select id from t where s = 'it\'s'",
        r#"select id from t where s = "it's""#,
    ] {
        let log = format!("2026-12-28T01:00:00.000001Z\t   10 Query\t{sql}\n");
        assert_eq!(collect(&[log], &MYSQL).queries, [sql]);
    }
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
    assert!(matches!(Queries::new(&old).find(&new[0]), Match::Same(o) if o.loc.line == 1));
    assert!(matches!(Queries::new(&old).find(&new[1]), Match::Renewed(o) if o.loc.line == 2));
    assert!(matches!(Queries::new(&old).find(&new[2]), Match::Added));
}

/// Entries of PostgreSQL 17 without the fields that are not read.
const POSTGRES_LOG: &str = r#"
{"error_severity":"LOG","message":"database system is ready to accept connections"}
{"error_severity":"LOG","message":"statement: select id from t\nwhere s = 'a;b';"}
{"error_severity":"LOG","message":"execute <unnamed>: select id from t where s like $1 and id = $2","detail":"Parameters: $1 = '%it''s', $2 = '5'"}
{"error_severity":"LOG","message":"execute s_1: select id from t where s like $1 and id = $2","detail":"Parameters: $1 = 'x%', $2 = '6'"}
{"error_severity":"LOG","message":"execute s_1: select id from t where s like $1 and id = $2","detail":"Parameters: $1 = 'y%', $2 = '7'"}
{"error_severity":"LOG","message":"statement: select relname from pg_class limit 1"}
{"error_severity":"LOG","message":"statement: select * from alembic_version"}
{"error_severity":"ERROR","message":"column \"nope\" does not exist","statement":"select nope from t;"}
"#;

#[test]
fn postgres_log() {
    let found = collect(&[POSTGRES_LOG.to_string()], &POSTGRESQL);
    assert_eq!(
        found.queries,
        [
            "select id from t\nwhere s = 'a;b'",
            "-- runs: 2\nselect id from t where s like 'x%' and id = $2",
            "select id from t where s like '%it''s' and id = $2",
        ]
    );
}

#[test]
fn mariadb_log() {
    let log = "Time\t\t    Id Command\tArgument
261228  3:10:49\t     7 Query\tcreate database lg
\t\t     7 Init DB\tlg
\t\t     7 Query\tselect id from t
where s = 'it''s'
\t\t     7 Prepare\tselect id from t where id = ?
\t\t     7 Execute\tselect id from t where id = 3
\t\t     7 Quit\t
261228 13:10:50\t     8 Query\tselect s from t where id=7
";
    assert_eq!(
        collect(&[log.to_string()], &MARIADB).queries,
        [
            "select id from t where id = 3",
            "select id from t\nwhere s = 'it''s'",
            "select s from t where id=7"
        ]
    );
}

#[test]
fn places_in_the_code_are_kept() {
    let line = |sql: &str| format!("2026-12-28T01:00:00.000001Z\t   10 Query\t{sql}\n");
    let log = [
        "select id from t where a = 1 /*source_location='b.rb%3A2'*/",
        "select id from t where a = 2 /*source_location='a.rb%3A1',traceparent='00-1'*/",
        "select id from t where a = 3",
        "/* my note */ select id from u where a = 3",
    ];
    let log: String = log.iter().map(|sql| line(sql)).collect();
    let queries = collect(&[log], &MYSQL).queries;
    assert_eq!(
        queries,
        [
            "-- from: a.rb:1\n-- from: b.rb:2\n-- runs: 3\nselect id from t where a = 1",
            "/* my note */ select id from u where a = 3"
        ]
    );
    let lowered = lower_script(&queries.join(";\n"), "q.sql", &Catalog::default()).unwrap();
    assert_eq!(lowered[0].origins, ["a.rb:1", "b.rb:2"]);
    assert!(lowered[1].origins.is_empty());
}

#[test]
fn sqlserver_log() {
    let log = r#"
{"sql":"SET QUOTED_IDENTIFIER ON"}
{"sql":"select top 3 id from t where a = 3;\n"}
{"sql":"exec sp_executesql N'select id from t where s = @p0 and a = @p1 \/*it''s*\/',N'@p0 nvarchar(4000),@p1 decimal(10,2)',@p0=N'x',@p1=5"}
{"sql":"exec sp_executesql N'select id from t where s like @p0',N'@p0 nvarchar(4000)',@p0=N'%it''s'"}
{"sql":"exec sp_executesql N'SET NOCOUNT ON;\nINSERT INTO t (a) VALUES (@p0);',N'@p0 int',@p0=1"}
{"sql":"declare @p1 int\nset @p1=1\nexec sp_prepexec @p1 output,N'@P0 nvarchar(4000)',N'select id from t where s = @P0',N'x'\nselect @p1"}
{"sql":"select name from sys.tables"}
"#;
    assert_eq!(
        collect(&[log.to_string()], &SQLSERVER).queries,
        [
            "-- params: @p0 int\nINSERT INTO t (a) VALUES (@p0)",
            "-- params: @p0 nvarchar(4000),@p1 decimal(10,2)\nselect id from t where s = @p0 and a = @p1 /*it's*/",
            "-- params: @P0 nvarchar(4000)\nselect id from t where s = @P0",
            "-- params: @p0 nvarchar(4000)\nselect id from t where s like N'%it''s'",
            "select top 3 id from t where a = 3",
        ]
    );
}

#[test]
fn prisma_8_keeps_records_in_its_own_schema() {
    let line = |sql: &str| {
        let message = serde_json::Value::from(format!("statement: {sql}"));
        format!("{{\"session_id\": \"1\", \"message\": {message}}}\n")
    };
    let log: String = [
        r#"SELECT "signatures"."core_hash" FROM "prisma"."signatures" WHERE "signatures"."space" = $1"#,
        r#"INSERT INTO "prisma"."ledger" ("space") VALUES ($1)"#,
        r#"SELECT "table" FROM unnest($1::text[]) AS t("table") WHERE to_regclass("table") IS NULL"#,
        r#"SELECT "ledger"."id" FROM "public"."ledger" WHERE "ledger"."id" = $1"#,
    ]
    .iter()
    .map(|s| line(s))
    .collect();
    let found = collect(&[log], &POSTGRESQL).queries;
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains(r#""public"."ledger""#));
}
