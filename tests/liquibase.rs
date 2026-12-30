//! Changelogs of Liquibase. `scripts/fuzz_liquibase.py` compares single changes with the
//! SQL that Liquibase 5 writes. What several files do was seen in the same way.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use weir::catalog::Catalog;
use weir::changelog;
use weir::liquibase::{History, follow};
use weir::replay::Replay;
use weir::rules::{MARIADB, MYSQL, POSTGRESQL, Rules};

/// A folder that is gone in the end.
struct Folder(PathBuf);

impl Folder {
    fn new(files: &[(&str, &str)]) -> Folder {
        static NUMBER: AtomicU32 = AtomicU32::new(0);
        let number = NUMBER.fetch_add(1, Ordering::Relaxed);
        let path = format!("weir-liquibase-{}-{number}", std::process::id());
        let folder = Folder(std::env::temp_dir().join(path));
        for (name, text) in files {
            let path = folder.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        folder
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn xml(sets: &str) -> String {
    let space = "http://www.liquibase.org/xml/ns/dbchangelog";
    format!(
        "<?xml version=\"1.0\"?>\n<databaseChangeLog xmlns=\"{space}\">\n{sets}\n</databaseChangeLog>"
    )
}

fn set(id: &str, more: &str, changes: &str) -> String {
    format!("<changeSet id=\"{id}\" author=\"a\" {more}>{changes}</changeSet>\n")
}

fn table(name: &str) -> String {
    format!("<sql>create table {name} (id int)</sql>")
}

fn read(
    folder: &Folder,
    file: &str,
    rules: &'static Rules,
    contexts: &[&str],
) -> Result<(Catalog, Vec<String>), String> {
    let contexts: Vec<String> = contexts.iter().map(|c| c.to_string()).collect();
    let mut replay = Replay::new(rules)?;
    let mut history = History::default();
    let sets = changelog::read(&folder.0.join(file), rules, &contexts)?;
    follow(&sets, rules, &mut replay, &mut history)?;
    Ok((Catalog::read(&replay.script()?, rules)?, history.notes()))
}

fn tables(files: &[(&str, &str)], rules: &'static Rules, contexts: &[&str]) -> Vec<String> {
    let (catalog, _) = read(&Folder::new(files), files[0].0, rules, contexts).unwrap();
    catalog.tables().map(|(n, _)| n.clone()).collect()
}

fn error(files: &[(&str, &str)]) -> String {
    error_in(files, files[0].0)
}

fn error_in(files: &[(&str, &str)], file: &str) -> String {
    let folder = Folder::new(files);
    let error = read(&folder, file, &MYSQL, &[]).unwrap_err();
    let folder = folder.0.display().to_string().replace('\\', "/");
    error.replace(&format!("{folder}/"), "")
}

#[test]
fn contexts_choose_change_sets() {
    let expressions = [
        "x",
        "!x",
        "x and y",
        "x or y",
        "y, x",
        "not y",
        "(x or y) and !z",
        "X",
        "",
    ];
    let sets = expressions.iter().enumerate();
    let sets = sets.map(|(i, c)| {
        set(
            &i.to_string(),
            &format!("context=\"{c}\""),
            &table(&format!("c{i}")),
        )
    });
    let log = xml(&sets.collect::<String>());
    let files = [("log.xml", log.as_str())];
    assert_eq!(
        tables(&files, &MYSQL, &["x"]),
        ["c0", "c3", "c4", "c5", "c6", "c7", "c8"]
    );
    assert_eq!(tables(&files, &MYSQL, &[]).len(), 9);
}

#[test]
fn databases_choose_change_sets() {
    let lists = [
        "mysql",
        "mysql,postgresql",
        "!mysql",
        "mariadb",
        "all",
        "none",
        "!mysql,!oracle",
        "MySQL",
    ];
    let sets = lists.iter().enumerate();
    let sets = sets.map(|(i, d)| {
        set(
            &i.to_string(),
            &format!("dbms=\"{d}\""),
            &table(&format!("d{i}")),
        )
    });
    let log = xml(&sets.collect::<String>());
    let files = [("log.xml", log.as_str())];
    assert_eq!(tables(&files, &MYSQL, &[]), ["d0", "d1", "d4", "d7"]);
    assert_eq!(tables(&files, &MARIADB, &[]), ["d2", "d3", "d4", "d6"]);
    assert_eq!(tables(&files, &POSTGRESQL, &[]), ["d1", "d2", "d4", "d6"]);
}

#[test]
fn the_first_property_counts() {
    let log = xml(&format!(
        "<property name=\"t\" value=\"pg\" dbms=\"postgresql\"/><property name=\"t\" value=\"any\"/><property name=\"t\" value=\"late\"/>
        <include file=\"sub/a.xml\"/>{}",
        set("1", "", &table("${t}_1"))
    ));
    let own =
        "<property name=\"p\" value=\"own\" global=\"false\"/><property name=\"g\" value=\"all\"/>";
    let sub = xml(&(own.to_string() + &set("2", "", &table("${p}_${g}"))));
    let files = [("log.xml", log.as_str()), ("sub/a.xml", &sub)];
    assert_eq!(tables(&files, &MYSQL, &[]), ["any_1", "own_all"]);
    assert_eq!(tables(&files, &POSTGRESQL, &[]), ["own_all", "pg_1"]);
    let unknown = xml(&set("1", "", &table("${missing}")));
    assert!(
        error(&[("log.xml", &unknown)]).starts_with("log.xml: line 3: the value of `${missing}`")
    );
}

#[test]
fn included_files_run_by_their_path() {
    let log = xml("<includeAll path=\"all\" relativeToChangelogFile=\"true\"/>");
    let mut files = vec![("log.xml".to_string(), log)];
    for name in ["b.xml", "a.xml", "10.xml", "9.xml", "sub/a.xml"] {
        let table = table(&format!("t_{}", name.replace(['/', '.'], "_")));
        files.push((format!("all/{name}"), xml(&set("1", "", &table))));
    }
    files.push((
        "all/x.sql".into(),
        "create table plain (id int);\ncreate table more (id int);".into(),
    ));
    files.push(("all/readme.txt".into(), "hello".into()));
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(n, t)| (n.as_str(), t.as_str()))
        .collect();
    let folder = Folder::new(&files);
    let sets = changelog::read(&folder.0.join("log.xml"), &MYSQL, &[]).unwrap();
    let order: Vec<&str> = sets.iter().map(|s| s.key.2.as_str()).collect();
    assert_eq!(
        order,
        [
            "all/10.xml",
            "all/9.xml",
            "all/a.xml",
            "all/b.xml",
            "all/sub/a.xml",
            "all/x.sql"
        ]
    );
    assert_eq!(tables(&files, &MYSQL, &[]).len(), 7);
}

/// Spring starts paths at the class path, which is a folder around the changelog.
#[test]
fn paths_can_start_further_up() {
    let log = xml(
        "<include file=\"classpath:db/changelog/one.yaml\"/><include file=\"/db/changelog/sub/two.xml\"/>",
    );
    let one = "databaseChangeLog:\n  - changeSet: { id: 1, author: a, changes: [ { sql: create table one (id int) } ] }";
    let two = xml(&set(
        "2",
        "",
        "<sqlFile path=\"three.sql\" relativeToChangelogFile=\"true\"/>",
    ));
    let folder = Folder::new(&[
        ("res/db/changelog/log.xml", &log),
        ("res/db/changelog/one.yaml", one),
        ("res/db/changelog/sub/two.xml", &two),
        (
            "res/db/changelog/sub/three.sql",
            "-- hi\ncreate table three (id int);\ninsert into three values (1);",
        ),
    ]);
    let (catalog, _) = read(&folder, "res/db/changelog/log.xml", &MYSQL, &[]).unwrap();
    assert_eq!(
        catalog
            .tables()
            .map(|(n, _)| n.as_str())
            .collect::<Vec<_>>(),
        ["one", "three"]
    );
    let missing = xml("<include file=\"nowhere.xml\"/>");
    assert_eq!(
        error(&[("log.xml", &missing)]),
        "log.xml: line 3: `nowhere.xml` is not there, nor in a folder around the changelog"
    );
}

#[test]
fn preconditions_ask_the_schema() {
    let when = |id: &str, then: &str, condition: &str, name: &str| {
        let conditions = format!("<preConditions onFail=\"{then}\">{condition}</preConditions>");
        set(id, "", &(conditions + &table(name)))
    };
    let log = xml(&[
        set("0", "", "<createTable tableName=\"t\"><column name=\"id\" type=\"int\"><constraints primaryKey=\"true\"/></column></createTable>"),
        when("1", "MARK_RAN", "<not><tableExists tableName=\"T\"/></not>", "no_1"),
        when("2", "MARK_RAN", "<columnExists tableName=\"t\" columnName=\"id\"/><primaryKeyExists tableName=\"t\"/>", "yes_2"),
        when("3", "CONTINUE", "<or><dbms type=\"oracle\"/><indexExists indexName=\"i\"/></or>", "no_3"),
        when("4", "MARK_RAN", "<sqlCheck expectedResult=\"0\">select count(*) from x</sqlCheck>", "yes_4"),
        when("5", "WARN", "<dbms type=\"oracle\"/>", "yes_5"),
    ]
    .concat());
    let folder = Folder::new(&[("log.xml", &log)]);
    let (catalog, assumed) = read(&folder, "log.xml", &MYSQL, &[]).unwrap();
    let names: Vec<&str> = catalog.tables().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["t", "yes_2", "yes_4", "yes_5"]);
    // Only a server could count rows.
    assert_eq!(assumed.len(), 1, "{assumed:?}");
    let halt = xml(&when("1", "HALT", "<tableExists tableName=\"t\"/>", "x"));
    assert!(error(&[("log.xml", &halt)]).contains("line 3: the preconditions do not hold"));
}

const FORMATTED: &str = "--liquibase formatted sql
--property name:late value:zed
--changeset bob:1 dbms:mysql
create table s1 (id int);
create table s2 (id int, c varchar(10) default 'a;b');
--rollback drop table s1;

--changeset bob:2 context:x endDelimiter://
create table s3 (id int)//
create table ${late} (id int)//
--changeset \"bob b\":\"4 x\" runOnChange:true
--comment: hi there
--preconditions onFail:MARK_RAN
--precondition-table-exists table:s1
create table s4 (id int);
";

#[test]
fn sql_can_be_a_changelog() {
    let files = [("log.sql", FORMATTED)];
    assert_eq!(
        tables(&files, &MYSQL, &["x"]),
        ["s1", "s2", "s3", "s4", "zed"]
    );
    assert_eq!(tables(&files, &MYSQL, &["y"]), ["s1", "s2", "s4"]);
    assert_eq!(tables(&files, &POSTGRESQL, &["x"]), ["s3", "zed"]);
}

#[test]
fn statements_can_be_edited() {
    let edit = "<createTable tableName=\"t\"><column name=\"id\" type=\"int\"/></createTable>
        <modifySql dbms=\"mysql\"><replace replace=\"INT\" with=\"BIGINT\"/><append value=\" engine=MyISAM\"/></modifySql>";
    let log = xml(&set("1", "", edit));
    let (catalog, _) = read(&Folder::new(&[("log.xml", &log)]), "log.xml", &MYSQL, &[]).unwrap();
    let table = catalog.table("t").unwrap();
    assert!(table.myisam && table.column("id").unwrap().data_type == "bigint");
}

/// As Liquibase does it, which surprises many.
#[test]
fn a_new_type_loses_not_null_on_mysql() {
    let changes = "<createTable tableName=\"t\"><column name=\"a\" type=\"varchar(20)\" defaultValue=\"x\"><constraints nullable=\"false\"/></column></createTable>
        <modifyDataType tableName=\"t\" columnName=\"a\" newDataType=\"varchar(40)\"/>";
    let log = xml(&set("1", "", changes));
    let required = |rules| {
        let (catalog, _) = read(&Folder::new(&[("log.xml", &log)]), "log.xml", rules, &[]).unwrap();
        !catalog.table("t").unwrap().column("a").unwrap().nullable
    };
    assert!(!required(&MYSQL));
    assert!(required(&POSTGRESQL));
}

#[test]
fn yaml_can_repeat_parts() {
    let log = "databaseChangeLog:
  - changeSet:
      id: 1
      author: a
      changes:
        - createTable:
            tableName: t
            columns: &both
              - column: { name: id, type: int }
              - column:
                  name: a
                  type: varchar(5)
        - createTable:
            tableName: u
            columns: *both
        - sql:
            sql: |
              create table v (id int);
              create table w (id int);
";
    assert_eq!(
        tables(&[("log.yaml", log)], &MYSQL, &[]),
        ["t", "u", "v", "w"]
    );
}

#[test]
fn mistakes_name_their_place() {
    let other = xml(&("\n".to_string() + &set("1", "", "\n<ownChange a=\"b\"/>")));
    assert!(
        error(&[("log.xml", &other)])
            .starts_with("log.xml: line 5: the change `ownChange` is not known")
    );
    let include = xml("<include file=\"b.xml\"/>");
    let wrong = xml(&set("1", "", "<dropTable tableName=\"t\"/>"));
    assert!(
        error(&[("a.xml", &include), ("b.xml", &wrong)])
            .starts_with("b.xml: line 3: table `t` is not known")
    );
    let itself = xml("<include file=\"log.xml\"/>");
    assert_eq!(
        error(&[("log.xml", &itself)]),
        "log.xml: it includes itself"
    );
    let mapper = "<mapper namespace=\"x\"/>";
    assert_eq!(
        error(&[("log.xml", mapper)]),
        "log.xml: there is no databaseChangeLog in it"
    );
}

/// Only the new change set is reported, on its line in the changelog.
#[test]
fn change_sets_that_ran_before_are_known() {
    let first = set(
        "1",
        "",
        "<createTable tableName=\"t\"><column name=\"id\" type=\"int\"/></createTable><createIndex tableName=\"t\" indexName=\"i\"><column name=\"id\"/></createIndex>",
    );
    let second = set(
        "2",
        "",
        "\n\n<modifyDataType tableName=\"t\" columnName=\"id\" newDataType=\"bigint\"/>",
    );
    let folder = Folder::new(&[
        ("base/db/log.xml", &xml(&first)),
        ("db/log.xml", &xml(&(first.clone() + &second))),
    ]);
    let run = |arguments: &[&str]| {
        let done = Command::new(env!("CARGO_BIN_EXE_weir"))
            .args(arguments)
            .current_dir(&folder.0)
            .output()
            .unwrap();
        String::from_utf8(done.stdout).unwrap() + &String::from_utf8(done.stderr).unwrap()
    };
    let found = run(&["migration", "--schema", "base/db/log.xml", "db/log.xml"]);
    assert!(
        found.starts_with(
            "db/log.xml:6\n  ALTER TABLE `t` MODIFY `id` BIGINT\nwarning[blocks-writes]"
        ),
        "{found}"
    );
    assert!(
        found.ends_with("1 statement gets in the way of others\n"),
        "{found}"
    );
    let found = run(&[
        "diff",
        "--before",
        "base/db/log.xml",
        "--after",
        "db/log.xml",
    ]);
    assert!(
        found.contains("column t.id changed from int to bigint"),
        "{found}"
    );
}

#[test]
fn json_is_the_same_as_yaml() {
    let json = r#"{"databaseChangeLog": [{"changeSet": {"id": "1", "author": "a", "changes": [
        {"createTable": {"tableName": "t", "columns": [{"column": {"name": "id", "type": "int", "constraints": {"primaryKey": true}}}]}}]}}]}"#;
    let folder = Folder::new(&[("log.json", json)]);
    let (catalog, _) = read(&folder, "log.json", &MYSQL, &[]).unwrap();
    let keys: BTreeMap<_, _> = catalog
        .tables()
        .map(|(n, t)| (n, t.primary().is_some()))
        .collect();
    assert_eq!(
        keys.into_iter().collect::<Vec<_>>(),
        [(&"t".to_string(), true)]
    );
}

