//! Scripts that change something only if it is needed, in the forms that projects have.
//! The answers were compared with MySQL 8.4 and PostgreSQL 17.

use weir::catalog::Catalog;
use weir::replay::Replay;
use weir::rules::{MYSQL, POSTGRESQL, Rules};

fn read(rules: &'static Rules, sql: &str) -> Result<(Catalog, Vec<u64>), String> {
    let mut replay = Replay::new(rules)?;
    replay.read(sql)?;
    let script = replay.script()?;
    Ok((Catalog::read(&script, rules)?, replay.guesses))
}

/// The columns of `t` with their types.
fn columns(rules: &'static Rules, sql: &str) -> String {
    let (catalog, _) = read(rules, sql).unwrap_or_else(|e| panic!("{e}\n{sql}"));
    let columns = &catalog.table("t").unwrap().columns;
    let shown = columns
        .iter()
        .map(|c| format!("{} {}", c.name, c.data_type));
    shown.collect::<Vec<_>>().join(", ")
}

const T: &str = "create table t (id integer, a character varying(20));\n";

fn block(body: &str) -> String {
    columns(&POSTGRESQL, &format!("{T}do $$ {body} $$;"))
}

#[test]
fn blocks_ask_the_schema() {
    let same = "id integer, a character varying(20)";
    let more = "id integer, a character varying(20), b integer";
    let add = "alter table t add b int;";
    let has = |column: &str| {
        format!(
            "exists (select 1 from information_schema.columns where table_name = 't' and table_schema = current_schema() and column_name = '{column}')"
        )
    };
    assert_eq!(
        block(&format!("begin if not {} then {add} end if; end", has("b"))),
        more
    );
    assert_eq!(
        block(&format!("begin if not {} then {add} end if; end", has("a"))),
        same
    );
    assert_eq!(
        block(&format!(
            "begin if {} then null; elsif 1 = 1 then {add} end if; end",
            has("b")
        )),
        more
    );
    let count = "<<here>> declare n int; other boolean := false; begin
        select count(*) into n from information_schema.columns where table_name = 't' and data_type = 'character varying' and character_maximum_length = 20;
        if n > 0 and not other then alter table t alter column a type varchar(30); end if; end";
    assert_eq!(block(count), "id integer, a character varying(30)");
    let regclass = format!(
        "begin if to_regclass('public.t') is not null and to_regclass('u') is null then {add} end if; end"
    );
    assert_eq!(block(&regclass), more);
    let text = "declare k varchar := 'b'; begin execute format('alter table %I add %s int', 't', k); execute 'alter table t drop column ' || k; end";
    assert_eq!(block(text), same);
}

#[test]
fn system_tables_can_be_joined() {
    let sql = "create table t (id int constraint odd primary key, a int);
        do $$ declare k varchar; begin
        k = (select conname from pg_catalog.pg_constraint con
            inner join pg_catalog.pg_class rel on rel.oid = con.conrelid
            inner join pg_catalog.pg_namespace nsp on nsp.oid = connamespace
            where rel.relname = 't' and con.contype = 'p' and nspname = 'public');
        if k <> 't_pkey' then execute format('alter table t rename constraint %s to t_pkey', k); end if; end $$;";
    let (catalog, _) = read(&POSTGRESQL, sql).unwrap();
    assert_eq!(
        catalog.table("t").unwrap().primary().unwrap().name,
        "t_pkey"
    );
}

#[test]
fn mistakes_can_be_caught() {
    let same = "id integer, a character varying(20)";
    let twice = "begin alter table t add b int; alter table t add a int; exception when duplicate_column then raise notice 'there'; end";
    // The mistake undoes the whole block.
    assert_eq!(block(twice), same);
    assert!(
        read(
            &POSTGRESQL,
            &format!("{T}do $$ begin alter table t add a int; end $$")
        )
        .is_err()
    );
    // What the word behind CONTINUE is makes no difference.
    let sql = "create table t (id int);\nDELIMITER //\ncreate procedure p() begin
        declare continue catcher for 1060 begin end;
        alter table t add id int; alter table t add b int; end//\nDELIMITER ;\ncall p();";
    assert_eq!(columns(&MYSQL, sql), "id int, b int");
    assert!(read(&MYSQL, &sql.replace("1060", "not found")).is_err());
    assert_eq!(columns(&MYSQL, &sql.replace("continue", "exit")), "id int");
}

