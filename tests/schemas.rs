//! Tables of the same name in several schemas. What a name means was asked of
//! PostgreSQL and MySQL.

use weir::analyze::analyze;
use weir::catalog::Catalog;
use weir::lower::lower_script;
use weir::replay::Replay;
use weir::rules::{MYSQL, POSTGRESQL, Rules, SQLSERVER};

const TWO: &str = "create table sales.items (id int primary key, sku text);
    create table stock.items (id int primary key, place text);
    create index by_sku on sales.items (sku);";

/// The tables that a query reads, or why it is not understood.
fn read(schema: &str, rules: &'static Rules, sql: &str) -> String {
    let catalog = Catalog::read(schema, rules).unwrap();
    let statement = lower_script(sql, "q.sql", &catalog).unwrap().remove(0);
    let unknown: Vec<String> = analyze(&statement, &catalog)
        .into_iter()
        .filter(|d| d.code == "not-understood")
        .map(|d| d.message)
        .collect();
    if !unknown.is_empty() {
        return unknown.join("; ");
    }
    let tables: Vec<String> = statement.tables().into_iter().flatten().collect();
    tables.join(", ")
}

fn keys(catalog: &Catalog) -> Vec<&str> {
    catalog.tables().map(|(name, _)| name.as_str()).collect()
}

#[test]
fn a_schema_tells_which_table_is_meant() {
    let read = |sql| read(TWO, &POSTGRESQL, sql);
    assert_eq!(
        read("select sku from sales.items where sku = 'a'"),
        "sales.items"
    );
    assert_eq!(
        read("select place from stock.items where id = 1"),
        "stock.items"
    );
    let joined = "select sales.items.sku, stock.items.place from sales.items join stock.items on sales.items.id = stock.items.id where sales.items.id = 1";
    assert_eq!(read(joined), "sales.items, stock.items");
    for wrong in [
        "select id from items where id = 1",
        "select items.sku from sales.items join stock.items on sales.items.id = stock.items.id where sales.items.id = 1",
        "insert into items (id) values (1)",
    ] {
        let found = read(wrong);
        assert!(
            found.contains("several schemas") || found.contains("ambiguous"),
            "{found}"
        );
    }
}

#[test]
fn the_default_schema_comes_first() {
    let three = format!("{TWO} create table public.items (id int primary key, own int);");
    let catalog = Catalog::read(&three, &POSTGRESQL).unwrap();
    assert_eq!(keys(&catalog), ["items", "sales.items", "stock.items"]);
    assert_eq!(
        read(&three, &POSTGRESQL, "select own from items where id = 1"),
        "items"
    );
    assert_eq!(
        read(
            &three,
            &POSTGRESQL,
            "select own from public.items where id = 1"
        ),
        "items"
    );
    let sql =
        "create table [dbo].[t] ([id] int not null); create table [a].[t] ([id] int not null);";
    assert_eq!(keys(&Catalog::read(sql, &SQLSERVER).unwrap()), ["a.t", "t"]);
}

#[test]
fn one_table_needs_no_schema() {
    let one = "create table sales.items (id int primary key);";
    assert_eq!(keys(&Catalog::read(one, &POSTGRESQL).unwrap()), ["items"]);
    // The database of another test run
    assert_eq!(
        read(one, &POSTGRESQL, "select id from test_2.items where id = 1"),
        "items"
    );
}

#[test]
fn foreign_keys_and_indexes_go_to_their_table() {
    let sql = format!(
        "{TWO} create table stock.moves (id int primary key, item int);
        alter table only stock.moves add constraint f foreign key (item) references stock.items (id);"
    );
    let catalog = Catalog::read(&sql, &POSTGRESQL).unwrap();
    assert_eq!(
        catalog.table("moves").unwrap().foreign_keys[0].table,
        "stock.items"
    );
    assert_eq!(catalog.table("sales.items").unwrap().indexes.len(), 2);
    assert_eq!(catalog.table("stock.items").unwrap().indexes.len(), 1);
}

#[test]
fn a_dump_can_hold_several_databases() {
    let sql = "CREATE DATABASE /*!32312 IF NOT EXISTS*/ `sales`; USE `sales`; CREATE TABLE `items` (`id` int NOT NULL, `sku` int, PRIMARY KEY (`id`));
        USE `stock`; CREATE TABLE `items` (`id` int NOT NULL, `place` int, PRIMARY KEY (`id`));";
    assert_eq!(
        read(sql, &MYSQL, "select place from stock.items where id = 1"),
        "stock.items"
    );
    assert!(read(sql, &MYSQL, "select id from items where id = 1").contains("several schemas"));
}

