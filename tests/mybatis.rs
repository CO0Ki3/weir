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
            label: path.clone(),
            path,
        })
        .into();
    extract(&sources, Rules::named(database).unwrap(), bare)
}

fn statements(database: &str, bare: bool) -> BTreeMap<String, String> {
    let plain = |sql: &str| sql.split_whitespace().collect::<Vec<_>>().join(" ");
    let found = mappers(database, bare).statements;
    let count = found.len();
    let map: BTreeMap<_, _> = found.into_iter().map(|s| (s.name, plain(&s.sql))).collect();
    assert_eq!(map.len(), count, "names repeat");
    map
}

fn source(path: &str, text: &str) -> Source {
    Source {
        path: path.into(),
        label: path.into(),
        text: text.into(),
    }
}

fn one(text: &str) -> Extracted {
    on("mysql", text)
}

fn on(database: &str, text: &str) -> Extracted {
    let text = format!("<mapper namespace=\"m\">{text}</mapper>");
    extract(
        &[source("m.xml", &text)],
        Rules::named(database).unwrap(),
        false,
    )
}

fn sql(found: &Extracted) -> Vec<String> {
    let plain = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    found.statements.iter().map(|s| plain(&s.sql)).collect()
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
        s["shop.OrderMapper.find[nothing given]"],
        "select o.id, o.user_id, o.status, o.created_at from orders o order by o.created_at desc limit ? offset ?"
    );
    assert_eq!(
        s["shop.OrderMapper.change"],
        "update orders SET status = ?, memo = ? where id = ?"
    );
    // Without any column it would be no statement.
    assert!(!s.contains_key("shop.OrderMapper.change[nothing given]"));
    assert_eq!(
        s["shop.OrderMapper.add!selectKey"],
        "select last_insert_id()"
    );
}