/// Runs `weir migration` with an old changelog, and returns where problems are.
fn new_problems(
    old: &[(&str, &str)],
    new: &[(&str, &str)],
    arguments: &[&str],
) -> (Vec<String>, String) {
    let file = new[0].0;
    let old: Vec<(String, &str)> = old.iter().map(|(n, t)| (format!("old/{n}"), *t)).collect();
    let mut files: Vec<(&str, &str)> = old.iter().map(|(n, t)| (n.as_str(), *t)).collect();
    files.extend(new);
    let folder = Folder::new(&files);
    let done = Command::new(env!("CARGO_BIN_EXE_weir"))
        .args(["migration", "--schema", &format!("old/{file}"), file])
        .args(arguments)
        .current_dir(&folder.0)
        .output()
        .unwrap();
    let out = String::from_utf8(done.stdout).unwrap();
    let places = out
        .lines()
        .filter(|l| l.contains(".sql:") || l.contains(".xml:"));
    (
        places.map(String::from).collect(),
        String::from_utf8(done.stderr).unwrap(),
    )
}

const LONGER: &str = "alter table t modify a varchar(300)";

/// `generateChangeLog` writes authors such as `kim (generated)`.
#[test]
fn authors_can_have_spaces() {
    let first = "-- liquibase formatted sql\n-- changeset kim (generated):1700000000000-1\ncreate table t (id int, a varchar(20));\n";
    let more = format!(
        "{first}-- changeset kim (generated):1700000000001-1 dbms:mysql\n{LONGER};\n-- changeset kim (generated):3 dbms:oracle\ndrop table t;\n"
    );
    let (places, _) = new_problems(&[("log.sql", first)], &[("log.sql", &more)], &[]);
    assert_eq!(places, ["log.sql:5"]);
}

