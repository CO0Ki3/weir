//! The mappers in `tests/mybatis` are written out as MyBatis builds them, which
//! `tests/mybatis/Check.java` compares.

use std::collections::BTreeMap;
use weir::analyze::analyze;
use weir::catalog::Catalog;
use weir::lower::lower_script;
use weir::mybatis::{Extracted, Source, extract};
use weir::rules::Rules;

fn mappers(database: &str, bare: bool) -> Extracted {
    let sources: Vec<Source> = ["OrderMapper", "UserMapper", "Edges"]
        .map(|name| format!("tests/mybatis/{name}.xml"))
        .map(|path| Source {
            text: std::fs::read_to_string(&path).unwrap(),
            path,
        })
        .into();
    extract(&sources, Rules::named(database).unwrap(), bare).unwrap()
}

fn statements(database: &str, bare: bool) -> BTreeMap<String, String> {
    let plain = |sql: &str| sql.split_whitespace().collect::<Vec<_>>().join(" ");
    let found = mappers(database, bare).statements;
    let count = found.len();
    let map: BTreeMap<_, _> = found.into_iter().map(|s| (s.name, plain(&s.sql))).collect();
    assert_eq!(map.len(), count, "names repeat");
    map
}

fn one(text: &str) -> Extracted {
    let text = format!("<mapper namespace=\"m\">{text}</mapper>");
    let source = Source {
        path: "m.xml".into(),
        text,
    };
    extract(&[source], Rules::named("mysql").unwrap(), false).unwrap()
}

#[test]
fn dynamic_parts() {
    let s = statements("mysql", true);
    assert_eq!(
        s["shop.OrderMapper.find"],
        "select o.id, o.user_id, o.status, o.created_at from orders o WHERE o.user_id = ? and o.status = ? \
         and o.created_at >= ? and o.created_at < ? and o.id in (?,?) order by o.created_at desc limit ? offset ?"
    );
    assert_eq!(
        s["shop.OrderMapper.find#bare"],
        "select o.id, o.user_id, o.status, o.created_at from orders o order by o.created_at desc limit ? offset ?"
    );
    assert_eq!(
        s["shop.OrderMapper.change"],
        "update orders SET status = ?, memo = ? where id = ?"
    );
    // Without any column it would be no statement.
    assert!(!s.contains_key("shop.OrderMapper.change#bare"));
    assert_eq!(
        s["shop.OrderMapper.add!selectKey"],
        "select last_insert_id()"
    );
}

#[test]
fn each_choice_is_written() {
    let s = statements("mysql", false);
    let ends = |name: &str, end: &str| assert!(s[name].ends_with(end), "{name}: {}", s[name]);
    ends("shop.OrderMapper.search", "and o.status = ?");
    ends(
        "shop.OrderMapper.search#2",
        "and o.memo like concat('%', ?, '%')",
    );
    ends("shop.OrderMapper.search#3", "and o.shipped_at is null");
    // Two <if> that cannot both hold.
    ends(
        "shop.OrderMapper.sorted",
        "order by o.created_at desc limit 20",
    );
    ends(
        "shop.OrderMapper.sorted#2",
        "order by o.created_at limit 20",
    );
}

#[test]
fn statements_for_one_database() {
    for (database, today, list) in [
        ("mysql", "current_date", "select id from users limit 10"),
        (
            "oracle",
            "trunc(sysdate)",
            "select id from users where rownum <= 10",
        ),
    ] {
        let s = statements(database, false);
        assert!(s["shop.UserMapper.today"].ends_with(today));
        assert_eq!(s["shop.UserMapper.list"], list);
        assert!(!s.contains_key("shop.UserMapper.list#2"));
    }
    assert!(
        statements("postgresql", false)["shop.UserMapper.withOrders"].ends_with("u.email = $1")
    );
}

#[test]
fn pasted_text() {
    let s = statements("mysql", false);
    assert_eq!(
        s["shop.UserMapper.byText"],
        "select id from users where email = 'x' or email like '%x%' or id in (?, ?) or id = ? order by mybatis_sort limit ?"
    );
    assert_eq!(
        s["shop.UserMapper.fromTable"],
        "select id from users_mybatis_year"
    );
}

#[test]
fn what_is_left_out_is_told() {
    let skipped = mappers("mysql", false).skipped;
    let names: Vec<&str> = skipped.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "shop.UserMapper.report",
            "shop.UserMapper.byExample",
            "shop.UserMapper.broken"
        ]
    );
    let circle = one(
        "<sql id='a'><include refid='b'/></sql><sql id='b'><include refid='a'/></sql><select id='s'>select <include refid='a'/></select>",
    );
    assert_eq!(circle.skipped.len(), 1);
}

#[test]
fn files_that_are_no_mappers() {
    let mysql = Rules::named("mysql").unwrap();
    let source = |text: &str| Source {
        path: "x.xml".into(),
        text: text.into(),
    };
    let other = extract(
        &[source("<project><a></project>"), source("<beans/>")],
        mysql,
        false,
    );
    assert!(other.unwrap().statements.is_empty());
    let broken = extract(
        &[source("<mapper namespace='a'><select></mapper>")],
        mysql,
        false,
    );
    assert!(broken.unwrap_err().starts_with("x.xml: "));
}

#[test]
fn many_choices_stay_few() {
    let whens: String = (0..50)
        .map(|i| format!("<when test='a == {i}{i}'>and c{i} = 1</when>"))
        .collect();
    let choice = format!("<choose>{whens}</choose>");
    let found = one(&format!(
        "<select id='s'>select 1 from t where 1 = 1 {choice}{choice}</select>"
    ));
    assert_eq!(found.statements.len(), 8);
}

#[test]
fn findings_name_the_statement_and_its_line() {
    let schema = "create table orders (id int not null primary key, user_id int not null, status varchar(20), memo varchar(200),
        created_at datetime not null, shipped_at datetime, key idx_user (user_id));";
    let rules = Rules::named("mysql").unwrap();
    let catalog = Catalog::read(schema, rules).unwrap();
    let found = mappers("mysql", false).statements;
    let old = found
        .iter()
        .find(|s| s.name == "shop.OrderMapper.removeOld")
        .unwrap();
    let text = format!(
        "-- name: {}\n-- from: {}:{}\n{}\n;\n",
        old.name, old.path, old.line, old.sql
    );
    let statement = &lower_script(&text, "q.sql", &catalog).unwrap()[0];
    assert_eq!(
        statement.name.as_deref(),
        Some("shop.OrderMapper.removeOld")
    );
    assert_eq!(statement.origins, ["tests/mybatis/OrderMapper.xml:75"]);
    assert_eq!(analyze(statement, &catalog)[0].code, "full-scan");
}