#[test]
fn loops_are_followed_while_they_are_clear() {
    let retry = "declare n int := 0; begin loop n := n + 1; begin
        alter table t add column if not exists b int; return;
        exception when lock_not_available then if n >= 40 then raise exception 'no'; end if; perform pg_sleep(5); end; end loop; end";
    assert_eq!(
        block(retry),
        "id integer, a character varying(20), b integer"
    );
    let rows = "declare r record; begin for r in select x from y loop execute r.x; end loop; end";
    assert!(
        read(&POSTGRESQL, &format!("do $$ {rows} $$"))
            .unwrap_err()
            .contains("a change in a loop")
    );
    // Rows alone change no table.
    assert!(read(&POSTGRESQL, "do $$ declare r record; begin for r in select x from y loop update z set a = r.x; end loop; end $$").is_ok());
}

#[test]
fn what_only_a_server_knows_is_noted() {
    let ask = |then: &str| {
        format!("{T}do $$ begin if (select count(*) from users) > 0 then {then} end if; end $$;")
    };
    let (catalog, guesses) = read(&POSTGRESQL, &ask("alter table t add b int;")).unwrap();
    assert!(catalog.table("t").unwrap().column("b").is_some());
    assert_eq!(guesses, [2]);
    // It would fail, so the condition was not met.
    let (_, guesses) = read(&POSTGRESQL, &ask("alter table t add a int;")).unwrap();
    assert!(guesses.is_empty());
    let two = ask("alter table t add b int; else alter table t add c int;");
    assert!(read(&POSTGRESQL, &two).unwrap_err().contains("whether"));
}