#[test]
fn some_change_sets_run_again() {
    let start = set("1", "", "<sql>create table t (id int, a varchar(20))</sql>");
    let log = |more: &str, sql: &str| {
        xml(&(start.clone() + &set("2", more, &format!("<sql>{sql}</sql>"))))
    };
    let run = |more: &str, old: &str, new: &str| {
        new_problems(
            &[("log.xml", &log(more, old))],
            &[("log.xml", &log(more, new))],
            &[],
        )
    };
    assert_eq!(
        run("runOnChange=\"true\"", "select 1", LONGER).0,
        ["log.xml:4"]
    );
    assert!(run("runOnChange=\"true\"", LONGER, LONGER).0.is_empty());
    assert_eq!(
        run(
            "runAlways=\"true\"",
            "update t set id = 1",
            "update t set id = 1"
        )
        .0,
        ["log.xml:4"]
    );
    let (places, said) = run("", "select 1", LONGER);
    assert!(
        places.is_empty() && said.contains("log.xml: line 4: this change set ran before"),
        "{said}"
    );
}

/// The path of a file on the class path does not depend on where the project is.
#[test]
fn files_beside_the_changelog_keep_their_name() {
    let log = xml(
        "<include file=\"common/c.xml\"/><include file=\"../up/d.xml\" relativeToChangelogFile=\"true\"/>",
    );
    let table = |name: &str| {
        xml(&set(
            name,
            "",
            &format!(
                "<sql>create table {name} (id int, a varchar(20)); create index i_{name} on {name} (id)</sql>"
            ),
        ))
    };
    let (c, d) = (table("c"), table("d"));
    let files = [
        ("res/db/log.xml", log.as_str()),
        ("res/common/c.xml", &c),
        ("res/up/d.xml", &d),
    ];
    assert!(new_problems(&files, &files, &[]).0.is_empty());
    let moved = xml("<include file=\"new/c.xml\" logicalFilePath=\"common/c.xml\"/>");
    let old = xml("<include file=\"common/c.xml\"/>");
    let (places, _) = new_problems(
        &[("log.xml", &old), ("common/c.xml", &c)],
        &[("log.xml", &moved), ("new/c.xml", &c)],
        &[],
    );
    assert!(places.is_empty(), "{places:?}");
}

