//! What `weir.toml` can turn off, and what has to stay.

use std::path::Path;
use std::process::{Command, Output};
use weir::analyze::{CODES, analyze};
use weir::catalog::Catalog;
use weir::diff::{Change, Match, Queries, compare, compare_rewritten, problems};
use weir::ignore::Ignores;
use weir::lower::lower_script;
use weir::plan::Statement;
use weir::rules::MYSQL;

const SCHEMA: &str = "
create table countries (id int not null primary key, name varchar(100) not null, continent varchar(20) not null);
create table orders (id int not null primary key, country_id int not null, status varchar(20) not null,
  created_at datetime not null, key idx_country (country_id));";

fn catalog(schema: &str) -> Catalog {
    Catalog::read(schema, &MYSQL).unwrap()
}

fn read(text: &str) -> Ignores {
    Ignores::read(text, &MYSQL).unwrap_or_else(|e| panic!("{e}"))
}

fn small(table: &str, problem: &str) -> String {
    format!(
        "[[ignore]]\ntables = ['{table}']\nproblems = ['{problem}']\nreason = '{table} is small'\n"
    )
}

fn one(sql: &str, catalog: &Catalog) -> Statement {
    lower_script(sql, "q.sql", catalog).unwrap().remove(0)
}

/// Codes of the warnings that stay, and the reasons of those that do not.
fn check(sql: &str, config: &str) -> (Vec<&'static str>, Vec<String>) {
    let catalog = catalog(SCHEMA);
    let statement = one(sql, &catalog);
    let mut found = analyze(&statement, &catalog);
    read(config).mark(&statement, &mut found);
    let open = found.iter().filter(|d| d.ignored.is_none());
    let open = open.map(|d| d.code).collect();
    (open, found.into_iter().filter_map(|d| d.ignored).collect())
}

fn is_ignored(sql: &str, config: &str) -> bool {
    let (open, reasons) = check(sql, config);
    assert_eq!(open.len() + reasons.len(), 1, "{sql}: {open:?} {reasons:?}");
    open.is_empty()
}

#[test]
fn only_the_named_problem_of_the_named_table() {
    let scan = "select id from countries where continent = 'x'";
    assert!(is_ignored(scan, &small("countries", "full-scan")));
    assert!(is_ignored(scan, &small("Countries", "full-scan")));
    assert!(!is_ignored(scan, &small("countries", "limit-not-bounding")));
    assert!(!is_ignored(scan, &small("orders", "full-scan")));
    assert!(!is_ignored(scan, ""));
    // Aliases do not matter, also if they are the name of another table.
    assert!(is_ignored(
        "select c.id from countries c where c.continent = 'x'",
        &small("countries", "full-scan")
    ));
    assert!(!is_ignored(
        "select countries.id from orders countries where countries.status = 'x'",
        &small("countries", "full-scan")
    ));
}

#[test]
fn every_table_of_a_problem_has_to_be_listed() {
    let sort = "select o.id from orders o join countries c on c.id = o.country_id order by c.name, o.created_at limit 5";
    let (countries, orders) = (
        small("countries", "limit-not-bounding"),
        small("orders", "limit-not-bounding"),
    );
    assert!(!is_ignored(sort, &countries));
    assert!(!is_ignored(sort, &orders));
    let (open, reasons) = check(sort, &(countries + &orders));
    assert_eq!(
        (open.len(), reasons),
        (0, vec!["countries is small; orders is small".to_string()])
    );
}

#[test]
fn tables_inside_derived_ones_count() {
    let sql = "select n from (select count(*) n, status from orders group by status) t order by n limit 5";
    assert!(!is_ignored(sql, &small("countries", "limit-not-bounding")));
    assert!(is_ignored(sql, &small("orders", "limit-not-bounding")));
    let both = "select n from (select name n from countries union all select status from orders) t order by n limit 5";
    assert!(!is_ignored(both, &small("countries", "limit-not-bounding")));
}

#[test]
fn one_alias_for_two_tables() {
    let sql = "select id from countries x where x.continent = 'a' union all select id from orders x where x.status = 'b'";
    let (open, reasons) = check(sql, &small("countries", "full-scan"));
    assert_eq!((open, reasons.len()), (vec!["full-scan"], 1));
}