#[test]
fn prepared_statements_of_mysql_are_followed() {
    let add = |column: &str| {
        format!("create table t (id int);
            SET @db = DATABASE(); SET @t = \"t\"; SET @c = \"{column}\";
            SET @s = (SELECT IF((SELECT COUNT(*) FROM INFORMATION_SCHEMA.COLUMNS WHERE (table_name = @t) AND (table_schema = @db) AND (column_name = @c)) > 0,
                \"SELECT 1\", CONCAT(\"ALTER TABLE \", @t, \" ADD \", @c, \" TINYINT DEFAULT 0\")));
            PREPARE s FROM @s; EXECUTE s; DEALLOCATE PREPARE s;")
    };
    assert_eq!(columns(&MYSQL, &add("b")), "id int, b tinyint");
    assert_eq!(columns(&MYSQL, &add("id")), "id int");
    let unknown = "SET @s = (SELECT x FROM y); PREPARE s FROM @s; EXECUTE s;";
    assert!(
        read(&MYSQL, unknown)
            .unwrap_err()
            .contains("not understood")
    );
}

/// The changes of a procedure were left out without a word.
#[test]
fn procedures_of_mysql_do_what_they_say() {
    let sql = "create table t (id int primary key, a varchar(9), unique key u (a));
DELIMITER $$
DROP PROCEDURE IF EXISTS `DropIndexIfExists`$$
CREATE PROCEDURE `DropIndexIfExists`(IN tableName VARCHAR(128), IN indexName VARCHAR(128))
BEGIN
    DECLARE index_exists INT DEFAULT 0;
    SELECT COUNT(1) INTO index_exists FROM INFORMATION_SCHEMA.STATISTICS
    WHERE TABLE_NAME = tableName AND INDEX_NAME = indexName AND TABLE_SCHEMA = database();
    IF index_exists > 0 THEN
        SELECT CONCAT('INFO: ', indexName, ' on ', tableName);
        SET @stmt = CONCAT('ALTER TABLE ', tableName, ' DROP INDEX ', indexName);
        PREPARE st FROM @stmt; EXECUTE st; DEALLOCATE PREPARE st;
    ELSE
        SELECT 'INFO';
    END IF;
END$$
DELIMITER ;
CALL DropIndexIfExists('t', 'other');
CALL DropIndexIfExists('t', 'u');
";
    let (catalog, _) = read(&MYSQL, sql).unwrap();
    assert_eq!(catalog.table("t").unwrap().indexes.len(), 1);
}

#[test]
fn views_go_along_with_what_they_read() {
    let sql = "create table t (id int, a int);
        create view v as select id from t;
        create materialized view m as select v.id from v;
        create unique index i on m (id);
        create view w as select t.a from public.t;
        create view other as select 1 as v;";
    let left = |more: &str| {
        let (catalog, _) = read(&POSTGRESQL, &format!("{sql}{more}")).unwrap();
        catalog.views.keys().cloned().collect::<Vec<_>>().join(" ")
    };
    assert_eq!(
        left(
            "drop view v cascade; create materialized view m as select 1 as id; create unique index i on m (id);"
        ),
        "m other w"
    );
    assert_eq!(left("drop table t cascade;"), "other");
    assert_eq!(left("alter table t drop column a cascade;"), "m other v");
}

#[test]
fn tables_made_by_a_query_can_come_and_go() {
    let sql = "create table u as select own(1) as a; create index i on u (a); alter table u add b int; alter table u rename to w;";
    assert!(
        read(&POSTGRESQL, sql)
            .unwrap_err()
            .contains("line 1: the columns of `u` are not known")
    );
    assert!(read(&POSTGRESQL, &format!("{sql} drop table w;")).is_ok());
}

#[test]
fn postgresql_copies_tables() {
    let sql = "create table l (id int primary key, a int not null default 3, b varchar(9) unique, c int check (c > 0));
        create index lx on l (a) where a > 1;";
    let (catalog, _) = read(
        &POSTGRESQL,
        &format!(
            "{sql} create table t (like l including all); create table u (x int, like l, y int);"
        ),
    )
    .unwrap();
    let t = catalog.table("t").unwrap();
    let names: Vec<&str> = t.indexes.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["t_pkey", "t_b_key", "t_a_idx"]);
    assert!(t.column("a").unwrap().has_default);
    let u = catalog.table("u").unwrap();
    let names: Vec<&str> = u.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        (names.join(" ").as_str(), u.indexes.len()),
        ("x id a b c y", 0)
    );
    assert!(!u.column("id").unwrap().nullable && !u.column("a").unwrap().has_default);
}

#[test]
fn types_can_be_replaced() {
    let sql = "create type kind as enum ('a'); create table t (k kind not null default 'a');
        do $$ begin if not exists (select 1 from pg_type where typname = 'kind_new') then create type kind_new as enum ('b'); end if; end $$;
        alter table t alter column k type kind_new using (k::text::kind_new);
        alter type kind rename to kind_old; alter type \"kind_new\" rename to \"kind\"; drop type public.kind_old;
        do $$ begin if exists (select 1 from pg_type where typname = 'kind_old') then alter table t add b int; end if; end $$;";
    assert_eq!(columns(&POSTGRESQL, sql), "k kind");
}

#[test]
fn types_are_written_as_servers_do() {
    let one = |rules, kind: &str| {
        let shown = columns(rules, &format!("create table t (a {kind})"));
        shown.strip_prefix("a ").unwrap().replace(", ", ",")
    };
    for (kind, wanted) in [
        ("float(24)", "float"),
        ("float(30)", "double"),
        ("datetime(0)", "datetime"),
        ("dec", "decimal(10,0)"),
        ("numeric(5)", "decimal(5,0)"),
        ("char", "char(1)"),
        ("bit", "bit(1)"),
        ("int(5)", "int"),
        ("tinyint(1)", "tinyint(1)"),
        ("nvarchar(6)", "varchar(6)"),
        ("national char(4)", "char(4)"),
        ("long varchar", "mediumtext"),
        ("text(50)", "tinytext"),
        ("blob(100000)", "mediumblob"),
        ("varchar(5) byte", "varbinary(5)"),
        ("int8", "bigint"),
    ] {
        assert_eq!(one(&MYSQL, kind), wanted, "{kind}");
    }
    for (kind, wanted) in [
        ("float", "double precision"),
        ("float(24)", "real"),
        ("dec(5)", "numeric(5,0)"),
        ("char", "character(1)"),
        ("bit", "bit(1)"),
        ("varbit(5)", "bit varying(5)"),
        ("nchar(4)", "character(4)"),
        ("int array", "integer[]"),
        ("float[]", "double precision[]"),
    ] {
        assert_eq!(one(&POSTGRESQL, kind), wanted, "{kind}");
    }
}

#[test]
fn collations_follow_the_database_and_binary() {
    let sql = "create table before_it (a varchar(5));
        ALTER DATABASE CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;
        create table t (a varchar(5), b varchar(5) binary, c varchar(5) character set latin1 binary not null);
        create table u (a varchar(5)) charset latin2; alter table u modify a varchar(9) binary;";
    let (catalog, _) = read(&MYSQL, sql).unwrap();
    let of = |t: &str, c: &str| {
        let column = catalog.table(t).unwrap().column(c).unwrap();
        column.collation().unwrap().to_string()
    };
    assert_eq!(of("before_it", "a"), "utf8mb4_0900_ai_ci");
    assert_eq!(
        [of("t", "a"), of("t", "b"), of("t", "c"), of("u", "a")],
        [
            "utf8mb4_unicode_ci",
            "utf8mb4_bin",
            "latin1_bin",
            "latin2_bin"
        ]
    );
}

#[test]
fn names_of_postgresql_are_cut() {
    let name = "x".repeat(70);
    let sql = format!(
        "create table t (id int); create index {name} on t (id); drop index {}; create table {name} (id int); alter table {name}y add a int;",
        "x".repeat(63)
    );
    let (catalog, _) = read(&POSTGRESQL, &sql).unwrap();
    assert!(
        catalog
            .table(&"x".repeat(63))
            .unwrap()
            .column("a")
            .is_some()
    );
}

#[test]
fn a_procedure_can_try_until_it_works() {
    let sql = "create table t (id int);
CREATE PROCEDURE p()
BEGIN
    DECLARE tries INT DEFAULT 0;
    DECLARE failed BOOLEAN DEFAULT FALSE;
    DECLARE CONTINUE catcher FOR 1205 SET failed = TRUE;
    again: LOOP
        SET tries = tries + 1;
        SET failed = FALSE;
        ALTER TABLE t ADD COLUMN version BIGINT NOT NULL DEFAULT 1, ALGORITHM=INSTANT;
        IF NOT failed THEN LEAVE again; END IF;
        IF tries >= 40 THEN SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'no'; END IF;
        DO SLEEP(5);
    END LOOP again;
END;
CALL p();
DROP PROCEDURE p;";
    assert_eq!(columns(&MYSQL, sql), "id int, version bigint");
}

#[test]
fn a_name_can_have_the_month_in_it() {
    let sql = "create table t_old (id int); do $$ begin execute format('alter table t_old rename to t_%s;', to_char(current_timestamp + '1 month'::interval, 'YYYY_MM')); end $$;";
    let (catalog, guesses) = read(&POSTGRESQL, sql).unwrap();
    assert_eq!(catalog.tables().next().unwrap().0, "t_yyyy_mm");
    assert_eq!(guesses, [1]);
}

#[test]
fn a_schema_goes_with_all_that_is_in_it() {
    let sql = "create table t (id int primary key, x int); create schema r; create table r.a (id int primary key);
        alter table t add constraint f foreign key (x) references r.a (id);
        create view v as select id from r.a; create view r.w as select id from t; drop schema if exists r cascade; alter table t drop constraint if exists f;";
    let (catalog, _) = read(&POSTGRESQL, sql).unwrap();
    assert_eq!((catalog.tables().count(), catalog.views.len()), (1, 0));
    let identity = "create table t (id int not null); alter table t alter column id add generated by default as identity (sequence name public.t_id_seq start with 1 cache 1);";
    assert!(read(&POSTGRESQL, identity).is_ok());
}

#[test]
fn key_and_index_are_names_in_postgresql() {
    let sql = "create table t (key character varying(9) not null, index int, id int); alter table t add spatial int; alter table t add column fulltext int; create index on t (key);";
    assert_eq!(
        columns(&POSTGRESQL, sql),
        "key character varying(9), index integer, id integer, spatial integer, fulltext integer"
    );
}

/// The types were compared with PostgreSQL 17.
#[test]
fn columns_of_a_query_are_worked_out() {
    let start = "create table a (id int not null, n bigint default 3, s varchar(9), at timestamptz(3), f float); create view v (x, y) as select id, s from a;";
    let of = |query: &str| columns(&POSTGRESQL, &format!("{start} create table t {query};"));
    assert_eq!(
        of("as select * from a"),
        "id integer, n bigint, s character varying(9), at timestamp(3) with time zone, f double precision"
    );
    assert_eq!(
        of("(k, m) as select y, count(*) from v group by y with no data"),
        "k character varying(9), m bigint"
    );
    let union = "as select max(l) as l, max(o), id, max(n) = 1 as b from (select id, n, at as l, null::date as o from a union all select id, null, null, now()::date from a) group by id";
    assert_eq!(
        of(union),
        "l timestamp with time zone, max date, id integer, b boolean"
    );
    let more = "as with w as (select 1 as one, 'x' as two) select w.*, coalesce(null, a.n) + 1 as c, case when true then a.s end, exists (select 1), sum(a.id) as total from w join a on true group by 1, 2, 3, 4";
    assert_eq!(
        of(more),
        "one integer, two text, c bigint, case character varying(9), exists boolean, total bigint"
    );
    // What is not clear stays unknown.
    assert!(
        read(
            &POSTGRESQL,
            &format!("{start} create table t as select own_function(id) from a;")
        )
        .is_err()
    );
}

#[test]
fn long_names_of_postgresql_get_shorter() {
    let long = "a_table_name_that_is_rather_long_for_a_table";
    let column = "a_column_with_a_long_name_too_xx";
    let index = format!("create index on {long} ({column}, b);");
    let sql =
        format!("create table {long} ({column} int unique, b int primary key); {index} {index}");
    let (catalog, _) = read(&POSTGRESQL, &sql).unwrap();
    let mut names: Vec<&str> = catalog
        .table(long)
        .unwrap()
        .indexes
        .iter()
        .map(|i| i.name.as_str())
        .collect();
    names.sort();
    let start = "a_table_name_that_is_rather_l_a_column_with_a_long_name_to";
    let wanted = [
        format!("{start}_idx1"),
        format!("{start}o_idx"),
        format!("{start}o_key"),
        format!("{long}_pkey"),
    ];
    assert_eq!(names, wanted);
}

/// Cases of a review, each with what the server has afterwards.
#[test]
fn postgresql_does_the_same_as_these() {
    let t = "create table t (id int, a int);";
    let has = |c: &str| {
        format!(
            "exists (select 1 from information_schema.columns where table_schema = current_schema() and table_name = 't' and column_name = '{c}')"
        )
    };
    for (sql, wanted) in [
        // A mistake undoes tables, but not variables.
        ("do $$ declare done boolean := false; begin begin done := true; alter table t add a int; exception when duplicate_column then null; end; if done then alter table t add b int; end if; end $$;".to_string(), "id a b"),
        ("create type mood as enum ('a'); do $$ begin create type mood as enum ('b'); alter table t add b int; exception when duplicate_object then null; end $$;".into(), "id a"),
        ("do $$ begin alter table t add b int; raise exception 'no'; exception when others then null; end $$;".into(), "id a"),
        ("do $$ begin alter table t drop column b; exception when duplicate_column then null; when undefined_column then alter table t add c int; end $$;".into(), "id a c"),
        ("create view v as select id from t; do $$ begin drop view nope; exception when undefined_table then alter table t add b int; end $$;".into(), "id a b"),
        // The scope of a variable
        ("do $$ declare x text := 'b'; begin declare x text := 'c'; begin null; end; execute 'alter table t add ' || x || ' int'; end $$;".into(), "id a b"),
        // Functions
        ("create function f() returns void as $f$ begin alter table t add b int; end $f$ language plpgsql; select f(); drop function f();".into(), "id a b"),
        ("create function f(tbl text, col text, typ text default 'int') returns void as $f$ begin if not exists (select 1 from information_schema.columns where table_name = tbl and column_name = col) then execute format('alter table %1$I add %2$I %3$s', tbl, col, typ); end if; end $f$ language plpgsql; select f('t', 'b'); do $$ begin perform f(col => 'c', tbl => 't'); end $$; select f('t', 'a');".into(), "id a b c"),
        ("create procedure p() language sql as 'alter table t add b int'; call p();".into(), "id a b"),
        // Schemas
        ("create schema r; create table r.x (id int); do $$ begin if to_regclass('r.x') is not null and to_regclass('public.x') is null then alter table t add b int; end if; end $$;".into(), "id a b"),
        (format!("create schema app; set search_path to app; create table t (id int, z int); do $$ begin if {} and not {} then alter table public.t add b int; end if; end $$; reset search_path;", has("z"), has("a")), "id a b"),
        // System tables
        ("do $$ declare c text; begin select column_name into c from information_schema.columns where table_name = 't' order by ordinal_position desc limit 1; execute 'alter table t drop column ' || quote_ident(c); end $$;".into(), "id"),
        ("create type mood as enum ('a'); alter table t add m mood, add l int[]; do $$ begin if (select count(*) from information_schema.columns where table_name = 't' and data_type in ('USER-DEFINED', 'ARRAY')) = 2 then alter table t add b int; end if; end $$;".into(), "id a m l b"),
        ("create view v as select id as other from t; create materialized view m as select 1 as x; do $$ begin if exists (select 1 from information_schema.columns where table_name = 'v' and column_name = 'other') and not exists (select 1 from information_schema.tables where table_name = 'm') and exists (select 1 from pg_type where typname = 'uuid') then alter table t add b int; end if; end $$;".into(), "id a b"),
        // Loops and CASE
        ("do $$ declare c text; begin foreach c in array array['b', 'c'] loop execute format('alter table t add %I int', c); end loop; for i in 1..2 loop execute 'alter table t add n' || i || ' int'; end loop; end $$;".into(), "id a b c n1 n2"),
        ("do $$ declare r record; begin for r in select table_name, column_name from information_schema.columns where table_name = 't' order by ordinal_position loop execute format('alter table %I rename column %I to %I', r.table_name, r.column_name, 'x_' || r.column_name); end loop; end $$;".into(), "x_id x_a"),
        ("do $$ declare k int := 2; begin case k when 1 then alter table t add b int; when 2, 3 then alter table t add c int; else null; end case; case when k = 1 then null; else alter table t add d int; end case; end $$;".into(), "id a c d"),
        // Quotes
        ("do $$ begin execute 'alter table t add b text default ''new'''; alter table t add c text default 'it''s'; end $$; do 'begin execute ''alter table t add d int''; end';".into(), "id a b c d"),
        // What CASCADE takes along
        ("create type mood as enum ('a'); alter table t add m mood; create type other as enum ('a'); alter table t add o other; drop type mood cascade;".into(), "id a o"),
        ("begin; alter table t add b int; rollback; begin; savepoint s; alter table t add c int; rollback to savepoint s; alter table t add d int; commit;".into(), "id a d"),
    ] {
        let sql = format!("{t} {sql}");
        let (catalog, _) = read(&POSTGRESQL, &sql).unwrap_or_else(|e| panic!("{e}\n{sql}"));
        let columns = &catalog.table("t").unwrap().columns;
        let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names.join(" "), wanted, "{sql}");
    }
}