#[test]
fn problems_in_a_file_of_sql_are_there() {
    let start = set("1", "", "<sql>create table t (id int, a varchar(20))</sql>");
    let more = start.clone() + &set("2", "", "<sqlFile path=\"s.sql\"/>");
    let sql = format!("-- one\n\n\nselect 1;\n{LONGER};\n");
    let (places, _) = new_problems(
        &[("log.xml", &xml(&start))],
        &[("log.xml", &xml(&more)), ("s.sql", &sql)],
        &[],
    );
    assert_eq!(places, ["./s.sql:5"]);
}

fn column(log: &str, file: &str, rules: &'static Rules, name: &str) -> weir::catalog::Column {
    let (catalog, _) = read(&Folder::new(&[(file, log)]), file, rules, &[]).unwrap();
    catalog.table("t").unwrap().column(name).unwrap().clone()
}

#[test]
fn yes_and_no_have_many_forms() {
    let yaml = "databaseChangeLog:
  - changeSet:
      id: 1
      author: a
      changes:
        - createTable:
            tableName: t
            columns:
              - column: { name: a, type: int, autoIncrement: yes, constraints: { primaryKey: yes, nullable: no } }
              - column: { name: c, type: int, constraints: { nullable: off, unique: on } }
";
    let folder = Folder::new(&[("log.yaml", yaml)]);
    let (catalog, _) = read(&folder, "log.yaml", &MYSQL, &[]).unwrap();
    let table = catalog.table("t").unwrap();
    assert!(table.columns.iter().all(|c| !c.nullable) && table.columns[0].auto_increment);
    assert_eq!(table.indexes.iter().filter(|i| i.unique).count(), 2);
    let log = xml(&set(
        "1",
        "",
        "<createTable tableName=\"t\"><column name=\"a\" type=\"int\"><constraints nullable=\"0\"/></column></createTable>",
    ));
    assert!(!column(&log, "log.xml", &MYSQL, "a").nullable);
}

