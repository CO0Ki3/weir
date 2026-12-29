//! The schema that migrations lead to. `scripts/fuzz_replay.py` compares it with real
//! servers, so these are cases that it does not make.

use weir::catalog::Catalog;
use weir::replay::Replay;
use weir::rules::{MARIADB, MYSQL, POSTGRESQL, Rules, SQLITE};

fn replay(rules: &'static Rules, files: &[&str]) -> Result<Catalog, String> {
    let mut replay = Replay::new(rules)?;
    for file in files {
        replay.read(file)?;
    }
    let script = replay.script()?;
    Catalog::read(&script, rules).map_err(|e| format!("{e} in\n{script}"))
}

/// Columns with their types, and indexes with their parts.
fn shown(catalog: &Catalog, table: &str) -> String {
    let table = catalog.table(table).expect("the table is there");
    let columns = table.columns.iter().map(|c| {
        let null = if c.nullable { "" } else { "!" };
        format!("{} {}{null}", c.name, c.data_type)
    });
    let indexes = table.indexes.iter().map(|i| {
        let unique = if i.unique { "unique " } else { "" };
        format!("{unique}{}{}", i.name.to_lowercase(), i.describe())
    });
    let all: Vec<String> = columns.chain(indexes).collect();
    all.join("; ")
}

fn error(rules: &'static Rules, sql: &str) -> String {
    replay(rules, &[sql]).unwrap_err()
}

#[test]
fn several_files_lead_to_one_schema() {
    let first = "create table t (id int primary key, a int, b varchar(20));
        create index by_a on t (a);";
    let second = "alter table t rename column a to c, add d int not null after id;
        drop index by_a on t; create index by_b on t (b, c desc);";
    let found = replay(&MYSQL, &[first, second]).unwrap();
    let wanted = "id int!; d int!; c int; b varchar(20); unique primary(id); by_b(b, c desc)";
    assert_eq!(shown(&found, "t"), wanted);
}

#[test]
fn mysql_makes_indexes_for_foreign_keys() {
    let tables = "create table p (id int primary key);
        create table t (id int primary key, p int, q int, constraint f foreign key (p) references p (id));";
    let found = replay(&MYSQL, &[tables]).unwrap();
    assert!(shown(&found, "t").ends_with("f(p)"));
    // One that serves as well takes its place.
    let found = replay(&MYSQL, &[tables, "alter table t add index own (p, q)"]).unwrap();
    assert!(shown(&found, "t").ends_with("unique primary(id); own(p, q)"));
    // It stays if an old one only happens to serve later.
    let change = "alter table t add index own (q, p); alter table t drop column q";
    let found = replay(&MYSQL, &[tables, change]).unwrap();
    assert!(shown(&found, "t").ends_with("f(p); own(p)"));
}

#[test]
fn equal_keys_of_postgresql_become_one() {
    let sql = "create table t (id int primary key, a int unique, b int unique, unique (a), constraint k unique (b), unique (id));";
    let found = replay(&POSTGRESQL, &[sql]).unwrap();
    assert!(
        shown(&found, "t")
            .ends_with("b integer; unique t_pkey(id); unique t_a_key(a); unique k(b)")
    );
}

#[test]
fn options_that_the_parser_does_not_know_survive() {
    let sql = "create table t (id int not null, at date not null, a int, primary key (id, at), key i (a))
          partition by range (year(at)) (partition p0 values less than (2025), partition p1 values less than maxvalue);
        alter table t reorganize partition p1 into (partition p1 values less than (2026), partition p2 values less than maxvalue);
        alter table t alter index i invisible;";
    let found = replay(&MYSQL, &[sql]).unwrap();
    let table = found.table("t").unwrap();
    assert!(table.partitioned);
    assert_eq!(table.invisible.len(), 1);
}

#[test]
fn character_sets_are_followed() {
    let table = "create table t (id int primary key, a varchar(20), b text) charset latin1;";
    let collation = |change: &str| {
        let found = replay(&MYSQL, &[table, change]).unwrap();
        let table = found.table("t").unwrap();
        let of = |c: &str| table.column(c).unwrap().collation().unwrap().to_string();
        (of("a"), table.column("b").unwrap().data_type.clone())
    };
    let changed = collation("alter table t default charset utf8mb4 collate utf8mb4_bin");
    assert_eq!(changed, ("latin1_swedish_ci".into(), "text".into()));
    // The same text can take more bytes.
    let changed = collation("alter table t convert to character set utf8mb4 collate utf8mb4_bin");
    assert_eq!(changed, ("utf8mb4_bin".into(), "mediumtext".into()));
}

#[test]
fn json_of_mariadb_is_a_text() {
    let found = replay(&MARIADB, &["create table t (id int primary key, a json)"]).unwrap();
    assert!(shown(&found, "t").starts_with("id int(11)!; a longtext"));
}

#[test]
fn partitions_follow_their_parent() {
    let sql = "create table o (id bigint, c int, d date not null, primary key (id, d)) partition by range (d);
        create index on o (c);
        create table o1 partition of o for values from ('2025-01-01') to ('2026-01-01');
        alter table o rename c to e; alter table o add f text; create index on o (f);";
    let found = replay(&POSTGRESQL, &[sql]).unwrap();
    let wanted =
        "id bigint!; e integer; d date!; f text; unique o1_pkey(id, d); o1_c_idx(e); o1_f_idx(f)";
    assert_eq!(shown(&found, "o1"), wanted);
}