#[test]
fn queries_by_name_and_by_text() {
    let named = |name: &str| format!("-- name: {name}\nselect id from orders where status = 'x'");
    let config = "[[ignore]]\nquery = 'shop.find'\nproblems = ['full-scan']\nreason = 'nightly'";
    assert!(is_ignored(&named("shop.find"), config));
    assert!(is_ignored(&named("shop.find[by == 'email']"), config));
    assert!(is_ignored(&named("shop.find (a/M.xml)"), config));
    assert!(!is_ignored(&named("shop.findAll"), config));
    assert!(!is_ignored(
        "select id from orders where status = 'x'",
        config
    ));
    let config = "[[ignore]]\nsql = \"SELECT id FROM orders WHERE status = 'other'\"\nproblems = ['full-scan']\nreason = 'nightly'";
    assert!(is_ignored("select id from orders where status = ?", config));
    assert!(!is_ignored(
        "select id from orders where status = ? and created_at > ?",
        config
    ));
    // Both have to fit.
    let config = "[[ignore]]\nquery = 'shop.find'\ntables = ['countries']\nproblems = ['full-scan']\nreason = 'r'";
    assert!(!is_ignored(&named("shop.find"), config));
}

#[test]
fn mistakes_are_errors() {
    let error = |text: &str| Ignores::read(text, &MYSQL).err().expect(text);
    let entry = |rest: &str| format!("[[ignore]]\n{rest}");
    assert!(error(&entry("tables = ['a']\nproblems = ['full-scan']")).contains("reason"));
    assert!(
        error(&entry(
            "tables = ['a']\nproblems = ['full-scan']\nreason = ' '"
        ))
        .contains("ignore 1: the reason is empty")
    );
    assert!(
        error(&entry(
            "tables = ['a']\nproblems = ['fullscan']\nreason = 'r'"
        ))
        .contains("no problem called `fullscan`")
    );
    assert!(
        error(&entry("tables = ['a']\nproblems = []\nreason = 'r'"))
            .contains("no problems are listed")
    );
    assert!(
        error(&entry("problems = ['full-scan']\nreason = 'r'"))
            .contains("needs `tables`, `query` or `sql`")
    );
    assert!(
        error(&entry(
            "table = 'a'\nproblems = ['full-scan']\nreason = 'r'"
        ))
        .contains("unknown field")
    );
    assert!(
        error(&entry(
            "sql = 'select 1; select 2'\nproblems = ['full-scan']\nreason = 'r'"
        ))
        .contains("holds 2 statements")
    );
    assert!(error("[[ignored]]").contains("unknown field"));
    let config = small("countries", "full-scan") + &small("contries", "full-scan");
    assert!(
        read(&config)
            .notes(&catalog(SCHEMA))
            .into_iter()
            .eq(["table `contries` is not in the schema"])
    );
}

fn change(before: &str, after: &str, sql: &str, config: &str) -> Change {
    let (before, after) = (catalog(before), catalog(after));
    compare(
        (&one(sql, &before), &before),
        (&one(sql, &after), &after),
        &read(config),
    )
}

#[test]
fn a_lost_index() {
    let without = SCHEMA.replace(", key idx_country (country_id)", "");
    let sql = "select id from orders where country_id = 1";
    let open = change(SCHEMA, &without, sql, "");
    assert_eq!((open.worse.len(), open.ignored.len()), (1, 0));
    let quiet = change(SCHEMA, &without, sql, &small("orders", "full-scan"));
    assert_eq!((quiet.worse.len(), quiet.ignored.len()), (0, 1));
    // The other way round nothing was fixed that mattered.
    assert_eq!(change(&without, SCHEMA, sql, "").better.len(), 1);
    assert!(
        change(&without, SCHEMA, sql, &small("orders", "full-scan"))
            .better
            .is_empty()
    );
    let sql = "select id from orders where country_id = 1 and id > 5";
    let config = small("orders", "index-lost");
    let lost = change(SCHEMA, &without, sql, &config);
    assert_eq!((lost.worse.len(), lost.ignored[0].code), (0, "index-lost"));
}