/// People write NOT NULL behind the type, because it is lost otherwise.
#[test]
fn what_follows_a_type_stays_with_some() {
    let log = |kind: &str| {
        let table =
            "<createTable tableName=\"t\"><column name=\"a\" type=\"varchar(20)\"/></createTable>";
        xml(&set(
            "1",
            "",
            &format!(
                "{table}<modifyDataType tableName=\"t\" columnName=\"a\" newDataType=\"{kind}\"/>"
            ),
        ))
    };
    let of = |kind: &str| column(&log(kind), "log.xml", &MYSQL, "a");
    assert!(!of("varchar(40) NOT NULL").nullable);
    assert_eq!(
        of("varchar(40) COLLATE utf8mb4_bin").collation(),
        Some("utf8mb4_bin")
    );
    assert_eq!(of("int unsigned").data_type, "int unsigned");
    // Liquibase drops it here.
    assert!(of("datetime(6) NOT NULL").nullable);
    assert_eq!(
        column(&log("bpchar(3)"), "log.xml", &POSTGRESQL, "a").data_type,
        "character(3)"
    );
}

#[test]
fn edits_find_the_text_of_liquibase() {
    let changes = |edit: &str| {
        let table = "<createTable tableName=\"t\"><column name=\"a\" type=\"clob\"/><column name=\"n\" type=\"int\"/></createTable>
            <createIndex tableName=\"t\" indexName=\"i\"><column name=\"n\"/></createIndex>";
        xml(&set("1", "", &format!("{table}{edit}")))
    };
    let edit = "<modifySql><replace replace=\"a LONGTEXT\" with=\"a JSON\"/><replace replace=\"t(n)\" with=\"t(n, a)\"/></modifySql>";
    let folder = Folder::new(&[("log.xml", &changes(edit))]);
    let (catalog, _) = read(&folder, "log.xml", &MYSQL, &[]).unwrap();
    let table = catalog.table("t").unwrap();
    assert_eq!(table.column("a").unwrap().data_type, "json");
    assert_eq!(table.indexes[0].parts.len(), 2);
    let edit = "<modifySql context=\"prod\"><replace replace=\"INT\" with=\"BIGINT\"/></modifySql>";
    let kind = |contexts: &[&str]| {
        let folder = Folder::new(&[("log.xml", &changes(edit))]);
        let (catalog, _) = read(&folder, "log.xml", &MYSQL, contexts).unwrap();
        catalog
            .table("t")
            .unwrap()
            .column("n")
            .unwrap()
            .data_type
            .clone()
    };
    assert_eq!(
        (kind(&["test"]), kind(&["prod"])),
        ("int".into(), "bigint".into())
    );
}

#[test]
fn a_whole_changelog_can_have_a_context() {
    let log = xml(&set("1", "", &table("t"))).replace(
        "<databaseChangeLog",
        "<databaseChangeLog contextFilter=\"prod\"",
    );
    let files = [("log.xml", log.as_str())];
    assert!(tables(&files, &MYSQL, &["test"]).is_empty());
    assert_eq!(tables(&files, &MYSQL, &["prod"]), ["t"]);
    let needed = xml(&set("1", "context=\"@test\"", &table("t")));
    let files = [("log.xml", needed.as_str())];
    assert!(tables(&files, &MYSQL, &[]).is_empty());
    assert_eq!(tables(&files, &MYSQL, &["test"]), ["t"]);
}

#[test]
fn a_key_can_take_an_index_that_is_there() {
    let start = "<createTable tableName=\"t\"><column name=\"a\" type=\"int\"/></createTable><createIndex tableName=\"t\" indexName=\"ix\" unique=\"true\"><column name=\"a\"/></createIndex>";
    let start = set("1", "", start);
    let key = "<addUniqueConstraint tableName=\"t\" columnNames=\"a\" constraintName=\"uq\" forIndexName=\"ix\"/>";
    let more = xml(&(start.clone() + &set("2", "", key)));
    let (places, said) = new_problems(
        &[("log.xml", &xml(&start))],
        &[("log.xml", &more)],
        &["--database", "postgresql"],
    );
    // It only waits for its turn.
    assert!(
        places == ["log.xml:4"] && said.is_empty(),
        "{places:?} {said}"
    );
}

#[test]
fn a_changelog_can_be_in_the_current_folder() {
    let log = xml("<include file=\"db/changelog/changes/1.xml\"/>");
    let folder = Folder::new(&[
        ("db/changelog/log.xml", &log),
        (
            "db/changelog/changes/1.xml",
            &xml(&set("1", "", &table("t"))),
        ),
    ]);
    let done = Command::new(env!("CARGO_BIN_EXE_weir"))
        .args(["map", "--schema", "log.xml"])
        .current_dir(folder.0.join("db/changelog"))
        .output()
        .unwrap();
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
}