#[test]
fn mysql_does_the_same_as_these() {
    let procedure = |body: &str| {
        format!(
            "DELIMITER //\n-- see https://example.com/a\ncreate procedure p() begin {body} end//\nDELIMITER ;\ncall p();"
        )
    };
    let on = |of: &str, then: &str| format!("declare continue catcher for {of} {then};");
    for (sql, wanted) in [
        // It goes on inside of the inner block, too.
        (procedure(&(on("sqlexception", "begin end") + " if 1 = 1 then alter table t add a int; alter table t add b int; end if;")), "id a b"),
        (procedure(&("declare dup int default 0;".to_string() + &on("1060", "set dup = 1") + " alter table t add a int; if dup = 0 then alter table t add b int; else alter table t add c int; end if;")), "id a c"),
        (procedure(&(on("sqlexception", "begin end") + " alter table t add x int, add a int; alter table t add b int;")), "id a b"),
        (procedure("declare x int default 1; begin declare x int default 0; set x = 0; end; if x = 1 then alter table t add b int; end if;"), "id a b"),
        (procedure("declare i int default 0; while i < 2 do set @s = concat('alter table t add c', i, ' int'); prepare s from @s; execute s; set i = i + 1; end while;"), "id a c0 c1"),
        (procedure("alter table t add b varchar(20) default 'http://x';"), "id a b"),
        // A parameter hides a column of the same name.
        ("create table u (id int, b int);\nDELIMITER //\ncreate procedure p(in table_name varchar(64), in column_name varchar(64)) begin if not exists (select * from information_schema.columns c where c.table_schema = database() and c.table_name = table_name and c.column_name = column_name) then set @s = concat('alter table ', table_name, ' add ', column_name, ' int'); prepare s from @s; execute s; end if; end//\nDELIMITER ;\ncall p('t', 'b'); call p('t', 'a');".into(), "id a b"),
        ("alter table t add n int unsigned, add x text; set @c = 0; select @c := count(*) from information_schema.columns where table_name = 't' and (data_type = 'int' or character_maximum_length > 1000); set @s = if(@c = 4, 'alter table t add b int', 'select 1'); prepare s from @s; execute s;".into(), "id a n x b"),
    ] {
        let sql = format!("create table t (id int, a int);\n{sql}");
        let (catalog, _) = read(&MYSQL, &sql).unwrap_or_else(|e| panic!("{e}\n{sql}"));
        let columns = &catalog.table("t").unwrap().columns;
        let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names.join(" "), wanted, "{sql}");
    }
}

