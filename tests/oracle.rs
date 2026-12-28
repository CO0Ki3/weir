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

// The rest are cases that a review found, each confirmed on the server.

/// Written by `scripts/oracle-schema.sql`.
const ODD: &str = include_str!("dumps/odd-oracle.sql");

fn codes_in(schema: &str, sql: &str) -> Vec<&'static str> {
    let catalog = Catalog::read(schema, &ORACLE).unwrap();
    let statements = lower_script(sql, "q.sql", &catalog).unwrap();
    analyze(&statements[0], &catalog)
        .iter()
        .map(|d| d.code)
        .collect()
}

fn odd(sql: &str) -> Vec<&'static str> {
    codes_in(ODD, sql)
}

#[test]
fn marks_of_outer_joins_in_expressions() {
    let sql = |mark: &str| {
        format!(
            "select t.k from t, c, c e where c.t_id(+) = t.id and {mark} = c.name and e.id(+) = t.id and t.g = 7"
        )
    };
    for mark in [
        "substr(e.name(+), 1, 3)",
        "trim(e.name(+))",
        "case when e.name(+) = 'x' then 'a' end",
    ] {
        assert!(
            !codes(&sql(mark)).contains(&"outer-join-nullified"),
            "{mark}"
        );
    }
    silent(
        "select t.k from t, (select c.t_id from c, t z where z.id = c.t_id) x where x.t_id(+) = t.id and t.g = 7",
    );
}

#[test]
fn what_the_server_fills_in() {
    assert!(odd("insert into ct (nm) values ('a')").is_empty());
    assert!(odd("insert into a6 (id, x) values (1, xmltype('<a/>'))").is_empty());
    assert!(odd("insert into idb (id, nm) values (5, 'a')").is_empty());
    assert!(odd("insert into ida (nm) values ('a')").is_empty());
    assert_eq!(
        odd("insert into ida (id, nm) values (5, 'a')"),
        ["generated-column"]
    );
}

#[test]
fn groups() {
    for sql in [
        "select g, stats_mode(k) from t group by g",
        "select g, approx_median(a) from t group by g",
        "select g, count(*) from t where 'x' = s group by g order by s",
        "select g, count(*) from t where s in ('x') group by g order by s",
    ] {
        silent(sql);
    }
    assert_eq!(
        codes("select g, count(*) from t where s = 'x' group by cube (g) order by s"),
        ["arbitrary-value"]
    );
}

#[test]
fn keys_and_their_indexes() {
    // Rows can repeat a key that was never validated.
    assert!(odd("select id from a3 group by id").is_empty());
    assert_eq!(
        odd("select v from a2 order by id fetch first 5 rows only"),
        ["limit-not-bounding"]
    );
    assert!(odd("select v from a2 where id = 5").is_empty());
    assert!(
        odd("select id from a4 where id > 5 order by id, cr fetch first 5 rows only").is_empty()
    );
}

#[test]
fn indexes_on_expressions() {
    for (sql, index) in [
        (
            "select id from f where trunc(d, 'MM') = date '2026-01-01'",
            "F_M",
        ),
        ("select id from f where b is null", "F_B"),
        (
            "select s from f where case when v = 1 then id end = 5",
            "F_C",
        ),
    ] {
        assert!(odd(sql).is_empty(), "{sql}: {:?}", odd(sql));
        let lines = ODD
            .lines()
            .filter(|l| !l.contains(&format!("INDEX \"{index}\"")));
        let without: String = lines.map(|l| format!("{l}\n")).collect();
        assert!(codes_in(&without, sql).contains(&"full-scan"), "{sql}");
    }
}

#[test]
fn more_conversions() {
    for sql in [
        "select id from f where s in (select v from n)",
        "select id from f where s = (select v from n where id = 5)",
        "select id from f where d >= to_timestamp('2026-01-01', 'YYYY-MM-DD')",
        "select id from f where d > current_timestamp",
        "select id from f where ts > systimestamp - interval '7' day",
    ] {
        let found = odd(sql);
        assert!(
            found.contains(&"converted-column") && found.contains(&"full-scan"),
            "{sql}: {found:?}"
        );
    }
    assert!(odd("select id from f where ts > localtimestamp - interval '7' day").is_empty());
    assert!(odd("select id from f where d > sysdate - 7").is_empty());
    assert!(odd("select id from f where c = 'x' and id = 1").contains(&"type-mismatch"));
    assert!(odd("select id from f where c like 'x%' and id = 1").is_empty());
}

#[test]
fn application_statements_are_kept() {
    let kept = [
        "insert into ev (id, nm) select 1, 'a' from dual",
        "select (select count(*) from ev where nm = 'q') n from dual",
        "select id from ev where status = 'a' union all select 1 from dual",
        "select id, all_day from ev where id = 1",
    ];
    let line = |sql: &&str| serde_json::json!({ "sql": sql }).to_string();
    let log: Vec<String> = kept.iter().map(line).collect();
    assert_eq!(
        collect(&[log.join("\n")], &ORACLE).queries.len(),
        kept.len()
    );
}

#[test]
fn common_forms() {
    assert!(odd("select id from ro where id = 1").is_empty());
    assert_eq!(odd("update ro set v = 1 where id = 1"), ["read-only-view"]);
    for sql in [
        r"select k from t where s like translate(:arg0 using nchar_cs) escape translate('\' using nchar_cs)",
        "select prior name, level from c start with id = 1 connect by prior id = t_id",
        "select x.id from (select id, t_id from c) x start with x.id = 1 connect by prior x.id = x.t_id",
        "select first_value(a ignore nulls) over (order by id) from t where g = 1",
        "select json_object('id' value id, 'g' value g) from t where g = 1",
        "select k from t where k = any ('x', 'y')",
        "select k from t where g = 1 and a ^= 2",
        "select k from t as of timestamp systimestamp - interval '5' minute where g = 1",
        "select k from t as of scn 12345 where g = 1",
        "select xmlelement(e, k) from t where g = 1",
    ] {
        silent(sql);
    }
}
