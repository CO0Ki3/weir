use weir::analyze::analyze;
use weir::catalog::Catalog;
use weir::lower::lower_script;
use weir::rules::{MARIADB, MYSQL};

/// Shortened output of `mariadb-dump --no-data` from MariaDB 11.4.
const DUMP: &str = "
/*M!100616 SET @OLD_NOTE_VERBOSITY=@@NOTE_VERBOSITY, NOTE_VERBOSITY=0 */;
DROP SEQUENCE IF EXISTS `sq`;
CREATE SEQUENCE `sq` start with 1 minvalue 1 increment by 1 cache 1000 nocycle ENGINE=InnoDB;
DO SETVAL(`sq`, 1, 0);
CREATE TABLE `sv` (
  `id` int(11) NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_uca1400_ai_ci WITH SYSTEM VERSIONING;
CREATE TABLE `t` (
  `id` int(11) NOT NULL AUTO_INCREMENT,
  `a` int(11) NOT NULL,
  `b` int(11) DEFAULT NULL,
  `s` varchar(20) DEFAULT NULL,
  `c` datetime DEFAULT NULL,
  `g` int(11) GENERATED ALWAYS AS (`a` + 1) VIRTUAL,
  `js` longtext CHARACTER SET utf8mb4 COLLATE utf8mb4_bin DEFAULT NULL CHECK (json_valid(`js`)),
  `un` uuid DEFAULT NULL,
  PRIMARY KEY (`id`),
  KEY `ka` (`a`),
  KEY `kc` (`c`),
  KEY `inv` (`b`) IGNORED
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_uca1400_ai_ci;";

fn codes(sql: &str) -> Vec<&'static str> {
    let catalog = Catalog::read(DUMP, &MARIADB).unwrap();
    let statements = lower_script(sql, "q.sql", &catalog).unwrap();
    analyze(&statements[0], &catalog)
        .iter()
        .map(|d| d.code)
        .collect()
}

#[test]
fn dump_loads() {
    let catalog = Catalog::read(DUMP, &MARIADB).unwrap();
    assert_eq!(catalog.tables().count(), 2);
    let table = catalog.table("t").unwrap();
    assert_eq!((table.indexes.len(), table.invisible.len()), (3, 1));
    assert!(table.column("g").unwrap().generated);
}

#[test]
fn what_differs_from_mysql() {
    let union = "select a from t union select id from t limit 3";
    assert_eq!(codes(union), ["limit-not-bounding"]);
    assert!(codes("select distinct a from t limit 3").is_empty());
    assert!(codes("select id from t where date(c) = '2026-01-01'").is_empty());
    assert!(codes("select id from t where year(c) = 2026").is_empty());
    assert_eq!(
        codes("select id from t where month(c) = 1"),
        ["full-scan", "wrapped-column"]
    );
    assert_eq!(codes("select id from t where b = 1"), ["full-scan"]);

    let schema = "create table t (id int primary key, a int not null, c datetime, key kc (c));";
    let catalog = Catalog::read(schema, &MYSQL).unwrap();
    let statements = lower_script(union, "q.sql", &catalog).unwrap();
    assert!(analyze(&statements[0], &catalog).is_empty());
}

#[test]
fn returning() {
    assert!(codes("insert into t (a) values (1) returning id").is_empty());
    assert!(codes("delete from t where id = 1 returning a").is_empty());
    assert_eq!(
        codes("insert into t (a) values (1) returning nope"),
        ["not-understood"]
    );
}
