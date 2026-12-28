//! Statements that each database accepts. Weir has to understand all of them.
//!
//! They were run on MySQL 8.4, MariaDB 11.4, PostgreSQL 17, SQL Server 2022,
//! SQLite 3.53 and Oracle Database Free 23. The full-text search of SQL Server needs a component that its
//! container does not have.

use weir::analyze::{Severity, analyze};
use weir::catalog::Catalog;
use weir::lower::lower_script;
use weir::rules::Rules;

#[test]
fn nothing_is_skipped() {
    let mut skipped = vec![];
    for database in [
        "mysql",
        "mariadb",
        "postgresql",
        "sqlserver",
        "sqlite",
        "oracle",
    ] {
        let read =
            |name: &str| std::fs::read_to_string(format!("tests/corpus/{name}.sql")).unwrap();
        let schema = read(&format!("{database}-schema"));
        let catalog = Catalog::read(&schema, Rules::named(database).unwrap()).unwrap();
        for s in lower_script(&read(database), database, &catalog).unwrap() {
            let found = analyze(&s, &catalog);
            // A LIMIT can stay undecided, which is said separately.
            let unclear = found
                .iter()
                .filter(|d| d.severity == Severity::Unknown && d.code == "not-understood");
            // These would claim that the database rejects the statement.
            let refused = [
                "missing-value",
                "missing-index",
                "type-mismatch",
                "generated-column",
                "read-only-view",
            ];
            let refused = found.iter().filter(|d| refused.contains(&d.code));
            for d in unclear.chain(refused) {
                skipped.push(format!("{database}: {}: {}", s.sql, d.message));
            }
        }
    }
    assert!(skipped.is_empty(), "{}", skipped.join("\n"));
}