#[test]
fn other_forms_of_yaml_are_read() {
    let yaml = "databaseChangeLog:
  - changeSet:
      id: 1
      author: a
      changes:
        - createTable: { tableName: t, columns: [ { column: { name: a, type: int } } ] }
          createIndex: { tableName: t, indexName: i, columns: [ { column: { name: a } } ] }
        - rollback:
            - dropTable: { tableName: t }
      modifySql:
        - dbms: mysql
        - replace: { replace: INT, with: BIGINT }
";
    let folder = Folder::new(&[("log.yaml", yaml)]);
    let (catalog, _) = read(&folder, "log.yaml", &MYSQL, &[]).unwrap();
    let table = catalog.table("t").unwrap();
    assert_eq!(
        (table.columns[0].data_type.as_str(), table.indexes.len()),
        ("bigint", 1)
    );
    let (catalog, _) = read(&folder, "log.yaml", &POSTGRESQL, &[]).unwrap();
    assert_eq!(catalog.table("t").unwrap().columns[0].data_type, "integer");
}

#[test]
fn comments_and_ignored_lines_of_sql() {
    let sql = "--liquibase formatted sql
--changeset a:1
create table t (
  id int, --the id, it's one
  b varchar(20) default 'x--y' --other
);
--ignoreLines:start
drop table t;
--ignoreLines:end
create table u (id int);
--ignoreLines:1
drop table u;
--property name:late value:v
create table ${late} (id int);
";
    assert_eq!(tables(&[("log.sql", sql)], &MYSQL, &[]), ["t", "u", "v"]);
}

#[test]
fn properties_can_use_each_other() {
    let log = xml(&format!(
        "<property name=\"Whole.Name\" value=\"${{first}}_${{second}}\"/><property name=\"first\" value=\"a\"/><property name=\"second\" value=\"b\"/>{}",
        set("1", "", &table("${ whole.name }"))
    ));
    assert_eq!(tables(&[("log.xml", &log)], &MYSQL, &[]), ["a_b"]);
}

#[test]
fn files_can_be_in_latin_1() {
    let folder = Folder::new(&[("log.xml", &xml(&set("1", "", "<sqlFile path=\"s.sql\"/>")))]);
    let mut sql = b"-- gr\xfc\xdfe\ncreate table t (id int default 1);".to_vec();
    std::fs::write(folder.0.join("s.sql"), &sql).unwrap();
    assert!(read(&folder, "log.xml", &MYSQL, &[]).is_ok());
    sql.splice(0..0, *b"\xef\xbb\xbf");
    std::fs::write(folder.0.join("s.sql"), "\u{feff}create table t (id int)").unwrap();
    assert!(read(&folder, "log.xml", &MYSQL, &[]).is_ok());
}

#[test]
fn views_can_be_renamed_and_come_from_files() {
    let changes = "<createTable tableName=\"t\"><column name=\"a\" type=\"int\"/></createTable><createView viewName=\"v\" path=\"v.sql\"/>
        <renameView oldViewName=\"v\" newViewName=\"w\"/>";
    let log = xml(&set("1", "", changes));
    for rules in [&MYSQL, &POSTGRESQL] {
        let folder = Folder::new(&[
            ("log.xml", log.as_str()),
            ("v.sql", "select a from t where a > 1"),
        ]);
        let (catalog, _) = read(&folder, "log.xml", rules, &[]).unwrap();
        assert_eq!(catalog.views.keys().collect::<Vec<_>>(), ["w"]);
        assert!(catalog.views["w"].query.is_some());
    }
}

#[test]
fn smaller_forms_are_read() {
    let changes = "<createTable tableName=\"p\"><column name=\"id\" type=\"int\"><constraints primaryKey=\"true\" primaryKeyName=\"own\"/></column></createTable>
        <createTable tableName=\"t\"><column name=\"a\" type=\"timestamp\" defaultValueComputed=\"CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP\"/></createTable>
        <dropPrimaryKey tableName=\"p\"/>";
    let log = xml(&format!(
        "<include file=\"sub\\x.xml\"/><include file=\"none.xml\" errorIfMissing=\"false\"/>{}",
        set("1", "", changes)
    ));
    let folder = Folder::new(&[("log.xml", &log), ("sub/x.xml", &xml(""))]);
    let (catalog, _) = read(&folder, "log.xml", &POSTGRESQL, &[]).unwrap();
    assert!(catalog.table("p").unwrap().primary().is_none());
    assert!(catalog.table("t").unwrap().column("a").unwrap().has_default);
}

#[test]
fn only_folders_of_a_depth_are_included() {
    let log = xml("<includeAll path=\"all\" minDepth=\"2\" maxDepth=\"2\"/>");
    let file = |name: &str| xml(&set("1", "", &table(name)));
    let (one, two, three) = (file("one"), file("two"), file("three"));
    let files = [
        ("log.xml", log.as_str()),
        ("all/a.xml", &one),
        ("all/b/a.xml", &two),
        ("all/b/c/a.xml", &three),
    ];
    assert_eq!(tables(&files, &MYSQL, &[]), ["two"]);
}

#[test]
fn an_end_of_statements_can_be_a_pattern() {
    let sql = "create index i on t (a)\n/\ncreate index j on t (b)\n/\n";
    let start = set("1", "", "<sql>create table t (a number, b number)</sql>");
    let change = format!("<sql endDelimiter=\"\\n/\\s*\\n|\\n/\\s*$\">{sql}</sql>");
    let folder = Folder::new(&[
        ("log.xml", &xml(&(start.clone() + &set("2", "", &change)))),
        ("old.xml", &xml(&start)),
        ("s.sql", "create table t (a number, b number);"),
    ]);
    let done = Command::new(env!("CARGO_BIN_EXE_weir"))
        .args([
            "migration",
            "--database",
            "oracle",
            "--schema",
            "s.sql",
            "--known",
            "old.xml",
            "log.xml",
        ])
        .current_dir(&folder.0)
        .output()
        .unwrap();
    let out = String::from_utf8(done.stdout).unwrap();
    // The two files have different names, so the first set counts as new here.
    assert_eq!(
        out.matches("CREATE INDEX without ONLINE").count(),
        2,
        "{out}"
    );
}

