//! What `weir migration` says. `scripts/fuzz_migration.py` compares the rules
//! with real servers, so these are only the cases around them.

use weir::ignore::Ignores;
use weir::migration::Migrations;
use weir::rules::{MARIADB, MYSQL, POSTGRESQL, Rules, SQLITE};

const T: &str = "create table t (id int primary key, a int, s varchar(20), d int not null);
    create table p (id int primary key);";

fn codes(schema: &str, rules: &'static Rules, sql: &str) -> Vec<&'static str> {
    let ignores = Ignores::default();
    let mut migrations = Migrations::new(schema, rules, &ignores).unwrap();
    let found = migrations.read(sql, "m.sql").unwrap();
    let problems = found.into_iter().flat_map(|f| f.problems);
    problems.map(|d| d.code).collect()
}

fn mysql(sql: &str) -> Vec<&'static str> {
    codes(T, &MYSQL, sql)
}

fn postgres(sql: &str) -> Vec<&'static str> {
    codes(T, &POSTGRESQL, sql)
}

#[test]
fn new_tables_have_no_users() {
    let new = "create table n (id int primary key, a int);";
    assert!(mysql(&format!("{new} alter table n modify a bigint")).is_empty());
    assert!(postgres(&format!("{new} create index i on n (a)")).is_empty());
    // It is there already, so nothing is made.
    let known = "create table if not exists t (id int); alter table t modify a bigint";
    assert_eq!(mysql(known), ["blocks-writes"]);
}

#[test]
fn follows_names_and_columns() {
    for sql in [
        "alter table t rename to x; alter table x modify a bigint",
        "rename table t to x; alter table x modify a bigint",
        "alter table t change a b int; alter table t modify b bigint",
        "alter table t rename column a to b; alter table t modify b bigint",
        "alter table shop.t modify column `a` bigint",
    ] {
        assert_eq!(mysql(sql), ["blocks-writes"], "{sql}");
    }
    // The first makes it a bigint, so the second changes nothing.
    let twice = "alter table t modify a bigint; alter table t modify a bigint";
    assert_eq!(mysql(twice), ["blocks-writes"]);
    let swapped = "create table n (id int); drop table t; alter table n rename to t; alter table t engine=myisam";
    assert!(mysql(swapped).is_empty());
    let renamed = "alter table t rename a to b; alter table t alter b type bigint";
    assert_eq!(postgres(renamed), ["blocks-table"]);
}

#[test]
fn unchecked_foreign_keys_are_quick() {
    let key = "alter table t add foreign key (a) references p (id)";
    assert_eq!(mysql(key), ["blocks-writes"]);
    assert!(mysql(&format!("set foreign_key_checks = 0; {key}")).is_empty());
    let again = format!("set session foreign_key_checks=0; set foreign_key_checks=1; {key}");
    assert_eq!(mysql(&again), ["blocks-writes"]);
}

#[test]
fn proven_columns_need_no_search() {
    let set = "alter table t alter column a set not null";
    assert_eq!(postgres(set), ["blocks-table"]);
    let check = "alter table t add constraint c check (a is not null) not valid;";
    let validate = "alter table t validate constraint c;";
    assert!(postgres(&format!("{check} {validate} {set}")).is_empty());
    // Old rows have not been looked at.
    assert_eq!(postgres(&format!("{check} {set}")), ["blocks-table"]);
    // It is NOT NULL already.
    assert!(postgres("alter table t alter column d set not null").is_empty());
}

#[test]
fn required_columns_fail_on_rows() {
    let add = "alter table t add column x int not null";
    assert_eq!(postgres(add), ["fails-on-rows"]);
    assert!(postgres(&format!("{add} default 0")).is_empty());
    // MySQL takes 0 for a number, but has no date to take.
    assert!(mysql(add).is_empty());
    let date = "alter table t add column x datetime not null";
    assert_eq!(mysql(date), ["fails-on-rows", "rebuilds-table"]);
    assert!(mysql(&format!("{date} default current_timestamp")).is_empty());
}

#[test]
fn writes_to_every_row() {
    for sql in ["update t set a = 1", "delete from t"] {
        assert_eq!(mysql(sql), ["writes-every-row"], "{sql}");
        assert_eq!(postgres(sql), ["writes-every-row"], "{sql}");
    }
    for sql in [
        "update t set a = 1 where a is null",
        "update t join p on p.id = t.a set t.a = 1",
        "delete from t limit 100",
        "create table n (id int); insert into n select id from t; update n set id = 1",
        "update elsewhere set a = 1",
    ] {
        assert!(mysql(sql).is_empty(), "{sql}");
    }
}

