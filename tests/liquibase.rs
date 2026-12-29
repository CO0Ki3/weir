//! Changelogs of Liquibase. `scripts/fuzz_liquibase.py` compares single changes with the
//! SQL that Liquibase 5 writes. What several files do was seen in the same way.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use weir::catalog::Catalog;
use weir::changelog;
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
    let mut assumed = vec![];
    for set in changelog::read(&folder.0.join(file), rules, &contexts)? {
        let sql = set.sql(rules, &replay, &mut assumed)?;
        replay
            .read(&sql)
            .map_err(|e| format!("{}: {e}", set.file))?;
    }
    Ok((Catalog::read(&replay.script(), rules)?, assumed))
}

fn tables(files: &[(&str, &str)], rules: &'static Rules, contexts: &[&str]) -> Vec<String> {
    let (catalog, _) = read(&Folder::new(files), files[0].0, rules, contexts).unwrap();
    catalog.tables().map(|(n, _)| n.clone()).collect()
}

fn error(files: &[(&str, &str)]) -> String {
    let folder = Folder::new(files);
    let error = read(&folder, files[0].0, &MYSQL, &[]).unwrap_err();
    error.replace(&format!("{}/", folder.0.display()), "")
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
    let custom = xml(&("\n".to_string() + &set("1", "", "\n<customChange class=\"demo.X\"/>")));
    assert!(
        error(&[("log.xml", &custom)])
            .starts_with("log.xml: line 5: the change `customChange` is not known")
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