#[test]
fn only_views_that_depend_go_along() {
    let left = |sql: &str| {
        let (catalog, _) = read(&POSTGRESQL, sql).unwrap_or_else(|e| panic!("{e}\n{sql}"));
        catalog.views.keys().cloned().collect::<Vec<_>>().join(" ")
    };
    let t = "create table t (id int, note text); create table u (id int, note text);";
    for (sql, wanted) in [
        ("create table status (id int); create table o (id int, status text); create view v as select id, status from o; drop table status cascade;".to_string(), "v"),
        (format!("{t} create view v as with t as (select 1 as x) select x from t; drop table t cascade;"), "v"),
        (format!("{t} create schema r; create table r.t (id int); create view v as select id from r.t; drop table t cascade;"), "v"),
        (format!("{t} create view v as select u.note from u join t on t.id = u.id; alter table t drop column note cascade;"), "v"),
        (format!("{t} create view v as select x.* , (select count(*) from t) as n from u x; alter table t drop column note cascade;"), "v"),
        (format!("{t} create view v as select id from t; alter table t rename to w; drop table w cascade;"), ""),
        (format!("{t} create view v as select note from t; alter table t rename column note to b; alter table t drop column b cascade;"), ""),
        (format!("{t} create view v as select * from t; create view w as select id from v; alter view v rename to z; alter table t drop column note cascade;"), ""),
    ] {
        assert_eq!(left(&sql), wanted, "{sql}");
    }
}

