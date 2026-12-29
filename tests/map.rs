use weir::analyze::analyze;
use weir::catalog::Catalog;
use weir::diff::schema_changes;
use weir::lower::lower_script;
use weir::map::{Map, mermaid_changes};

/// Shortened output of `mysqldump --no-data` from MySQL 8.4.
const DUMP: &str = "
/*!40101 SET @OLD_CHARACTER_SET_CLIENT=@@CHARACTER_SET_CLIENT */;
/*!50503 SET NAMES utf8mb4 */;
DROP TABLE IF EXISTS `child`;
CREATE TABLE `child` (
  `id` int NOT NULL,
  `parent_id` int DEFAULT NULL,
  PRIMARY KEY (`id`),
  KEY `fk` (`parent_id`),
  CONSTRAINT `fk` FOREIGN KEY (`parent_id`) REFERENCES `parent` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;
DROP TABLE IF EXISTS `parent`;
CREATE TABLE `parent` (
  `id` int NOT NULL,
  `day` int DEFAULT NULL,
  `code` int NOT NULL,
  PRIMARY KEY (`id`),
  KEY `by_day` (`day`) /*!80000 INVISIBLE */,
  UNIQUE KEY `by_code` (`code`) /*!80000 INVISIBLE */
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
/*!50100 PARTITION BY HASH (`id`)
PARTITIONS 2 */;
/*!50001 DROP VIEW IF EXISTS `v`*/;
/*!50001 CREATE ALGORITHM=UNDEFINED */
/*!50013 DEFINER=`root`@`localhost` SQL SECURITY DEFINER */
/*!50001 VIEW `v` AS select `parent`.`id` AS `id` from `parent` */;
";

fn codes(catalog: &Catalog, sql: &str) -> Vec<&'static str> {
    let statements = lower_script(sql, "q.sql", catalog).unwrap();
    analyze(&statements[0], catalog)
        .iter()
        .map(|d| d.code)
        .collect()
}

#[test]
fn dump_loads() {
    let map = Map::new(&Catalog::parse(DUMP).unwrap(), &[]);
    assert_eq!(map.tables.keys().collect::<Vec<_>>(), ["child", "parent"]);
    assert!(map.tables["parent"].partitioned && !map.tables["child"].partitioned);
    let [relation] = map.relations.as_slice() else {
        panic!("{map:?}")
    };
    assert_eq!(
        (relation.from.as_str(), relation.to.as_str()),
        ("child", "parent")
    );
    assert!(!relation.inferred);
}

#[test]
fn invisible_index_is_not_used_but_stays_unique() {
    let catalog = Catalog::parse(DUMP).unwrap();
    assert_eq!(
        codes(&catalog, "select id from parent where day = 1"),
        ["full-scan"]
    );
    assert_eq!(
        codes(&catalog, "select code, max(day) from parent group by code"),
        ["redundant-aggregate"]
    );
    let visible = Catalog::parse(&DUMP.replace("INVISIBLE", "VISIBLE")).unwrap();
    // Each partition has its own part of the index.
    assert_eq!(
        codes(&visible, "select id from parent where day = 1"),
        ["every-partition"]
    );
}

#[test]
fn hiding_an_index_is_a_schema_change() {
    let visible = Catalog::parse(&DUMP.replace("INVISIBLE", "VISIBLE")).unwrap();
    let changes = schema_changes(&visible, &Catalog::parse(DUMP).unwrap());
    assert_eq!(
        changes[0].changes,
        [
            "index parent.by_day (day) was dropped",
            "index parent.by_code (code) was dropped",
            "invisible index parent.by_day (day) was added",
            "invisible index parent.by_code (code) was added",
        ]
    );
}

#[test]
fn a_dropped_table_is_gone() {
    let sql = "create table a (id int); create table b (id int); drop table a;";
    let map = Map::new(&Catalog::parse(sql).unwrap(), &[]);
    assert_eq!(map.tables.keys().collect::<Vec<_>>(), ["b"]);
}

const SHOP: &str = "
create table users (id bigint primary key);
create table orders (id bigint primary key, user_id bigint not null, status int);
create table items (id bigint primary key, order_id bigint not null);
create table settings (id bigint primary key);";

#[test]
fn joins_suggest_relations() {
    let catalog = Catalog::parse(SHOP).unwrap();
    let sql = "select o.id from orders o join users u on u.id = o.user_id";
    let statements = lower_script(sql, "q.sql", &catalog).unwrap();
    let map = Map::new(&catalog, &statements);
    let [relation] = map.relations.as_slice() else {
        panic!("{map:?}")
    };
    assert_eq!(
        (relation.from.as_str(), relation.to.as_str()),
        ("orders", "users")
    );
    assert!(relation.inferred);

    let declared = SHOP.replace(
        "status int)",
        "status int, foreign key (user_id) references users (id))",
    );
    let map = Map::new(&Catalog::parse(&declared).unwrap(), &statements);
    assert_eq!(map.relations.len(), 1);
    assert!(!map.relations[0].inferred);
}

#[test]
fn diagram_shows_changes_and_neighbors_only() {
    let before = Catalog::parse(SHOP).unwrap();
    let after = SHOP.replace("status int)", "note text)");
    let after = Catalog::parse(&after).unwrap();
    let sql = "select o.id from orders o join users u on u.id = o.user_id";
    let map = |c: &Catalog| Map::new(c, &lower_script(sql, "q.sql", c).unwrap());
    let changes = schema_changes(&before, &after);
    let text = mermaid_changes(&map(&before), &map(&after), &changes);
    assert!(text.contains("int status \"dropped\""), "{text}");
    assert!(text.contains("text note \"added\""), "{text}");
    assert!(text.contains("\"users\" {"), "{text}");
    assert!(
        !text.contains("settings") && !text.contains("items"),
        "{text}"
    );
    assert_eq!(mermaid_changes(&map(&before), &map(&before), &[]), "");
}