/// Rewritten queries are compared by the kind of problem only.
#[test]
fn an_ignored_problem_does_not_excuse_another() {
    let catalog = catalog(SCHEMA);
    let config = read(&small("countries", "full-scan"));
    let small = one(
        "-- name: q\nselect id from countries where continent = 'x'",
        &catalog,
    );
    let large = [one(
        "-- name: q\nselect id from orders where status = 'x'",
        &catalog,
    )];
    let (small, large) = ((&small, &catalog), (&large[0], &catalog));
    let change = compare_rewritten(small, large, &config);
    assert_eq!((change.worse.len(), change.ignored.len()), (1, 0));
    let change = compare_rewritten(large, small, &config);
    assert_eq!((change.worse.len(), change.better.len()), (0, 1));
    // Without the setting both have the same problem.
    assert!(
        compare_rewritten(small, large, &Ignores::default())
            .worse
            .is_empty()
    );
    assert!(matches!(
        Queries::new(std::slice::from_ref(large.0)).find(small.0),
        Match::Renewed(_)
    ));
    assert_eq!(
        problems(small, &config)[0].ignored.as_deref(),
        Some("countries is small")
    );
}

#[test]
fn the_readme_lists_every_problem() {
    let readme = std::fs::read_to_string("README.md").unwrap();
    let table = &readme[readme.find("| Code | Meaning |").unwrap()..];
    let rows = table.lines().skip(2).map_while(|l| l.strip_prefix("| `"));
    let mut listed: Vec<&str> = rows.map(|l| l.split('`').next().unwrap()).collect();
    listed.sort();
    assert_eq!(listed, CODES);
}

fn weir(folder: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let run = Command::new(env!("CARGO_BIN_EXE_weir"))
        .args(args)
        .current_dir(folder)
        .output();
    let Output {
        status,
        stdout,
        stderr,
    } = run.unwrap();
    let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
    (status.code(), text(stdout), text(stderr))
}

#[test]
fn the_command_finds_the_file() {
    let folder = std::env::temp_dir().join(format!("weir-ignore-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let write = |name: &str, text: &str| std::fs::write(folder.join(name), text).unwrap();
    write("before.sql", SCHEMA);
    write(
        "after.sql",
        &SCHEMA.replace(", key idx_country (country_id)", ""),
    );
    write("old.sql", "select id from orders where country_id = 1;");
    write(
        "new.sql",
        "select id from orders where country_id = 1;\nselect id from countries where continent = 'x';",
    );
    let diff = [
        "diff",
        "--strict",
        "--before",
        "before.sql",
        "--after",
        "after.sql",
        "--before-queries",
        "old.sql",
        "--after-queries",
        "new.sql",
    ];
    assert_eq!(weir(&folder, &diff).0, Some(1));
    write("other.toml", &small("orders", "full-scan"));
    let with = [&diff[..], &["--config", "other.toml"]].concat();
    let (code, out, _) = weir(&folder, &with);
    // The new query still fails it.
    assert!(
        code == Some(1) && out.contains("0 got worse\n1 new problems ignored"),
        "{out}"
    );
    write(
        "weir.toml",
        &(small("orders", "full-scan")
            + &small("countries", "full-scan")
            + &small("gone", "full-scan")),
    );
    let (code, out, err) = weir(&folder, &diff);
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains("full-scan at new.sql:2: countries is small"),
        "{out}"
    );
    assert!(err.contains("table `gone` is not in the schema"), "{err}");
    let (_, json, _) = weir(&folder, &[&diff[..], &["--json"]].concat());
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json["ignored"].as_array().unwrap().len(), 2);
    write("weir.toml", "[[ignore]]");
    let (code, _, err) = weir(&folder, &diff);
    assert!(code == Some(2) && err.contains("weir.toml: "), "{err}");
    let missing = [&diff[..], &["--config", "nowhere.toml"]].concat();
    assert_eq!(weir(&folder, &missing).0, Some(2));
    std::fs::remove_dir_all(&folder).unwrap();
}

// The rest are cases that a review found.