#[test]
fn a_new_table_elsewhere_renames_nothing() {
    let mut before = Catalog::read(
        "create table sales.items (id int primary key);",
        &POSTGRESQL,
    )
    .unwrap();
    let mut after = Catalog::read(TWO, &POSTGRESQL).unwrap();
    before.align(&mut after);
    assert_eq!(keys(&before), ["sales.items"]);
    assert_eq!(keys(&after), ["sales.items", "stock.items"]);
}

#[test]
fn migrations_follow_the_search_path() {
    let sql = "create schema sales; create table items (id int primary key, own int);
        set search_path to sales, public;
        create table items (id int primary key, sku text); create table lines (id int primary key, item int references items);
        create index by_sku on items (sku); alter table items rename to goods; reset search_path;
        set search_path = public; alter table items add more int; alter table sales.goods add price int;
        create table stock.items (id int primary key); alter table stock.items rename to things; alter table stock.things set schema sales;";
    let mut replay = Replay::new(&POSTGRESQL).unwrap();
    replay.read(sql).unwrap();
    let catalog = Catalog::read(&replay.script().unwrap(), &POSTGRESQL).unwrap();
    let found: Vec<String> = catalog
        .tables()
        .map(|(name, t)| {
            format!(
                "{name} {} {}",
                t.schema.as_deref().unwrap_or("-"),
                t.columns.len()
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            "goods sales 3",
            "items - 3",
            "lines sales 2",
            "things sales 1"
        ]
    );
    assert_eq!(
        catalog.table("lines").unwrap().foreign_keys[0].table,
        "goods"
    );
    assert_eq!(catalog.table("goods").unwrap().indexes.len(), 2);
}

/// Tables without indexes in a schema of their own must not change any answer.
#[test]
fn other_schemas_change_nothing() {
    let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/corpus/");
    let file = |name: &str| std::fs::read_to_string(format!("{folder}{name}")).unwrap();
    for (name, rules) in [("postgresql", &POSTGRESQL), ("sqlserver", &SQLSERVER)] {
        let schema = file(&format!("{name}-schema.sql"));
        let alone = Catalog::read(&schema, rules).unwrap();
        let mut decoys = String::new();
        for (table, _) in alone
            .tables()
            .filter(|(t, _)| !alone.views.contains_key(*t))
        {
            decoys.push_str(&format!("\ncreate table decoy.{table} (decoy_only int);"));
        }
        let both = Catalog::read(&format!("{schema}\n{decoys}"), rules).unwrap();
        assert!(both.tables().count() > alone.tables().count());
        let queries = file(&format!("{name}.sql"));
        let old = lower_script(&queries, "q", &alone).unwrap();
        let new = lower_script(&queries, "q", &both).unwrap();
        assert!(old.len() > 20);
        for (a, b) in old.iter().zip(&new) {
            let (a, b) = (analyze(a, &alone), analyze(b, &both));
            assert_eq!(format!("{a:?}"), format!("{b:?}"));
        }
    }
}

/// As PostgreSQL 17 did with the same statements.
#[test]
fn names_of_indexes_belong_to_a_schema() {
    let sql = "create table sales.items (id int primary key, sku text unique); create table stock.items (id int primary key, sku text unique);
        create index by_sku on sales.items (sku); create index by_sku on stock.items (sku, id);
        create index on sales.items (id); create index on stock.items (id);
        drop index stock.by_sku; alter index sales.items_id_idx rename to other;";
    let mut replay = Replay::new(&POSTGRESQL).unwrap();
    replay.read(sql).unwrap();
    let catalog = Catalog::read(&replay.script().unwrap(), &POSTGRESQL).unwrap();
    let names = |table: &str| {
        let indexes = &catalog.table(table).unwrap().indexes;
        let mut names: Vec<&str> = indexes.iter().map(|i| i.name.as_str()).collect();
        names.sort();
        names.join(" ")
    };
    assert_eq!(
        names("sales.items"),
        "by_sku items_pkey items_sku_key other"
    );
    assert_eq!(
        names("stock.items"),
        "items_id_idx items_pkey items_sku_key"
    );
}
