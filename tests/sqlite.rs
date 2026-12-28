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
    codes_in(SCHEMA, sql)
}

fn codes_in(schema: &str, sql: &str) -> Vec<&'static str> {
    let catalog = Catalog::read(schema, &SQLITE).unwrap();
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
    let nullable = |sql: &str| {
        let catalog = Catalog::read(sql, &SQLITE).unwrap();
        catalog.table("p").unwrap().column("id").unwrap().nullable
    };
    assert!(nullable("CREATE TABLE p (id TEXT PRIMARY KEY, v INT);"));
    assert!(nullable(
        "CREATE TABLE p (id INTEGER PRIMARY KEY DESC, v INT);"
    ));
    // STRICT and WITHOUT ROWID tables follow the standard.
    assert!(!nullable(
        "CREATE TABLE p (id TEXT PRIMARY KEY, v INT) STRICT;"
    ));
    assert!(!nullable(
        "CREATE TABLE p (id INTEGER PRIMARY KEY, v INT) WITHOUT ROWID;"
    ));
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
    // NULL can repeat in a key that is not the rowid, so grouping does something.
    let loose = "CREATE TABLE p (id TEXT PRIMARY KEY, v INT);";
    assert!(codes_in(loose, "select id, count(*) from p group by id").is_empty());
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
        ["-- runs: 2\nSELECT id FROM t WHERE a = 1"]
    );
}

#[test]
fn an_empty_list_keeps_unmatched_rows() {
    let sql = "select t.id from t left join w on w.x = t.a where w.y not in ()";
    assert!(!codes(sql).contains(&"outer-join-nullified"));
}

#[test]
fn text_against_a_number_column_reads_everything() {
    let schema = |kind: &str| {
        format!(
            "CREATE TABLE u (id INTEGER PRIMARY KEY);
             CREATE TABLE p (id INTEGER PRIMARY KEY, uid {kind});
             CREATE INDEX pu ON p (uid);"
        )
    };
    let sql = "select p.id from u left join p on p.uid = u.id where u.id < 5";
    assert!(codes_in(&schema("INTEGER"), sql).is_empty());
    assert!(!codes_in(&schema("TEXT"), sql).is_empty());
}

#[test]
fn index_collations() {
    let schema = |column: &str, index: &str| {
        format!(
            "CREATE TABLE u (id INTEGER PRIMARY KEY, n TEXT {column}); CREATE INDEX i ON u (n {index});"
        )
    };
    let (equal, sorted) = (
        "select id from u where n = 'x'",
        "select id from u order by n limit 5",
    );
    for (column, index) in [("", "COLLATE NOCASE"), ("COLLATE NOCASE", "COLLATE BINARY")] {
        assert_eq!(codes_in(&schema(column, index), equal), ["full-scan"]);
    }
    for (column, index) in [
        ("", "COLLATE BINARY ASC"),
        ("COLLATE NOCASE", "COLLATE NOCASE"),
    ] {
        assert!(codes_in(&schema(column, index), equal).is_empty());
        assert!(codes_in(&schema(column, index), sorted).is_empty());
    }
    let unique = "CREATE TABLE u (id INTEGER PRIMARY KEY, k TEXT, UNIQUE (k COLLATE NOCASE));";
    assert!(
        codes_in(
            unique,
            "insert into u (k) values ('a') on conflict (k) do nothing"
        )
        .is_empty()
    );
}

#[test]
fn is_compares() {
    assert!(codes("select id from t where a is 1").is_empty());
    assert!(codes("select id from t where a is ?").is_empty());
}

#[test]
fn rowid_is_a_key() {
    for sql in [
        "select id from t where rowid = 5",
        "select id from t order by _rowid_ desc limit 5",
        "select code from k where rowid = 5",
        "select code from k order by rowid desc limit 5",
        "insert into t (rowid, a, s) values (1, 2, 'x') returning id, rowid",
        "insert into t (a, s) values (2, 'x') on conflict (rowid) do nothing",
    ] {
        assert!(codes(sql).is_empty(), "{sql}: {:?}", codes(sql));
    }
}

#[test]
fn aggregates() {
    for sql in [
        "select a, json_group_array(s) from t group by a",
        "select a, total(b) from t group by a",
        "select a, count(*), max(b), s from t group by a",
        "select id, max(a, b) from t order by id limit 5",
    ] {
        assert!(codes(sql).is_empty(), "{sql}: {:?}", codes(sql));
    }
}

#[test]
fn triggers_do_not_fill_columns() {
    let schema = "CREATE TABLE u (id INTEGER PRIMARY KEY, a INT, b INT NOT NULL);
        CREATE TRIGGER tr BEFORE INSERT ON u BEGIN SELECT 1; END;";
    assert_eq!(
        codes_in(schema, "insert into u (a) values (1)"),
        ["missing-value"]
    );
}

#[test]
fn odd_schemas_load() {
    let schema = "CREATE TABLE lg (x INT);
        CREATE VIRTUAL TABLE note USING fts5(body);
        CREATE TABLE note_tag (id INTEGER PRIMARY KEY, view TEXT);
        CREATE TABLE a (a INT, b UNSIGNED BIG INT, c LONG VARCHAR, d VARYING CHARACTER(255),
            CHECK (a ISNULL), UNIQUE (a, b) ON CONFLICT REPLACE);
        CREATE TRIGGER tr AFTER INSERT ON a BEGIN
            INSERT INTO lg VALUES (CASE WHEN new.a > 1 THEN 1 END, CASE WHEN new.a > 2 THEN 1 END); END;
        CREATE TABLE t (id INTEGER PRIMARY KEY, view TEXT);";
    let catalog = Catalog::read(schema, &SQLITE).unwrap();
    let names: Vec<_> = catalog.tables().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["a", "lg", "note_tag", "t"]);
}

#[test]
fn postgres_needs_the_same_collation() {
    let rules = weir::rules::Rules::named("postgresql").unwrap();
    let schema = "CREATE TABLE c (id integer NOT NULL, s text);
        CREATE INDEX ci ON c USING btree (s COLLATE \"C\");";
    let catalog = Catalog::read(schema, rules).unwrap();
    let found = |sql: &str| -> Vec<_> {
        let statements = lower_script(sql, "q.sql", &catalog).unwrap();
        analyze(&statements[0], &catalog)
            .iter()
            .map(|d| d.code)
            .collect()
    };
    assert_eq!(found("select id from c where s = 'x'"), ["full-scan"]);
    assert!(found("select id from c where s like 'x%'").is_empty());
}