#[test]
fn a_query_makes_the_columns_that_the_server_makes() {
    let start = "create table a (id int, b bigint, s varchar(9), x text, amount numeric(10,2), c char(5), i interval);";
    let of = |query: &str| columns(&POSTGRESQL, &format!("{start} create table t as {query};"));
    for (query, wanted) in [
        (
            "select coalesce(id, b) as p, case when true then 1 else 2.5 end as q, coalesce(s, '') as r, coalesce('', s) as v, coalesce(s, x) as w from a",
            "p bigint, q numeric, r character varying, v character varying, w character varying",
        ),
        (
            "select id as p from a union all select amount from a",
            "p numeric",
        ),
        (
            "select 1 as p, 'x' as q union all select 3000000000, 'y'::varchar(5)",
            "p bigint, q character varying",
        ),
        (
            "select max(s) as p, max(c) as q, sum(i) as r, nullif(s, '') as v from a group by s",
            "p text, q bpchar, r interval, v text",
        ),
        (
            "with w (k, v) as (select 1, 'x'::text) select * from w",
            "k integer, v text",
        ),
        (
            "select 1::int, now()::timestamptz as at, case when true then id else b end, (select s from a limit 1) from a",
            "int4 integer, at timestamp with time zone, b bigint, s character varying(9)",
        ),
    ] {
        assert_eq!(of(query), wanted, "{query}");
    }
    // A view keeps the columns that it had at first.
    let view = "create table o (id int); create view v as select * from o; alter table o add n int; create table t as select * from v;";
    assert_eq!(columns(&POSTGRESQL, view), "id integer");
    assert_eq!(
        columns(
            &POSTGRESQL,
            "create table o (id int, n int); select id into t from o;"
        ),
        "id integer"
    );
    for unclear in [
        "select * from a join a z using (id)",
        "select greatest(now(), current_date) as p",
        "select 1::own",
    ] {
        let sql = format!("{start} create table t as {unclear};");
        assert!(read(&POSTGRESQL, &sql).is_err(), "{unclear}");
    }
}