#[test]
fn names_of_postgresql_are_known() {
    let sql = "create table p (id serial primary key);
        create table t (id int primary key, a int unique, b int references p check (b > 0));
        alter table t drop constraint t_a_key; alter table t drop constraint t_b_fkey;
        alter table t drop constraint t_b_check; alter index t_pkey rename to k;";
    let found = replay(&POSTGRESQL, &[sql]).unwrap();
    assert_eq!(
        shown(&found, "t"),
        "id integer!; a integer; b integer; unique k(id)"
    );
    assert!(found.table("t").unwrap().foreign_keys.is_empty());
}

#[test]
fn views_and_functions_are_kept() {
    let sql = "create table s.t (id int primary key, a int);
        create view s.v as select id from s.t where a = 1; create view s.w as select 1; drop view s.w;
        create materialized view s.m as select a, count(*) n from s.t group by a; create unique index i on s.m (a);
        create function s.f() returns trigger language plpgsql as $$ begin new.a = 1; return new; end; $$;
        create trigger f before insert on s.t for each row execute function s.f();";
    let found = replay(&POSTGRESQL, &[sql]).unwrap();
    assert_eq!(found.views.keys().collect::<Vec<_>>(), ["m", "v"]);
    assert_eq!(found.table("m").unwrap().indexes.len(), 1);
    assert!(found.table("t").unwrap().filled_by_trigger);
}

#[test]
fn data_and_the_way_back_change_nothing() {
    let sql = "-- +goose Up\ncreate table t (id int primary key);\ninsert into t values (1);\n--> statement-breakpoint
        update t set id = 2;\n-- +goose Down\ndrop table t;";
    assert_eq!(replay(&MYSQL, &[sql]).unwrap().tables().count(), 1);
}

#[test]
fn what_is_not_understood_is_an_error() {
    let t = "create table t (id int primary key);\n";
    let cases = [
        (
            "alter table t frobnicate",
            "line 2: change to `t` is not understood",
        ),
        ("alter table u add a int", "line 2: table `u` is not known"),
        ("alter table t drop column a", "line 2: `a` is not known"),
        (
            "create table u as select own(1) as a",
            "line 2: the columns of `u` are not known",
        ),
        (
            "create table u (id ${id} primary key)",
            "line 2: the value of `${id}` is only known",
        ),
        (
            "do $$ declare r record; begin for r in select x from y loop execute r.x; end loop; end $$",
            "line 2: not understood",
        ),
    ];
    for (sql, wanted) in cases {
        let found = error(&POSTGRESQL, &format!("{t}{sql}"));
        assert!(found.starts_with(wanted), "{found}");
    }
    assert!(Replay::new(&SQLITE).is_err());
}

#[test]
fn one_statement_has_an_order_of_its_own() {
    let table = "create table t (id int primary key, a int, b int);";
    let wanted = "id integer!; b integer; a text!; unique t_pkey(id)";
    let change =
        "alter table t alter a drop default, alter a set not null, add a text, drop column a;";
    // The last DROP finds the old column, since the new one comes after it.
    let found = replay(&POSTGRESQL, &[table, change]).unwrap();
    assert_eq!(shown(&found, "t"), wanted);
    let change = "alter table t alter c set default 1, add c int";
    let found = replay(&MYSQL, &[table, change]).unwrap();
    assert!(found.table("t").unwrap().column("c").unwrap().has_default);
    let found = replay(
        &MYSQL,
        &[
            table,
            "alter table t add a date first, change a c int, modify b int first",
        ],
    )
    .unwrap();
    assert!(shown(&found, "t").starts_with("b int; a date; id int!; c int"));
}

#[test]
fn a_table_can_refer_to_itself_early() {
    let sql = "create table t (id int not null, up int references t, primary key (id));";
    let found = replay(&POSTGRESQL, &[sql]).unwrap();
    assert_eq!(found.table("t").unwrap().foreign_keys[0].references, ["id"]);
}

/// Dumps drop each table before they create it, whatever refers to it by then.
#[test]
fn keys_to_a_table_outlive_it_on_mysql() {
    let sql = "create table p (id int primary key, r_id int, constraint fk foreign key (r_id) references r (id));
        drop table if exists r;
        create table r (id int primary key);
        alter table p drop foreign key fk;";
    assert!(replay(&MYSQL, &[sql]).is_ok());
    let cascade = "create table r (id int primary key);
        create table p (id int primary key, r_id int, constraint fk foreign key (r_id) references r (id));
        drop table r cascade;
        alter table p drop constraint fk;";
    assert!(error(&POSTGRESQL, cascade).contains("`fk` is not known"));
}

#[test]
fn an_index_needs_its_columns() {
    let sql = |index: &str| {
        format!("create table t (id int, a varchar(20));\ncreate index i on t {index};")
    };
    for index in [
        "(lower(a), id)",
        "(id desc)",
        "using gin (a gin_trgm_ops)",
        "((id + 1))",
        "(a collate \"C\")",
        "(id) include (a)",
    ] {
        assert!(replay(&POSTGRESQL, &[&sql(index)]).is_ok(), "{index}");
    }
    assert!(replay(&MYSQL, &[&sql("(a(5), id)")]).is_ok());
    assert!(replay(&MYSQL, &[&sql("((lower(a)))")]).is_ok());
    for (rules, index) in [(&MYSQL, "(b(5))"), (&POSTGRESQL, "using btree (id, b)")] {
        assert_eq!(
            error(rules, &sql(index)),
            "line 2: column `t.b` is not known at this point"
        );
    }
}
