//! Each expectation was measured on Oracle Database Free, version 23.

use weir::analyze::analyze;
use weir::catalog::Catalog;
use weir::collect::collect;
use weir::lower::lower_script;
use weir::rules::ORACLE;

const SCHEMA: &str = r#"
CREATE TABLE "T" ("ID" NUMBER(10,0) NOT NULL, "G" NUMBER(10,0) NOT NULL, "A" NUMBER(10,0), "B" NUMBER(10,0),
  "S" VARCHAR2(40), "K" VARCHAR2(20) NOT NULL, "N" NVARCHAR2(20), "D" DATE NOT NULL, "TS" TIMESTAMP(6), "V" NUMBER GENERATED ALWAYS AS (0) STORED);
CREATE TABLE "C" ("ID" NUMBER(10,0) NOT NULL, "T_ID" NUMBER(10,0) NOT NULL, "NAME" VARCHAR2(40));
ALTER TABLE "T" ADD CONSTRAINT "PK_T" PRIMARY KEY ("ID");
ALTER TABLE "C" ADD CONSTRAINT "PK_C" PRIMARY KEY ("ID");
CREATE INDEX "IG" ON "T" ("G");
CREATE INDEX "IGA" ON "T" ("G", "A");
CREATE INDEX "IA" ON "T" ("A");
CREATE INDEX "IS" ON "T" ("S");
CREATE UNIQUE INDEX "IK" ON "T" ("K");
CREATE INDEX "INN" ON "T" ("N");
CREATE INDEX "IDD" ON "T" ("D");
CREATE INDEX "ITS" ON "T" ("TS");
CREATE INDEX "IUP" ON "T" (UPPER("S"));
CREATE INDEX "ICT" ON "C" ("T_ID");
CREATE VIEW "VG" ("G", "N") AS
select g, count(*) from t group by g
;
"#;

fn codes(sql: &str) -> Vec<&'static str> {
    let catalog = Catalog::read(SCHEMA, &ORACLE).unwrap();
    let statements = lower_script(sql, "q.sql", &catalog).unwrap();
    analyze(&statements[0], &catalog)
        .iter()
        .map(|d| d.code)
        .collect()
}

fn silent(sql: &str) {
    assert!(codes(sql).is_empty(), "{sql}: {:?}", codes(sql));
}

fn warned(sql: &str) {
    assert_eq!(codes(sql), ["limit-not-bounding"], "{sql}");
}

#[test]
fn rows_without_a_key_are_not_in_the_index() {
    silent("select k from t order by d fetch first 5 rows only");
    silent("select k from t order by d desc fetch first 5 rows only");
    warned("select k from t order by a fetch first 5 rows only");
    warned("select k from t order by a desc fetch first 5 rows only");
    silent("select k from t where a is not null order by a fetch first 5 rows only");
    silent("select k from t where a > 5 order by a fetch first 5 rows only");
    // The other column of the index is never NULL.
    silent("select k from t where g = 7 order by a fetch first 5 rows only");
    silent("select k from t where g = 7 and a is null");
    assert_eq!(codes("select k from t where s is null"), ["full-scan"]);
    warned("select k from t order by d nulls first fetch first 5 rows only");
}

#[test]
fn what_stops_early() {
    silent("select g, count(*) n from t group by g fetch first 3 rows only");
    silent("select g, count(*) n from t group by g order by g fetch first 3 rows only");
    silent("select g, a, count(*) n from t group by rollup (g, a) fetch first 5 rows only");
    // Possible with an index, though the planner prefers to read it all.
    silent("select distinct g from t fetch first 3 rows only");
    warned("select g, count(*) n from t group by g order by g desc fetch first 3 rows only");
    warned("select a, count(*) n from t group by a fetch first 3 rows only");
    warned("select g from t union select t_id from c fetch first 3 rows only");
    silent("select g from t union all select t_id from c fetch first 3 rows only");
    for sql in ["d, b", "d, id", "id, b", "b"] {
        warned(&format!(
            "select k from t order by {sql} fetch first 5 rows only"
        ));
    }
}

#[test]
fn rownum_is_a_limit() {
    let first =
        |by: &str| format!("select * from (select k from t order by {by}) where rownum <= 5");
    silent(&first("d"));
    warned(&first("b"));
    let page = |by: &str| {
        format!(
            "select * from (select x.*, rownum r from (select k from t order by {by}) x where rownum <= 10) where r > 5"
        )
    };
    silent(&page("d"));
    warned(&page("b"));
    // It counts before the sort, so nothing has to be sorted to stop.
    silent("select k from t where rownum <= 5 order by b");
    assert_eq!(
        codes("select k from t where b = 1 and rownum <= 5"),
        ["full-scan"]
    );
}