#[test]
fn the_first_option_of_formatted_sql_counts() {
    let sql = "--liquibase formatted sql\n--changeset a:1 endDelimiter:/\ncreate table t (id int)\n/\ncreate table u (id int)\n/\n";
    assert_eq!(tables(&[("log.sql", sql)], &MYSQL, &[]), ["t", "u"]);
    let log = |sql: &str| {
        format!(
            "--liquibase formatted sql\n--changeset a:0\ncreate table t (id int, a varchar(20));\n--changeset a:1 runOnChange:true\n{sql};\n"
        )
    };
    let (old, new) = (log("select 1"), log(LONGER));
    assert_eq!(
        new_problems(&[("log.sql", &old)], &[("log.sql", &new)], &[]).0,
        ["log.sql:5"]
    );
}

#[test]
fn a_comment_does_not_move_lines() {
    let start = set(
        "1",
        "",
        "<createTable tableName=\"t\"><column name=\"a\" type=\"varchar(20)\"/></createTable>",
    );
    let change = format!("<sql><!-- one\n two\n three -->\nselect 1;\n{LONGER}</sql>");
    let more = xml(&(start.clone() + &set("2", "", &change)));
    let (places, _) = new_problems(&[("log.xml", &xml(&start))], &[("log.xml", &more)], &[]);
    assert_eq!(places, ["log.xml:8"]);
}

#[test]
fn a_folder_of_changelogs_is_refused() {
    let folder = Folder::new(&[
        ("db/log.xml", &xml(&set("1", "", &table("t")))),
        ("s.sql", "create table t (id int);"),
    ]);
    let done = Command::new(env!("CARGO_BIN_EXE_weir"))
        .args(["migration", "--schema", "s.sql", "db"])
        .current_dir(&folder.0)
        .output()
        .unwrap();
    let said = String::from_utf8(done.stderr).unwrap();
    assert!(
        said.contains("a changelog has to be given itself"),
        "{said}"
    );
}

#[test]
fn a_foreign_key_can_cascade_in_two_ways() {
    let key = |more: &str| {
        let change = format!(
            "<addForeignKeyConstraint baseTableName=\"t\" baseColumnNames=\"a\" constraintName=\"f\" referencedTableName=\"p\" referencedColumnNames=\"id\" {more}/>"
        );
        let folder = Folder::new(&[("log.xml", &xml(&set("1", "", &change)))]);
        let sets = changelog::read(&folder.0.join("log.xml"), &MYSQL, &[]).unwrap();
        let known = Replay::new(&MYSQL).unwrap();
        sets[0].sql(&sets[0].changes[0], &MYSQL, &known).unwrap().1
    };
    assert_eq!(key("deleteCascade=\"true\""), key("onDelete=\"CASCADE\""));
    assert!(!key("").contains("CASCADE"));
}

#[test]
fn change_sets_can_ask_what_ran() {
    let when = |id: &str, condition: &str| {
        let conditions = format!("<preConditions onFail=\"MARK_RAN\">{condition}</preConditions>");
        set(id, "", &(conditions + &table(id)))
    };
    let ran =
        |id: &str, more: &str| format!("<changeSetExecuted id=\"{id}\" author=\"A\" {more}/>");
    let log = xml(&[
        set("first", "", ""),
        when("marked", "<tableExists tableName=\"none\"/>"),
        set(
            "waits",
            "",
            "<preConditions onFail=\"CONTINUE\"><tableExists tableName=\"none\"/></preConditions>",
        ),
        set("other", "dbms=\"oracle\"", ""),
        when("a", &ran("FIRST", "")),
        when("b", &ran("first", "changeLogFile=\"classpath:./log.xml\"")),
        when("c", &ran("marked", "")),
        when("no_1", &ran("waits", "")),
        when("no_2", &ran("other", "")),
        when("no_3", &ran("first", "changeLogFile=\"b.xml\"")),
        when("no_4", &ran("later", "")),
        when("d", &format!("<not>{}</not>", ran("later", ""))),
        set("later", "", ""),
    ]
    .concat());
    let folder = Folder::new(&[("log.xml", &log)]);
    let (catalog, notes) = read(&folder, "log.xml", &MYSQL, &[]).unwrap();
    let names: Vec<&str> = catalog.tables().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["a", "b", "c", "d"]);
    assert!(notes.is_empty(), "{notes:?}");
}

/// They mostly change rows, and projects have many of them.
#[test]
fn changes_in_java_are_noted() {
    let custom = "<customChange class=\"demo.X\"/>";
    let log = xml(&(set("1", "", &table("t")) + &set("2", "", custom) + &set("3", "", custom)));
    let folder = Folder::new(&[("log.xml", &log)]);
    let (catalog, notes) = read(&folder, "log.xml", &MYSQL, &[]).unwrap();
    assert!(catalog.table("t").is_some());
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].contains("log.xml: line 4 (and 1 more): a change in Java"),
        "{notes:?}"
    );
}