/// However small `countries` is, these read many orders.
#[test]
fn tables_in_subqueries_count() {
    for sql in [
        "select c.id, (select count(*) from orders o where o.country_id = c.id) s from countries c order by s limit 5",
        "select c.id from countries c where exists (select 1 from orders o where o.country_id = c.id) order by c.name limit 5",
        "select c.id from countries c where c.id in (select o.country_id from orders o) order by c.name limit 5",
        "select n from (select c.name n from countries c where exists (select 1 from orders o where o.country_id = c.id)) t order by n limit 5",
        "delete from countries where id in (select o.country_id from orders o) order by name limit 5",
    ] {
        let open = check(sql, &small("countries", "limit-not-bounding")).0;
        assert!(open.contains(&"limit-not-bounding"), "{sql}: {open:?}");
        let both =
            small("countries", "limit-not-bounding") + &small("orders", "limit-not-bounding");
        let open = check(sql, &both).0;
        assert!(!open.contains(&"limit-not-bounding"), "{sql}: {open:?}");
    }
    // Here the subquery only runs for the five rows that are returned.
    let after = "select c.id, (select count(*) from orders o where o.country_id = c.id) s from countries c order by c.name limit 5";
    assert!(
        !check(after, &small("countries", "limit-not-bounding"))
            .0
            .contains(&"limit-not-bounding")
    );
}

#[test]
fn a_recursion_reads_what_it_starts_from() {
    let sql = "with recursive t(id, status) as (select id, status from orders where id > 5 union all
        select c.id, c.name from t join countries c on c.continent = t.status where t.status = 'x' or c.name = 'y') select * from t";
    assert!(check(sql, "").0.contains(&"or-across-columns"));
    assert!(
        check(sql, &small("countries", "or-across-columns"))
            .0
            .contains(&"or-across-columns")
    );
}

#[test]
fn an_ignored_scan_does_not_excuse_one_behind_a_view() {
    let view = |body: &str| format!("{SCHEMA}\ncreate view v as {body};");
    let before = view("select id, name label from countries");
    for join in ["orders o join countries c", "countries c join orders o"] {
        let after = view(&format!(
            "select c.id, c.name label from {join} on o.status = c.name"
        ));
        let found = change(
            &before,
            &after,
            "select id from v where label = 'x'",
            &small("countries", "full-scan"),
        );
        assert!(!found.worse.is_empty(), "{join}");
    }
}

/// Runs what `diff` does with separate files. Returns names that got worse and better.
fn renamed(old: &[&str], new: &[&str], config: &str) -> (Vec<String>, Vec<String>) {
    let catalog = catalog(SCHEMA);
    let all = |names: &[&str], sql: &str| -> Vec<Statement> {
        names
            .iter()
            .map(|n| one(&format!("-- name: {n}\n{sql}"), &catalog))
            .collect()
    };
    let config = read(config);
    let (mut worse, mut better) = (vec![], vec![]);
    for sql in [
        "select id from orders order by status limit 5",
        "select id from orders where status = 'x'",
    ] {
        let old = all(old, sql);
        for s in all(new, sql) {
            let Match::Same(o) = Queries::new(&old).find(&s) else {
                panic!("the text is the same")
            };
            let change = compare((o, &catalog), (&s, &catalog), &config);
            worse.extend(change.worse.iter().map(|_| s.name.clone().unwrap()));
            better.extend(change.better.iter().map(|_| s.name.clone().unwrap()));
        }
    }
    (worse, better)
}

#[test]
fn one_text_under_two_names() {
    let config = "[[ignore]]\nquery = 'export'\nproblems = ['full-scan', 'limit-not-bounding']\nreason = 'nightly'";
    let none: Vec<String> = vec![];
    // Nothing changed.
    assert_eq!(
        renamed(&["export", "list"], &["export", "list"], config),
        (none.clone(), none.clone())
    );
    assert_eq!(
        renamed(&["list", "export"], &["export", "list"], config),
        (none.clone(), none.clone())
    );
    // What was said about one name does not hold for a new one.
    assert_eq!(
        renamed(&["export"], &["export", "list"], config).0,
        ["list", "list"]
    );
    // Ignoring it does not fix it.
    assert_eq!(
        renamed(&["list"], &["export"], config),
        (none.clone(), none)
    );
}

#[test]
fn entries_without_effect() {
    let empty = "[[ignore]]\nquery = ''\nproblems = ['full-scan']\nreason = 'r'";
    assert!(
        Ignores::read(empty, &MYSQL)
            .err()
            .unwrap()
            .contains("`query` is empty")
    );
    let catalog = catalog(&format!(
        "{SCHEMA}\ncreate view v as select id, status from orders;"
    ));
    let notes = read(&small("v", "full-scan")).notes(&catalog);
    assert!(
        notes
            .into_iter()
            .eq(["`v` is a view, list the tables it reads instead"])
    );
    assert!(
        read(&small("v", "read-only-view"))
            .notes(&catalog)
            .is_empty()
    );
}