#[test]
fn types_of_two_schemas_stay_apart() {
    let start = "create type mood as enum ('a'); create schema app; create type app.mood as enum ('b'); create table t (m mood, o app.mood);";
    let of = |more: &str| columns(&POSTGRESQL, &format!("{start} {more}"));
    assert_eq!(
        of("alter type app.mood rename to feeling;"),
        "m mood, o app.feeling"
    );
    assert_eq!(
        of("alter type mood set schema app2;"),
        "m app2.mood, o app.mood"
    );
    assert_eq!(of("drop type app.mood cascade;"), "m mood");
    assert_eq!(of("drop schema app cascade;"), "m mood");
}

#[test]
fn rarer_types_are_written_as_servers_do() {
    let sql = "create table t (a tinyint(1) unsigned, b text(100) charset latin1, c varcharacter(5), d int unsigned zerofill, e serial, f decimal(0))";
    let (catalog, _) = read(&MYSQL, sql).unwrap();
    let t = catalog.table("t").unwrap();
    let types: Vec<&str> = t.columns.iter().map(|c| c.data_type.as_str()).collect();
    assert_eq!(
        types,
        [
            "tinyint unsigned",
            "tinytext",
            "varchar(5)",
            "int(10) unsigned zerofill",
            "bigint unsigned",
            "decimal(10,0)"
        ]
    );
    assert_eq!(t.indexes[0].name, "e");
    assert_eq!(
        columns(
            &POSTGRESQL,
            "create table t (a int[][], b int[3], c int array[4], d pg_catalog.int4, e bpchar(4))"
        ),
        "a integer[], b integer[], c integer[], d integer, e character(4)"
    );
}