#[test]
fn each_choice_is_written() {
    let s = statements("mysql", false);
    let ends = |name: &str, end: &str| assert!(s[name].ends_with(end), "{name}: {}", s[name]);
    ends(
        "shop.OrderMapper.search[by == 'status']",
        "and o.status = ?",
    );
    ends(
        "shop.OrderMapper.search[by == 'memo']",
        "and o.memo like concat('%', ?, '%')",
    );
    ends(
        "shop.OrderMapper.search[otherwise]",
        "and o.shipped_at is null",
    );
    // Two <if> that cannot both hold.
    ends(
        "shop.OrderMapper.sorted[sort == 'new']",
        "order by o.created_at desc limit 20",
    );
    ends(
        "shop.OrderMapper.sorted[sort == 'old']",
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
    let good = source(
        "good.xml",
        "<mapper namespace='a'><select id='b'>select 1</select></mapper>",
    );
    let ant = source(
        "ant.xml",
        "<project xmlns:x='y'><mapper type='glob'/>&other;</project>",
    );
    let found = extract(
        &[source("p.xml", "<project><a></project>"), ant, good],
        mysql,
        false,
    );
    assert_eq!((found.statements.len(), found.broken.len()), (1, 0));
    // The others are still written.
    let good = source(
        "good.xml",
        "<mapper namespace='a'><select id='b'>select 1</select></mapper>",
    );
    let found = extract(
        &[
            source("x.xml", "<mapper namespace='a'><select></mapper>"),
            good,
        ],
        mysql,
        false,
    );
    assert_eq!(found.statements.len(), 1);
    assert!(found.broken[0].starts_with("x.xml: "));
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
    assert_eq!(found.statements.len(), 16);
    assert!(found.skipped[0].1.contains("more than 16"));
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

// The rest are cases that a review found.

#[test]
fn branches_go_by_their_test() {
    let schema = "create table orders (id int not null primary key, user_id int not null, status varchar(20), memo varchar(200), key idx_user (user_id));";
    let rules = Rules::named("mysql").unwrap();
    let catalog = Catalog::read(schema, rules).unwrap();
    let find = |whens: &str| {
        let found = one(&format!(
            "<select id='find'>select id from orders where <choose>{whens}<otherwise>memo = #{{v}}</otherwise></choose></select>"
        ));
        let write = |s: &weir::mybatis::Rendered| format!("-- name: {}\n{}\n;\n", s.name, s.sql);
        lower_script(
            &found.statements.iter().map(write).collect::<String>(),
            "q.sql",
            &catalog,
        )
        .unwrap()
    };
    let old = find("<when test='by == \"id\"'>id = #{v}</when>");
    let slower = find(
        "<when test='by == \"user\"'>user_id = #{v}</when><when test='by == \"id\"'>status = #{v}</when>",
    );
    let worse = |new: &[weir::plan::Statement]| {
        let mut worse = vec![];
        for s in new {
            let change = match weir::diff::Queries::new(&old).find(s) {
                weir::diff::Match::Same(o) => {
                    weir::diff::compare((o, &catalog), (s, &catalog), &Default::default())
                }
                weir::diff::Match::Renewed(o) => {
                    weir::diff::compare_rewritten((o, &catalog), (s, &catalog), &Default::default())
                }
                weir::diff::Match::Added => continue,
            };
            if !change.worse.is_empty() {
                worse.push(s.name.clone().unwrap());
            }
        }
        worse
    };
    assert_eq!(worse(&slower), ["m.find[by == \"id\"]"]);
    // A slow branch that is new makes no other one worse.
    assert!(worse(&find("<when test='by == \"status\"'>status = #{v}</when><when test='by == \"id\"'>id = #{v}</when>")).is_empty());
}

#[test]
fn names_do_not_repeat() {
    let both = "<select id='s' databaseId='mysql'>select 1</select><select id='s' databaseId='mariadb'>select 2</select><select id='s'>select 3</select>";
    assert_eq!(sql(&on("mariadb", both)), ["select 2"]);
    assert_eq!(sql(&on("mysql", both)), ["select 1"]);
    assert_eq!(sql(&on("sqlite", both)), ["select 3"]);
    let mapper = |n: u8| {
        format!(
            "<mapper namespace='m'><select id='s'>select {n}</select><select id='t{n}'>select 0</select></mapper>"
        )
    };
    let sources = [source("a/M.xml", &mapper(1)), source("b/M.xml", &mapper(2))];
    let found = extract(&sources, Rules::named("mysql").unwrap(), false).statements;
    let names: Vec<&str> = found.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["m.s (a/M.xml)", "m.t1", "m.s (b/M.xml)", "m.t2"]);
}

#[test]
fn tests_on_the_database() {
    let key = "<insert id='i'><selectKey databaseId='oracle'>select sq.nextval from dual</selectKey><selectKey databaseId='mysql'>select last_insert_id()</selectKey>insert into t (a) values (#{a})</insert>";
    assert_eq!(
        sql(&one(key)),
        ["insert into t (a) values (?)", "select last_insert_id()"]
    );
    let mixed = "<select id='s'>select 1 from t where a = 1 <if test=\"_databaseId == 'oracle' and page != null\">and rownum = 1</if><if test=\"page != null and _databaseId == 'mysql'\">limit 1</if></select>";
    assert_eq!(sql(&one(mixed)), ["select 1 from t where a = 1 limit 1"]);
}

#[test]
fn text_that_only_the_application_knows() {
    for (text, expected) in [
        (
            "where memo = #{a} and (${filter})",
            "where memo = ? and (mybatis_filter)",
        ),
        ("where (${col} = #{v})", "where (mybatis_col = ?)"),
        ("where `${col}` = #{v}", "where `mybatis_col` = ?"),
        ("where date(${col}) = 1", "where date(mybatis_col) = 1"),
        (
            "where id = ${id} and a in (${ids}) limit ${from}, ${size}",
            "where id = ? and a in (?, ?) limit ?, mybatis_size",
        ),
        ("where memo = '${memo}'", "where memo = 'x'"),
        (
            "order by ${a} ${way}, ${b} limit 5",
            "order by mybatis_a , mybatis_b limit 5",
        ),
        ("/* it's */ order by ${a}", "/* it's */ order by mybatis_a"),
        ("-- it's\n order by ${a}", "-- it's order by mybatis_a"),
    ] {
        let found = one(&format!(
            "<select id='s'>select id from orders {text}</select>"
        ));
        assert_eq!(
            sql(&found),
            [format!("select id from orders {expected}")],
            "{text}"
        );
    }
}

#[test]
fn placeholders_stand_apart() {
    let text = "<select id='s'>select id from orders <where><if test='a != null'>id = #{a}</if><if test='b != null'>and user_id = #{b}</if></where></select>";
    for (database, mark) in [
        ("postgresql", "$1"),
        ("sqlserver", "@p1"),
        ("oracle", ":1"),
        ("sqlite", "?"),
    ] {
        let expected = format!("select id from orders WHERE id = {mark} and user_id = {mark}");
        assert_eq!(sql(&on(database, text)), [expected]);
    }
}

#[test]
fn tests_that_only_look_different() {
    // MyBatis takes both, since the two kinds of quotes mean the same.
    let same = "<select id='s'>select 1 from t where a = 1 <if test=\"k == 'ab'\">and b = 1</if><if test='k == \"ab\"'>and c = 1</if></select>";
    assert_eq!(
        sql(&one(same)),
        ["select 1 from t where a = 1 and b = 1 and c = 1"]
    );
    // These can both hold as well.
    let apart = "<select id='s'>select 1 from t where a = 1 <if test='x != null'>and b = 1</if><if test='y != null'>and c = 1</if><if test='x != 5'>and d = 1</if></select>";
    assert_eq!(
        sql(&one(apart)),
        ["select 1 from t where a = 1 and b = 1 and c = 1 and d = 1"]
    );
}
