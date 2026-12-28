//! Every folder in `examples/<database>/` shows one problem and holds the
//! output it should give. After an intended change, run the tests with
//! UPDATE_EXAMPLES=1 and review the difference.

use std::path::{Path, PathBuf};
use std::process::Command;

fn folders(parent: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(parent)
        .unwrap()
        .map(|e| e.unwrap().path());
    let mut found: Vec<PathBuf> = entries.filter(|p| p.is_dir()).collect();
    found.sort();
    found
}

fn run(database: &str, example: &Path) -> String {
    let args: &[&str] = if example.join("migration.sql").exists() {
        &["migration", "--schema", "schema.sql", "migration.sql"]
    } else if example.join("schema.sql").exists() {
        &["check", "--schema", "schema.sql", "query.sql"]
    } else if example.join("before-query.sql").exists() {
        &[
            "diff",
            "--before",
            "before.sql",
            "--after",
            "after.sql",
            "--before-queries",
            "before-query.sql",
            "--after-queries",
            "after-query.sql",
        ]
    } else {
        &[
            "diff",
            "--before",
            "before.sql",
            "--after",
            "after.sql",
            "query.sql",
        ]
    };
    let output = Command::new(env!("CARGO_BIN_EXE_weir"))
        .args(args)
        .args(["--database", database])
        .current_dir(example)
        .output();
    let output = output.unwrap();
    assert!(
        output.stderr.is_empty(),
        "{example:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn examples_give_the_expected_output() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let mut seen = 0;
    for database in folders(&root).into_iter().filter(|p| !p.ends_with("apps")) {
        for example in folders(&database) {
            let expected = example.join("expected.txt");
            let name = database.file_name().unwrap().to_str().unwrap();
            let actual = run(name, &example);
            if std::env::var_os("UPDATE_EXAMPLES").is_some() {
                std::fs::write(&expected, &actual).unwrap();
            }
            let expected = std::fs::read_to_string(&expected).unwrap_or_default();
            assert_eq!(actual, expected, "{}", example.display());
            seen += 1;
        }
    }
    assert!(seen > 0);
}