#[test]
fn versions_of_mariadb_differ() {
    let sql = "alter table t modify a bigint";
    let dump = |version: &str| format!("-- Server version\t{version}\n{T}");
    for (version, expected) in [
        ("10.11.8-MariaDB-ubu2204", "blocks-writes"),
        ("11.1.2-MariaDB", "blocks-writes"),
        ("11.4.2-MariaDB", "rebuilds-table"),
        ("12.0.1-MariaDB", "rebuilds-table"),
    ] {
        assert_eq!(
            codes(&dump(version), &MARIADB, sql),
            [expected],
            "{version}"
        );
    }
}

#[test]
fn undo_parts_are_left_out() {
    let sql =
        "-- +goose Up\ncreate table n (id int);\n-- +goose Down\nalter table t modify a bigint;";
    assert!(mysql(sql).is_empty());
}

#[test]
fn what_ran_before_is_skipped() {
    let ignores = Ignores::default();
    let mut migrations = Migrations::new(T, &MYSQL, &ignores).unwrap();
    // Each side of a comparison has a database of its own.
    migrations
        .know("alter table base.t modify a bigint;")
        .unwrap();
    let sql = "ALTER TABLE branch.t MODIFY a bigint; alter table branch.t modify s varchar(99);";
    let found = migrations.read(sql, "m.sql").unwrap();
    assert_eq!(found.len(), 1);
    assert!(found[0].sql.contains("varchar(99)"));
}

#[test]
fn can_be_ignored() {
    let text = "[[ignore]]\ntables = ['t']\nproblems = ['blocks-writes']\nreason = '50 rows'";
    let ignores = Ignores::read(text, &MYSQL).unwrap();
    let mut migrations = Migrations::new(T, &MYSQL, &ignores).unwrap();
    let found = migrations.read("alter table t modify a bigint", "m.sql");
    let found = found.unwrap();
    assert_eq!(found[0].problems[0].ignored.as_deref(), Some("50 rows"));
}

#[test]
fn unknown_columns_and_databases_are_told() {
    let found = mysql("alter table t modify nothing bigint");
    assert_eq!(found, ["not-understood"]);
    let ignores = Ignores::default();
    assert!(Migrations::new(T, &SQLITE, &ignores).is_err());
}

#[test]
fn a_folder_is_read_in_order() {
    let folder = std::env::temp_dir().join(format!("weir-migrations-{}", std::process::id()));
    std::fs::create_dir_all(folder.join("db")).unwrap();
    let write = |name: &str, text: &str| std::fs::write(folder.join(name), text).unwrap();
    write("schema.sql", T);
    write("db/V10__type.sql", "alter table t modify b bigint;");
    write("db/V9__name.sql", "alter table t rename column a to b;");
    write("db/U10__undo.sql", "alter table t modify s text;");
    write("db/11_x.down.sql", "alter table t modify s text;");
    let run = |more: &[&str]| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_weir"));
        command.args(["migration", "--schema", "schema.sql", "db"]);
        let output = command.args(more).current_dir(&folder).output().unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        (text, output.status.code().unwrap())
    };
    let ((text, code), (_, strict)) = (run(&[]), run(&["--strict"]));
    std::fs::remove_dir_all(&folder).unwrap();
    assert!(
        text.contains("V10__type.sql:1")
            && text.ends_with("1 statement gets in the way of others\n")
    );
    assert!(!text.contains("undo") && !text.contains("down") && !text.contains("not-understood"));
    assert_eq!((code, strict), (0, 1));
}

#[test]
fn logs_show_migrations() {
    use weir::collect::Collector;
    let log = "2026-12-28T01:00:00.000001Z\t   10 Query\tALTER TABLE t MODIFY s varchar(20)
2026-12-28T01:00:00.000001Z\t   10 Query\tALTER TABLE t MODIFY s varchar(30)
2026-12-28T01:00:00.000001Z\t   10 Query\t/* tool */ create index i on t (a)
2026-12-28T01:00:00.000001Z\t   10 Query\tcreate table flyway_schema_history (id int)
2026-12-28T01:00:00.000001Z\t   10 Query\tselect * from t where id = 1
2026-12-28T01:00:00.000001Z\t   10 Query\tcreate temporary table x (id int)
";
    let mut collector = Collector::new(&MYSQL).with_changes();
    collector.read(log.as_bytes()).unwrap();
    let changes = collector.changes();
    assert_eq!(changes.len(), 3, "{changes:?}");
    assert!(changes[1].ends_with("varchar(30)"));
    assert_eq!(collector.finish().queries.len(), 1);
}