#[test]
fn windows() {
    silent("select k, row_number() over (order by d) n from t fetch first 5 rows only");
    silent(
        "select k, row_number() over (partition by g order by a) n from t fetch first 5 rows only",
    );
    silent("select k from (select k, row_number() over (order by d) n from t) where n <= 5");
    silent("select k from (select k, rank() over (order by d) n from t) where n <= 5");
    silent(
        "select k, sum(b) over (order by d rows unbounded preceding) n from t fetch first 5 rows only",
    );
    silent("select k from (select k, dense_rank() over (order by d) n from t) where n <= 5");
    silent(
        "select id from (select id, d, row_number() over (order by d) n from t) x where n > 5 order by d fetch first 5 rows only",
    );
    for sql in [
        "select k, row_number() over (order by b) n from t fetch first 5 rows only",
        "select k, row_number() over (partition by g order by a desc) n from t fetch first 5 rows only",
        "select k, row_number() over (order by d) n from t order by n fetch first 5 rows only",
        "select k, count(*) over () n from t fetch first 5 rows only",
        "select k, sum(b) over (order by d) n from t fetch first 5 rows only",
        "select k, lag(b) over (order by d) n from t fetch first 5 rows only",
        "select k, sum(b) over (partition by g) n from t fetch first 5 rows only",
        "select k from t, (select id i, row_number() over (order by d) nn from t) x where i = t.id order by nn fetch first 5 rows only",
        "select k from (select k, row_number() over (order by b) n from t) where n <= 5",
    ] {
        warned(sql);
    }
}

#[test]
fn conversions() {
    silent("select b from t where id = '5'");
    silent("select b from t where n = 'n5'");
    silent("select b from t where s like 's12%'");
    silent("select b from t where upper(s) = 'X'");
    silent("select b from t where ts = date '2026-01-05'");
    for sql in [
        "k = 5",
        "k = N'k5'",
        "d = timestamp '2026-01-05 00:00:00'",
        "d > ts",
    ] {
        let sql = format!("select b from t where {sql}");
        assert_eq!(codes(&sql), ["full-scan", "converted-column"], "{sql}");
    }
    assert_eq!(
        codes("select b from t where trunc(d) = date '2026-01-05'"),
        ["full-scan", "wrapped-column"]
    );
}

#[test]
fn what_is_rejected() {
    assert!(codes("select id, k from t group by id").contains(&"arbitrary-value"));
    // What a condition fixes can be sorted by, but not selected.
    silent("select g, count(*) n from t where a = 2 group by g order by a");
    assert_eq!(
        codes("select g, a, count(*) n from t where a = 2 group by g"),
        ["arbitrary-value"]
    );
    assert_eq!(codes("insert into c values (1, 1)"), ["missing-value"]);
    assert_eq!(codes("insert into c (id) values (1)"), ["missing-value"]);
    silent("insert into c (id, t_id) values (1, 1)");
    assert_eq!(
        codes("insert into t (id, g, k, d, v) values (1, 1, 'k', sysdate, 1)"),
        ["generated-column"]
    );
    assert_eq!(codes("update vg set n = 1"), ["read-only-view"]);
    silent("select n from vg where g = 7");
}

#[test]
fn outer_joins_in_the_old_way() {
    let both = |old: &str, new: &str| {
        let (old, new) = (codes(old), codes(new));
        assert_eq!(old, new);
        old
    };
    assert!(
        both(
            "select t.k from t, c where c.t_id(+) = t.id and t.g = 7",
            "select t.k from t left join c on c.t_id = t.id where t.g = 7",
        )
        .is_empty()
    );
    assert!(
        both(
            "select t.k from t, c where c.t_id(+) = t.id and t.g = 7 and c.name = 'x'",
            "select t.k from t left join c on c.t_id = t.id where t.g = 7 and c.name = 'x'",
        )
        .contains(&"outer-join-nullified")
    );
    // One hangs on the other, whatever the order of the text.
    silent("select t.k from t, c a, c b where b.id(+) = a.t_id and a.t_id(+) = t.id and t.g = 7");
    silent("select t.k from t, c where c.t_id(+) = t.id and c.name(+) = 'x' and t.g = 7");
}

#[test]
fn trees() {
    let tree = |child: &str| {
        format!("select id, level from c start with id = 1 connect by nocycle prior id = {child}")
    };
    silent(&tree("t_id"));
    assert_eq!(codes(&tree("length(name)"))[0], "full-scan");
    silent("select id from c start with id = 9 connect by id = prior t_id");
    silent("select level from dual connect by level <= 10");
    let with = "with r (id) as (select id from c where id = 1 union all select c.id from c join r on c.t_id = r.id) select id from r fetch first 5 rows only";
    silent(with);
}

#[test]
fn recorded_statements() {
    let log = r#"{"sql":"SELECT id FROM t WHERE g = :1"}
{"sql":"SELECT id FROM t WHERE g = :1"}
{"sql":"SELECT table_name FROM user_tables"}
{"sql":"select sys_context('userenv', 'current_schema') from dual"}
{"sql":"SELECT 1 FROM user_profiles"}"#;
    let found = collect(&[log.to_string()], &ORACLE).queries;
    assert_eq!(
        found,
        [
            "SELECT 1 FROM user_profiles",
            "SELECT id FROM t WHERE g = :1"
        ]
    );
}
