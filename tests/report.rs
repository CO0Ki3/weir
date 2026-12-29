//! `scripts/report.sh` as the action runs it, on a repository with two commits.
#![cfg(unix)]

use std::path::Path;
use std::process::Command;

fn git(folder: &Path, arguments: &[&str]) -> String {
    let own = [
        "-c",
        "user.name=a",
        "-c",
        "user.email=a@example.com",
        "-c",
        "core.hooksPath=/dev/null",
    ];
    let done = Command::new("git")
        .args(own)
        .args(arguments)
        .current_dir(folder)
        .output()
        .unwrap();
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
    String::from_utf8(done.stdout).unwrap().trim().to_string()
}

/// Runs the script after a second commit. Returns its output and its exit code.
fn report(
    name: &str,
    old: &[(&str, &str)],
    new: &[(&str, &str)],
    migrations: &str,
) -> (String, i32) {
    let folder = std::env::temp_dir().join(format!("weir-report-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let write = |files: &[(&str, &str)]| {
        for (path, text) in files {
            let path = folder.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        git(&folder, &["add", "-A"]);
        git(&folder, &["commit", "--quiet", "--no-gpg-sign", "-m", "x"]);
        git(&folder, &["rev-parse", "HEAD"])
    };
    git(&folder, &["init", "--quiet"]);
    let base = write(old);
    write(new);
    let schema = "create table t (id int primary key, a int, b int);";
    std::fs::write(folder.join("base.sql"), schema).unwrap();
    std::fs::write(folder.join("queries.sql"), "select id from t where id = 1;").unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/report.sh");
    let done = Command::new("bash")
        .arg(script)
        .current_dir(&folder)
        .env_remove("RUNNER_TEMP")
        .envs([
            ("WEIR", env!("CARGO_BIN_EXE_weir")),
            ("DATABASE", "postgresql"),
            ("BEFORE_SCHEMA", "base.sql"),
            ("AFTER_SCHEMA", "base.sql"),
            ("BEFORE_LOG", "queries.sql"),
            ("AFTER_LOG", "queries.sql"),
            ("STRICT", "false"),
            ("COMMENT", "false"),
            ("PR", "1"),
            ("GITHUB_STEP_SUMMARY", "summary.md"),
            ("MIGRATIONS", migrations),
            ("BASE", &base),
        ])
        .output()
        .unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
    let text = String::from_utf8(done.stdout).unwrap() + &String::from_utf8(done.stderr).unwrap();
    (text, done.status.code().unwrap())
}

fn marks(text: &str) -> Vec<&str> {
    text.lines().filter(|l| l.starts_with("::")).collect()
}

#[test]
fn new_migrations_are_marked() {
    let old = [
        (
            "db/V1__a.sql",
            "create table t (id int primary key, a int, b int);\ncreate index old on t (a);\n",
        ),
        ("db/V2__b.sql", "select 1;\n"),
    ];
    let new = [
        ("db/V2__b.sql", "select 1;\n\ncreate index more on t (b);\n"),
        (
            "db/V3__c, d.sql",
            "-- x\nalter table t alter column a type bigint;\n",
        ),
    ];
    let (text, code) = report("folder", &old, &new, "db");
    assert_eq!(code, 0, "{text}");
    let found = marks(&text);
    // The note about waiting comes last.
    assert_eq!(found.len(), 3, "{text}");
    assert!(
        found[2].starts_with("::notice file=db/V3__c%2C d.sql,line=2::waits-for-lock: "),
        "{text}"
    );
    assert!(
        found[0].starts_with(
            "::warning file=db/V2__b.sql,line=3::blocks-writes: `t` cannot be written to"
        ),
        "{text}"
    );
    assert!(
        found[0].contains("%0A- use CREATE INDEX CONCURRENTLY"),
        "{text}"
    );
    assert!(
        found[1].starts_with("::warning file=db/V3__c%2C d.sql,line=2::blocks-table: "),
        "{text}"
    );
}

#[test]
fn change_sets_are_marked() {
    let log = |more: &str| {
        format!(
            "<databaseChangeLog>\n<changeSet id=\"1\" author=\"a\"><sql>create table t (id int primary key, a int, b int)</sql></changeSet>\n{more}</databaseChangeLog>\n"
        )
    };
    let index = "<changeSet id=\"2\" author=\"a\">\n<createIndex tableName=\"t\" indexName=\"i\"><column name=\"a\"/></createIndex></changeSet>\n";
    let (old, new) = (log(""), log(index));
    let (text, code) = report(
        "log",
        &[("db/log.xml", &old)],
        &[("db/log.xml", &new)],
        "db/log.xml",
    );
    assert_eq!(code, 0, "{text}");
    let found = marks(&text);
    assert_eq!(found.len(), 1, "{text}");
    assert!(
        found[0].starts_with("::warning file=db/log.xml,line=4::blocks-writes: "),
        "{text}"
    );
}

#[test]
fn a_mistake_in_marking_fails_nothing() {
    let (text, code) = report(
        "wrong",
        &[("a", "")],
        &[("db/V1.sql", "create table u (a text default 'x")],
        "db",
    );
    assert_eq!(code, 0, "{text}");
    assert!(
        text.contains("::warning::could not read db, so no lines are marked"),
        "{text}"
    );
    // The first migrations of a project
    let (text, _) = report(
        "first",
        &[("a", "")],
        &[("db/V1.sql", "create index i on t (a);")],
        "db",
    );
    assert_eq!(marks(&text).len(), 1, "{text}");
}
