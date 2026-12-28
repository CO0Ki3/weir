use weir::analyze::analyze;
use weir::catalog::Catalog;
use weir::collect::collect;
use weir::lower::lower_script;
use weir::rules::SQLITE;

/// Output of `.schema`, with a virtual table and a trigger.
const SCHEMA: &str = r#"
CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, a int NOT NULL, b int UNIQUE, s TEXT NOT NULL, n varchar(20) COLLATE NOCASE, free);
CREATE TABLE sqlite_sequence(name,seq);
CREATE TABLE IF NOT EXISTS "k" (code TEXT PRIMARY KEY, v INT) STRICT;
CREATE TABLE w (x INT NOT NULL, y INT NOT NULL, PRIMARY KEY (x, y)) WITHOUT ROWID;
CREATE INDEX ia ON t(a);
CREATE INDEX i_s ON t(s);
CREATE INDEX i_n ON t(n);
CREATE INDEX nocase ON t(s COLLATE NOCASE);
CREATE INDEX live ON t(a) WHERE b IS NOT NULL;
CREATE VIRTUAL TABLE docs USING fts5(body);
CREATE TABLE IF NOT EXISTS 'docs_data'(id INTEGER PRIMARY KEY, block BLOB);
CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET a = CASE WHEN a > 1 THEN 1 ELSE 2 END; DELETE FROM w; END;
CREATE VIEW v AS SELECT id FROM t;
"#;

fn codes(sql: &str) -> Vec<&'static str> {
    let catalog = Catalog::read(SCHEMA, &SQLITE).unwrap();
    let statements = lower_script(sql, "q.sql", &catalog).unwrap();
    analyze(&statements[0], &catalog)
        .iter()
        .map(|d| d.code)
        .collect()
}

#[test]
fn schema_loads() {
    let catalog = Catalog::read(SCHEMA, &SQLITE).unwrap();
    let names: Vec<_> = catalog.tables().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["k", "t", "w"]);
    // A primary key that is not the rowid can hold NULL.
    assert!(catalog.table("k").unwrap().column("code").unwrap().nullable);
    assert!(
        !catalog
            .table("t")
            .unwrap()
            .column("id")
            .unwrap()
            .is_required()
    );
}

#[test]
fn lookups() {
    for sql in [
        "select id from t where n like 'x%'",
        "select id from t where s like 'x%'",
        "select id from t where s glob 'x*'",
        "select id from t where s = 5",
        "select id from t where a = '5'",
        "select id from t indexed by ia where a = 1",
        "insert or ignore into t (b) values (1)",
        "insert into t (a, s) values (1, 'x') on conflict (b) do update set a = excluded.a returning id",
    ] {
        let found = codes(sql);
        assert!(
            found.iter().all(|c| *c == "not-modelled"),
            "{sql}: {found:?}"
        );
    }
    assert_eq!(
        codes("select code from k where code like 'x%'"),
        ["full-scan"]
    );
    assert_eq!(codes("select id from t where s glob '*x'"), ["full-scan"]);
    assert_eq!(
        codes(
            "select id from t where exists (select 1 from w where w.x = t.a and w.y = 1) and s <> 'x'"
        )[0],
        "full-scan"
    );
}

#[test]
fn order_and_groups() {
    for sql in [
        "select id from t order by a, s limit 5",
        "select id from t order by id, s limit 5",
        "select distinct s from t limit 5",
        "select a, max(id), s from t group by a",
        "select a, count(*) from t group by a limit 5",
    ] {
        assert!(codes(sql).is_empty(), "{sql}: {:?}", codes(sql));
    }
    assert_eq!(
        codes("select a from t union select x from w limit 5"),
        ["limit-not-bounding"]
    );
    assert_eq!(
        codes("select a, count(*), s from t group by a"),
        ["arbitrary-value"]
    );
    // NULL can repeat in `code`, so grouping by it does something.
    assert!(codes("select code, count(*) from k group by code").is_empty());
}

#[test]
fn trace_lines() {
    let log = r#"{"sql":"SELECT id FROM t WHERE a = 1"}
{"sql":"PRAGMA foreign_keys = ON"}
{"sql":"SELECT id FROM t WHERE a = 2"}
{"sql":"SELECT name FROM sqlite_schema"}
not json"#;
    assert_eq!(
        collect(&[log.to_string()], &SQLITE).queries,
        ["SELECT id FROM t WHERE a = 1"]
    );
}
