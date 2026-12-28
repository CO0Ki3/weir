//! Indexes that another one makes unnecessary.

use weir::catalog::Catalog;
use weir::lower::lower_script;
use weir::redundant::find;
use weir::rules::{MYSQL, POSTGRESQL, Rules};

/// Which index is covered by which.
fn found(rules: &'static Rules, schema: &str, queries: &str) -> Vec<(String, String)> {
    let catalog = Catalog::read(schema, rules).unwrap();
    let statements = lower_script(queries, "q.sql", &catalog).unwrap();
    let found = find(&catalog, None, &statements).into_iter();
    found.map(|r| (r.index, r.covered_by)).collect()
}

fn mysql(keys: &str) -> Vec<(String, String)> {
    let columns = "id int not null, a int, b int, c int";
    let schema = format!("create table t ({columns}, primary key (id), {keys})");
    found(&MYSQL, &schema, "")
}

fn pair(a: &str, b: &str) -> Vec<(String, String)> {
    vec![(a.into(), b.into())]
}

#[test]
fn a_longer_index_covers_a_shorter_one() {
    assert_eq!(mysql("key x (a), key y (a, b)"), pair("x", "y"));
    assert_eq!(mysql("key y (a, b), key x (a)"), pair("x", "y"));
    assert_eq!(mysql("key x (id), key y (b)"), pair("x", "PRIMARY"));
    // Read backwards
    assert_eq!(mysql("key x (a desc), key y (a, b)"), pair("x", "y"));
    for keys in [
        "key x (b), key y (a, b)",
        "key x (a, b desc), key y (a, b)",
        "key x (a), key y (a(3), b)",
        // It keeps values apart, which the longer one does not.
        "unique key x (a), key y (a, b)",
    ] {
        assert!(mysql(keys).is_empty(), "{keys}");
    }
}

#[test]
fn of_two_equal_ones_the_first_stays() {
    assert_eq!(mysql("key x (a), key y (a)"), pair("y", "x"));
    assert_eq!(mysql("key x (a), unique key y (a)"), pair("x", "y"));
    assert_eq!(mysql("unique key x (a), unique key y (a)"), pair("y", "x"));
    let three = mysql("key x (a), key y (a), key z (a)");
    assert_eq!(three.len(), 2, "{three:?}");
}

#[test]
fn parts_of_postgres_count() {
    let with = |second: &str| {
        let schema = format!(
            "create table t (id int, a text, b int); create index x on t (a); create index y on t {second};"
        );
        found(&POSTGRESQL, &schema, "")
    };
    assert_eq!(with("(a, b)"), pair("x", "y"));
    assert_eq!(with("(a) include (b)"), pair("x", "y"));
    for other in [
        "(a, b) where b > 1",
        "using hash (a)",
        "(a text_pattern_ops, b)",
        "(lower(a), b)",
    ] {
        assert!(with(other).is_empty(), "{other}");
    }
}

#[test]
fn what_a_query_needs_stays() {
    let schema = "create table t (id int primary key, a int, b int, key x (a), key y (a, b))";
    let look = |query: &str| found(&MYSQL, schema, query).len();
    assert_eq!(look("select b from t where a = 1"), 1);
    // InnoDB has the primary key at the end of the first index only.
    assert_eq!(look("select b from t where a = 1 order by id limit 9"), 0);
}

#[test]
fn a_comparison_only_shows_new_ones() {
    let schema = |keys: &str| {
        let text = format!("create table t (id int primary key, a int, b int, {keys})");
        Catalog::parse(&text).unwrap()
    };
    let old = schema("key x (a), key y (a, b)");
    assert!(find(&old, Some(&old), &[]).is_empty());
    let new = schema("key x (a), key y (a, b), key z (b), key w (b, a)");
    let found = find(&new, Some(&old), &[]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].index, "z");
}