/// The resources of all modules are one class path.
#[test]
fn files_can_be_in_another_module() {
    let log = xml(
        "<include file=\"db/loan/log.xml\"/><include file=\"db/none.xml\" errorIfMissing=\"false\"/>",
    );
    let loan = xml(&set("1", "", &table("loan")));
    let files = |build: bool| {
        let mut files = vec![
            ("app/src/main/resources/db/log.xml", log.as_str()),
            ("parts/loan/src/main/resources/db/loan/log.xml", &loan),
            (
                "parts/loan/target/x/src/main/resources/db/loan/log.xml",
                "old",
            ),
        ];
        if build {
            files.extend([("pom.xml", ""), ("app/pom.xml", ""), ("parts/pom.xml", "")]);
        }
        files
    };
    for build in [true, false] {
        let folder = Folder::new(&files(build));
        for (from, path) in [
            ("", "app/src/main/resources/db/log.xml"),
            ("app/src/main/resources/db", "log.xml"),
        ] {
            let done = Command::new(env!("CARGO_BIN_EXE_weir"))
                .args(["map", "--schema", path])
                .current_dir(folder.0.join(from))
                .output()
                .unwrap();
            assert!(
                done.status.success(),
                "{}",
                String::from_utf8_lossy(&done.stderr)
            );
        }
    }
    let mut twice = files(true);
    twice.push(("other/src/main/resources/db/loan/log.xml", &loan));
    assert!(error_in(&twice, "app/src/main/resources/db/log.xml").contains("is in two modules"));
    // A project of its own does not look into its neighbours.
    let alone = [&files(false)[..], &[("app/pom.xml", "")]].concat();
    assert!(error_in(&alone, "app/src/main/resources/db/log.xml").contains("is not there"));
}

#[test]
fn names_of_attributes_ignore_capital_letters() {
    let yaml = "databaseChangeLog:
  - changeSet:
      ID: 1
      author: a
      changes:
        - createTable: { tablename: t, columns: [ { column: { Name: a, Type: int } } ] }
        - addNotNullConstraint: { tableName: t, columnName: a, columnDatatype: bigint, defaultNullvalue: 7 }
        - sql: { DBMS: oracle, SQL: drop table t }
        - addUniqueConstraint: { tableName: DATABASECHANGELOG, columnNames: id }
";
    let a = column(yaml, "log.yaml", &MYSQL, "a");
    assert_eq!((a.data_type.as_str(), a.nullable), ("bigint", false));
}

#[test]
fn what_would_fail_is_left_out_where_liquibase_goes_on() {
    let start = set("1", "", "<sql>create table t (a int)</sql>");
    let rename = "<renameColumn tableName=\"t\" oldColumnName=\"no\" newColumnName=\"b\" columnDataType=\"int\"/><sql>create table u (a int)</sql>";
    let check = |then: &str| {
        format!(
            "<preConditions onFail=\"{then}\"><sqlCheck expectedResult=\"1\">select 1 from x</sqlCheck></preConditions>"
        )
    };
    let run = |more: &str, before: &str| {
        let log = xml(&(start.clone()
            + &set("2", more, &format!("{before}{rename}"))
            + &set("3", "", &table("v"))));
        let folder = Folder::new(&[("log.xml", &log)]);
        read(&folder, "log.xml", &MYSQL, &[]).map(|(c, notes)| {
            let names: Vec<String> = c.tables().map(|(n, _)| n.clone()).collect();
            (names.join(" "), notes.len())
        })
    };
    assert_eq!(run("failOnError=\"false\"", ""), Ok(("t v".into(), 0)));
    assert_eq!(run("", &check("MARK_RAN")), Ok(("t v".into(), 0)));
    assert!(run("", &check("HALT")).is_err());
    assert!(run("", "").is_err());
}

#[test]
fn an_index_can_be_asked_for_by_its_columns() {
    let when = |id: &str, columns: &str| {
        let condition = format!("<indexExists tableName=\"t\" columnNames=\"{columns}\"/>");
        set(
            id,
            "",
            &format!(
                "<preConditions onFail=\"MARK_RAN\">{condition}</preConditions>{}",
                table(id)
            ),
        )
    };
    let start = "create table p (id int primary key);
        create table t (id int primary key, a int, b int, r int, u int unique, constraint fk foreign key (r) references p (id));
        create index i on t (a, b)";
    let log = xml(&[
        set("1", "", &format!("<sql>{start}</sql>")),
        when("both", "a, b"),
        when("no_1", "a"),
        when("no_2", "b,a"),
        when("key", "id"),
        when("only", "u"),
        when("foreign_1", "r"),
    ]
    .concat());
    let files = [("log.xml", log.as_str())];
    // Only MySQL makes an index for a foreign key.
    assert_eq!(
        tables(&files, &MYSQL, &[]),
        ["both", "foreign_1", "key", "only", "p", "t"]
    );
    assert_eq!(
        tables(&files, &POSTGRESQL, &[]),
        ["both", "key", "only", "p", "t"]
    );
}

#[test]
fn an_index_on_a_column_that_is_not_there_names_its_line() {
    let log = xml(&(set("1", "", &table("t"))
        + &set(
            "2",
            "",
            "<createIndex tableName=\"t\" indexName=\"i\"><column name=\"x\"/></createIndex>",
        )));
    assert_eq!(
        error(&[("log.xml", &log)]),
        "log.xml: line 4: column `t.x` is not known at this point"
    );
}
