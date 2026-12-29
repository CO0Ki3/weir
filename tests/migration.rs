//! What `weir migration` says. `scripts/fuzz_migration.py` compares the rules
//! with real servers, so these are only the cases around them.

use weir::ignore::Ignores;
use weir::migration::Migrations;
use weir::rules::{MARIADB, MYSQL, ORACLE, POSTGRESQL, Rules, SQLITE, SQLSERVER};

const T: &str = "create table t (id int primary key, a int, s varchar(20), d int not null);
    create table p (id int primary key);";

fn codes(schema: &str, rules: &'static Rules, sql: &str) -> Vec<&'static str> {
    let ignores = Ignores::default();
    let mut migrations = Migrations::new(schema, rules, &ignores).unwrap();
    let found = migrations.read(sql, "m.sql").unwrap();
    let problems = found.into_iter().flat_map(|f| f.problems);
    problems.map(|d| d.code).collect()
}

fn mysql(sql: &str) -> Vec<&'static str> {
    codes(T, &MYSQL, sql)
}

fn postgres(sql: &str) -> Vec<&'static str> {
    codes(T, &POSTGRESQL, sql)
}

#[test]
fn new_tables_have_no_users() {
    let new = "create table n (id int primary key, a int);";
    assert!(mysql(&format!("{new} alter table n modify a bigint")).is_empty());
    assert!(postgres(&format!("{new} create index i on n (a)")).is_empty());
    // It is there already, so nothing is made.
    let known = "create table if not exists t (id int); alter table t modify a bigint";
    assert_eq!(mysql(known), ["blocks-writes"]);
}

#[test]
fn old_migrations_make_no_new_tables() {
    let old = "create table t (id int primary key, a int); alter table t modify a bigint";
    assert_eq!(mysql(old), ["blocks-writes"]);
}

#[test]
fn quick_forms_say_nothing() {
    let schema = "create table t (id int, email varchar(255)); create index i on t (email);";
    for sql in [
        "create index if not exists i on t (email)",
        "alter table t add column if not exists email varchar(255) not null unique",
        "create index j on only t (id)",
        "alter table t alter column email drop default",
    ] {
        assert!(codes(schema, &POSTGRESQL, sql).is_empty(), "{sql}");
    }
    let plain = "create table t (id int, email varchar(255));";
    let sql = "alter table t alter column email type citext";
    assert!(codes(plain, &POSTGRESQL, sql).is_empty());

    assert!(mysql("alter table t add constraint c check (a > 0) not enforced").is_empty());
    assert!(mysql("alter table t add column x int check (x > 0) not enforced").is_empty());
    assert_eq!(
        mysql("alter table t alter check c enforced"),
        ["blocks-writes"]
    );
    assert!(mysql("alter table t alter check c not enforced").is_empty());
}

#[test]
fn a_partition_is_checked_when_it_is_attached() {
    let attach = "alter table p attach partition t for values from (1) to (9)";
    assert_eq!(postgres(attach), ["blocks-table"]);
    let check = "alter table t add constraint c check (a >= 1 and a < 9) not valid;
        alter table t validate constraint c;";
    assert!(postgres(&format!("{check} {attach}")).is_empty());
}

#[test]
fn triggers_are_no_migration_of_rows() {
    for sql in [
        "create trigger x before delete on t for each row begin if old.a = 1 then delete from p; end if; delete from p; end;",
        "DELIMITER //\ncreate trigger x before delete on t for each row begin delete from p; end//\nDELIMITER ;\n",
    ] {
        let more = format!("{sql}\nalter table t modify a bigint;");
        assert_eq!(mysql(&more), ["blocks-writes"], "{sql}");
    }
}

#[test]
fn double_quotes_are_text_in_mysql() {
    let sql = "alter table t modify s varchar(300) comment \"it's full\"";
    assert_eq!(mysql(sql), ["blocks-writes"]);
}

#[test]
fn follows_names_and_columns() {
    for sql in [
        "alter table t rename to x; alter table x modify a bigint",
        "rename table t to x; alter table x modify a bigint",
        "alter table t change a b int; alter table t modify b bigint",
        "alter table t rename column a to b; alter table t modify b bigint",
        "alter table shop.t modify column `a` bigint",
    ] {
        assert_eq!(mysql(sql), ["blocks-writes"], "{sql}");
    }
    // The first makes it a bigint, so the second changes nothing.
    let twice = "alter table t modify a bigint; alter table t modify a bigint";
    assert_eq!(mysql(twice), ["blocks-writes"]);
    let swapped = "create table n (id int); drop table t; alter table n rename to t; alter table t engine=myisam";
    assert!(mysql(swapped).is_empty());
    let renamed = "alter table t rename a to b; alter table t alter b type bigint";
    assert_eq!(postgres(renamed), ["blocks-table"]);
}

#[test]
fn unchecked_foreign_keys_are_quick() {
    let key = "alter table t add foreign key (a) references p (id)";
    assert_eq!(mysql(key), ["blocks-writes"]);
    assert!(mysql(&format!("set foreign_key_checks = 0; {key}")).is_empty());
    let saved = "SET @OLD_FOREIGN_KEY_CHECKS=@@FOREIGN_KEY_CHECKS, FOREIGN_KEY_CHECKS=0;";
    assert!(mysql(&format!("{saved} {key}")).is_empty());
    let back = "SET FOREIGN_KEY_CHECKS=@OLD_FOREIGN_KEY_CHECKS;";
    assert_eq!(mysql(&format!("{saved} {back} {key}")), ["blocks-writes"]);
    let again = format!("set session foreign_key_checks=0; set foreign_key_checks=1; {key}");
    assert_eq!(mysql(&again), ["blocks-writes"]);
}

#[test]
fn proven_columns_need_no_search() {
    let set = "alter table t alter column a set not null";
    assert_eq!(postgres(set), ["blocks-table"]);
    let check = "alter table t add constraint c check (a is not null) not valid;";
    let validate = "alter table t validate constraint c;";
    assert!(postgres(&format!("{check} {validate} {set}")).is_empty());
    // Old rows have not been looked at.
    assert_eq!(postgres(&format!("{check} {set}")), ["blocks-table"]);
    // It is NOT NULL already.
    assert!(postgres("alter table t alter column d set not null").is_empty());
}

#[test]
fn required_columns_fail_on_rows() {
    let add = "alter table t add column x int not null";
    assert_eq!(postgres(add), ["fails-on-rows"]);
    assert!(postgres(&format!("{add} default 0")).is_empty());
    // MySQL takes 0 for a number, but has no date to take.
    assert!(mysql(add).is_empty());
    let date = "alter table t add column x datetime not null";
    assert_eq!(mysql(date), ["fails-on-rows", "rebuilds-table"]);
    assert!(mysql(&format!("{date} default current_timestamp")).is_empty());
}

#[test]
fn writes_to_every_row() {
    for sql in ["update t set a = 1", "delete from t"] {
        assert_eq!(mysql(sql), ["writes-every-row"], "{sql}");
        assert_eq!(postgres(sql), ["writes-every-row"], "{sql}");
    }
    for sql in [
        "update t set a = 1 where a is null",
        "update t join p on p.id = t.a set t.a = 1",
        "delete from t limit 100",
        "create table n (id int); insert into n select id from t; update n set id = 1",
        "update elsewhere set a = 1",
    ] {
        assert!(mysql(sql).is_empty(), "{sql}");
    }
}

#[test]
fn versions_of_mariadb_differ() {
    let sql = "alter table t modify a bigint";
    let dump = |version: &str| format!("-- Server version\t{version}\n{T}");
    for (version, expected) in [
        ("10.11.8-MariaDB-ubu2204", "blocks-writes"),
        ("11.1.2-MariaDB", "blocks-writes"),
        ("11.4.2-MariaDB", "rebuilds-table"),
        ("12.0.1-MariaDB", "rebuilds-table"),
    ] {
        assert_eq!(
            codes(&dump(version), &MARIADB, sql),
            [expected],
            "{version}"
        );
    }
}

#[test]
fn undo_parts_are_left_out() {
    let sql =
        "-- +goose Up\ncreate table n (id int);\n-- +goose Down\nalter table t modify a bigint;";
    assert!(mysql(sql).is_empty());
}

#[test]
fn what_ran_before_is_skipped() {
    let ignores = Ignores::default();
    let mut migrations = Migrations::new(T, &MYSQL, &ignores).unwrap();
    // Each side of a comparison has a database of its own.
    migrations
        .know("alter table base.t modify a bigint;")
        .unwrap();
    let sql = "ALTER TABLE branch.t MODIFY a bigint; alter table branch.t modify s varchar(99);";
    let found = migrations.read(sql, "m.sql").unwrap();
    assert_eq!(found.len(), 1);
    assert!(found[0].sql.contains("varchar(99)"));
    // A setting is no change, so it holds although it was there before.
    let mut migrations = Migrations::new(T, &MYSQL, &ignores).unwrap();
    migrations.know("set foreign_key_checks = 0;").unwrap();
    let sql = "set foreign_key_checks = 0; alter table t add foreign key (a) references p (id);";
    assert!(migrations.read(sql, "m.sql").unwrap().is_empty());
}

#[test]
fn can_be_ignored() {
    let text = "[[ignore]]\ntables = ['t']\nproblems = ['blocks-writes']\nreason = '50 rows'";
    let ignores = Ignores::read(text, &MYSQL).unwrap();
    let mut migrations = Migrations::new(T, &MYSQL, &ignores).unwrap();
    let found = migrations.read("alter table t modify a bigint", "m.sql");
    let found = found.unwrap();
    assert_eq!(found[0].problems[0].ignored.as_deref(), Some("50 rows"));
}

#[test]
fn unknown_columns_and_databases_are_told() {
    let found = mysql("alter table t modify nothing bigint");
    assert_eq!(found, ["not-understood"]);
    let ignores = Ignores::default();
    assert!(Migrations::new(T, &SQLITE, &ignores).is_err());
}

#[test]
fn a_folder_is_read_in_order() {
    let folder = std::env::temp_dir().join(format!("weir-migrations-{}", std::process::id()));
    std::fs::create_dir_all(folder.join("db")).unwrap();
    let write = |name: &str, text: &str| std::fs::write(folder.join(name), text).unwrap();
    write("schema.sql", T);
    write("db/V10__type.sql", "alter table t modify b bigint;");
    write("db/V9__name.sql", "alter table t rename column a to b;");
    write("db/U10__undo.sql", "alter table t modify s text;");
    write("db/11_x.down.sql", "alter table t modify s text;");
    write(
        "db/V9.1__breakdown.sql",
        "\u{feff}alter table t engine=myisam;",
    );
    let run = |more: &[&str]| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_weir"));
        command.args(["migration", "--schema", "schema.sql", "db"]);
        let output = command.args(more).current_dir(&folder).output().unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        (text, output.status.code().unwrap())
    };
    let ((text, code), (_, strict)) = (run(&[]), run(&["--strict"]));
    std::fs::remove_dir_all(&folder).unwrap();
    let (first, second) = (
        text.find("V9.1__breakdown.sql:1"),
        text.find("V10__type.sql:1"),
    );
    assert!(first.is_some() && first < second, "{text}");
    assert!(text.ends_with("2 statements get in the way of others\n"));
    assert!(!text.contains("undo") && !text.contains(".down.") && !text.contains("not-understood"));
    assert_eq!((code, strict), (0, 1));
}

#[test]
fn logs_show_migrations() {
    use weir::collect::Collector;
    let log = "2026-12-28T01:00:00.000001Z\t   10 Query\tALTER TABLE t MODIFY s varchar(20)
2026-12-28T01:00:00.000001Z\t   10 Query\tALTER TABLE t MODIFY s varchar(30)
2026-12-28T01:00:00.000001Z\t   10 Query\t/* tool */ create index i on t (a)
2026-12-28T01:00:00.000001Z\t   10 Query\tcreate table flyway_schema_history (id int)
2026-12-28T01:00:00.000001Z\t   10 Query\tselect * from t where id = 1
2026-12-28T01:00:00.000001Z\t   10 Query\tcreate temporary table x (id int)
";
    let mut collector = Collector::new(&MYSQL).with_changes();
    collector.read(log.as_bytes()).unwrap();
    let changes = collector.changes();
    assert_eq!(changes.len(), 3, "{changes:?}");
    assert!(changes[1].ends_with("varchar(30)"));
    assert_eq!(collector.finish().queries.len(), 1);
}

#[test]
fn collected_migrations_can_be_read_again() {
    use weir::chunk::terminated;
    use weir::collect::Collector;
    let entries = [
        r"alter table t add column p text default E'it\'s \\ \n'",
        "alter table t alter column s type int -- shorter",
        "begin; alter table t alter column a type bigint; commit;",
        "alter table t add column migrations pg_catalog.int8",
        "create index pg_t on t (a)",
    ];
    let line = |sql: &str| {
        let message = serde_json::Value::from(format!("statement: {sql}"));
        format!("{{\"session_id\": \"1\", \"message\": {message}}}\n")
    };
    let log: String = entries.iter().map(|e| line(e)).collect();
    let mut collector = Collector::new(&POSTGRESQL).with_changes();
    collector.read(log.as_bytes()).unwrap();
    let changes = collector.changes();
    assert_eq!(changes.len(), 5, "{changes:?}");
    let script: Vec<String> = changes.iter().map(|c| terminated(c)).collect();
    let expected = ["blocks-table", "blocks-table", "blocks-writes"];
    assert_eq!(postgres(&script.join("\n")), expected, "{script:?}");
}

fn oracle(sql: &str) -> Vec<&'static str> {
    let schema = r#"CREATE TABLE "T" ("ID" NUMBER(18,0) NOT NULL, "A" NUMBER(9,0), "S" VARCHAR2(20), "D" DATE);
        ALTER TABLE "T" ADD CONSTRAINT "T_PK" PRIMARY KEY ("ID"); CREATE INDEX "T_A" ON "T" ("A");
        CREATE TABLE "P" ("ID" NUMBER(18,0) NOT NULL); ALTER TABLE "P" ADD CONSTRAINT "P_PK" PRIMARY KEY ("ID");"#;
    codes(schema, &ORACLE, sql)
}

#[test]
fn oracle_takes_several_changes_without_commas() {
    assert_eq!(
        oracle("ALTER TABLE t ADD (x NUMBER, y DATE) DROP COLUMN s"),
        ["blocks-writes"]
    );
    assert!(oracle("ALTER TABLE t ADD x NUMBER ADD y DATE").is_empty());
    assert!(oracle("ALTER TABLE t MODIFY (a NUMBER(12), s VARCHAR2(40))").is_empty());
    assert!(oracle("ALTER TABLE t ADD c CHAR(8); ALTER TABLE t MODIFY c CHAR(8)").is_empty());
    assert_eq!(
        oracle("ALTER TABLE t MODIFY (a NUMBER(12), s VARCHAR2(10))"),
        ["blocks-writes"]
    );
}

#[test]
fn oracle_refuses_some_types_once_there_are_rows() {
    assert_eq!(
        oracle("ALTER TABLE t MODIFY a NUMBER(5)"),
        ["fails-on-rows"]
    );
    assert_eq!(
        oracle("ALTER TABLE t MODIFY d VARCHAR2(30)"),
        ["fails-on-rows"]
    );
    assert_eq!(
        oracle("ALTER TABLE t ADD x NUMBER NOT NULL"),
        ["fails-on-rows"]
    );
    assert!(oracle("CREATE TABLE n (a NUMBER); ALTER TABLE n ADD x NUMBER NOT NULL; ALTER TABLE n MODIFY a DATE").is_empty());
}

#[test]
fn oracle_can_split_the_work() {
    assert!(oracle("ALTER TABLE t MODIFY a NOT NULL NOVALIDATE").is_empty());
    let steps = "CREATE UNIQUE INDEX u ON t (s) ONLINE; ALTER TABLE t ADD CONSTRAINT k UNIQUE (s) USING INDEX u NOVALIDATE;
        ALTER TABLE t ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES p (id) NOVALIDATE; ALTER TABLE t MODIFY CONSTRAINT f VALIDATE;
        ALTER TABLE t SET UNUSED (s); ALTER INDEX t_a REBUILD ONLINE";
    assert!(oracle(steps).is_empty());
    assert_eq!(oracle("ALTER INDEX t_a REBUILD"), ["blocks-writes"]);
    // As the log shows it for a primary key
    assert!(
        oracle(r#"CREATE UNIQUE INDEX "SHOP"."SYS_C008923" on "SHOP"."T"("ID") NOPARALLEL"#)
            .is_empty()
    );
}

#[test]
fn blocks_of_pl_sql_are_left_out() {
    let sql = "CREATE OR REPLACE TRIGGER g BEFORE INSERT ON t FOR EACH ROW
        BEGIN
          UPDATE p SET id = 1;
        END;
        /
        BEGIN
          DELETE FROM p;
        END;
        /
        ALTER TABLE t DROP COLUMN s;";
    assert_eq!(oracle(sql), ["blocks-writes"]);
}

fn sqlserver(sql: &str) -> Vec<&'static str> {
    let schema = "CREATE TABLE [dbo].[t] ([id] int NOT NULL, [a] int, [s] varchar(20) COLLATE Latin1_General_CI_AS, [m] varchar(max) COLLATE Latin1_General_CI_AS, [e] decimal(10,2));
        ALTER TABLE [dbo].[t] ADD CONSTRAINT [pk_t] PRIMARY KEY CLUSTERED ([id]); CREATE INDEX [t_a] ON [dbo].[t] ([a]);
        CREATE TABLE [dbo].[p] ([id] int NOT NULL); ALTER TABLE [dbo].[p] ADD CONSTRAINT [pk_p] PRIMARY KEY CLUSTERED ([id]);";
    codes(schema, &SQLSERVER, sql)
}

#[test]
fn t_sql_needs_no_semicolons() {
    let sql = "SET ANSI_NULLS ON
GO
ALTER TABLE [dbo].[t]
    ALTER COLUMN [a] bigint NULL
CREATE INDEX [x] ON [dbo].[t] ([s])
GO
CREATE PROCEDURE [dbo].[fill] AS
BEGIN
    UPDATE [dbo].[p] SET [id] = 1
    ALTER TABLE [dbo].[p] DROP CONSTRAINT [pk_p]
END
GO
ALTER TABLE t DROP COLUMN m
UPDATE t
    SET a = 1";
    assert_eq!(
        sqlserver(sql),
        ["blocks-table", "blocks-writes", "writes-every-row"]
    );
}

#[test]
fn scripts_of_ef_core_are_read() {
    let sql = "BEGIN TRANSACTION;
GO
IF NOT EXISTS (SELECT * FROM [__EFMigrationsHistory] WHERE [MigrationId] = N'1_A')
BEGIN
    ALTER TABLE [t] ADD [x] nvarchar(max) NOT NULL DEFAULT N'';
END;
GO
IF NOT EXISTS (SELECT * FROM [__EFMigrationsHistory] WHERE [MigrationId] = N'1_A')
BEGIN
    EXEC(N'CREATE UNIQUE INDEX [ix] ON [t] ([s]) WHERE [s] IS NOT NULL');
END;
GO
DECLARE @var0 sysname;
SELECT @var0 = [d].[name] FROM [sys].[default_constraints] [d];
IF @var0 IS NOT NULL EXEC(N'ALTER TABLE [t] DROP CONSTRAINT [' + @var0 + '];');
ALTER TABLE [t] ALTER COLUMN [s] varchar(40) NULL;
COMMIT;";
    assert_eq!(sqlserver(sql), ["blocks-table", "blocks-writes"]);
}

#[test]
fn sql_server_knows_when_rows_stay() {
    for quick in [
        "ALTER TABLE t ALTER COLUMN s varchar(30)",
        "ALTER TABLE t ADD x int NOT NULL DEFAULT 1, y date",
        "ALTER TABLE t DROP COLUMN s, COLUMN m",
        "ALTER TABLE t WITH NOCHECK ADD CONSTRAINT c CHECK (a > 0)",
        "CREATE INDEX x ON t (s) WITH (ONLINE = ON)",
        "EXEC sp_rename 'dbo.t.a', 'z', 'COLUMN'; ALTER TABLE t ALTER COLUMN z int NULL",
        "EXEC sp_rename 'dbo.t', 'u'; ALTER TABLE u ALTER COLUMN a int NULL",
    ] {
        assert!(sqlserver(quick).is_empty(), "{quick}");
    }
    for slow in [
        "ALTER TABLE t ALTER COLUMN s nvarchar(30)",
        "ALTER TABLE t ALTER COLUMN a smallint",
        "ALTER TABLE t ALTER COLUMN a int NOT NULL",
        "ALTER TABLE t ALTER COLUMN e decimal(12,2)",
        "ALTER TABLE t ALTER COLUMN m varchar(200)",
        "ALTER TABLE t ADD x int IDENTITY",
        "ALTER TABLE t DROP CONSTRAINT pk_t",
    ] {
        assert_eq!(sqlserver(slow), ["blocks-table"], "{slow}");
    }
    assert_eq!(
        sqlserver("ALTER TABLE t ADD x int NOT NULL"),
        ["fails-on-rows"]
    );
}

#[test]
fn batches_of_t_sql_hold_several_changes() {
    use weir::chunk::terminated;
    use weir::collect::Collector;
    let batches = [
        "CREATE TABLE [__EFMigrationsHistory] ([MigrationId] nvarchar(150) NOT NULL)",
        "SET NOCOUNT ON\nALTER TABLE [t]\n    ALTER COLUMN [a] bigint NULL\nCREATE UNIQUE NONCLUSTERED INDEX [x] ON [t] ([s])",
        "IF NOT EXISTS (SELECT 1 FROM [h]) EXEC(N'ALTER TABLE [t] ADD [y] int IDENTITY')",
        "EXEC sp_rename N'[t].[a]', N'b', N'COLUMN'",
        "SELECT [id] FROM [t] WHERE [a] = 1",
        "CREATE PROCEDURE q AS ALTER TABLE [t] DROP COLUMN [s]",
    ];
    let line = |sql: &&str| format!("{}\n", serde_json::json!({ "sql": sql, "session": 5 }));
    let log: String = batches.iter().map(line).collect();
    let mut collector = Collector::new(&SQLSERVER).with_changes();
    collector.read(log.as_bytes()).unwrap();
    let script: Vec<String> = collector.changes().iter().map(|c| terminated(c)).collect();
    assert_eq!(script.len(), 4, "{script:?}");
    let expected = ["blocks-table", "blocks-writes", "blocks-table"];
    assert_eq!(sqlserver(&script.join("\n")), expected, "{script:?}");
}

fn followed(schema: &str, rules: &'static Rules, sql: &str) -> Vec<weir::migration::Finding> {
    let ignores = Ignores::default();
    let mut migrations = Migrations::new(schema, rules, &ignores).unwrap();
    assert!(Migrations::has_scripts(sql), "{sql}");
    migrations.follow(schema).unwrap();
    migrations.read(sql, "m.sql").unwrap()
}

/// A script says the same as the statements that it runs.
#[test]
fn scripts_are_checked_inside() {
    let codes = |found: &[weir::migration::Finding]| -> Vec<&'static str> {
        let problems = found.iter().flat_map(|f| &f.problems);
        problems.map(|d| d.code).collect()
    };
    for sql in [
        "create index i on t (a)",
        "alter table t alter column a type bigint",
        "alter table t add constraint c check (a > 0)",
        "alter table t add column x int",
        "alter table t add constraint f foreign key (a) references p (id)",
    ] {
        let plain = postgres(sql);
        let quoted = sql.replace('\'', "''");
        for script in [
            format!("do $$ begin {sql}; end $$;"),
            format!(
                "do $$ begin if exists (select 1 from information_schema.tables where table_name = 't') then execute '{quoted}'; end if; end $$;"
            ),
            format!(
                "create function f() returns void as $f$ begin {sql}; end $f$ language plpgsql; select f();"
            ),
        ] {
            let found = followed(T, &POSTGRESQL, &script);
            assert_eq!(codes(&found), plain, "{script}");
            assert!(found.iter().all(|f| f.loc.line == 1), "{script}");
        }
    }
    for sql in [
        "alter table t modify a bigint",
        "alter table t add index i (a)",
        "alter table t drop primary key, add primary key (id, d)",
    ] {
        let plain = mysql(sql);
        for script in [
            format!(
                "set @s = if((select count(*) from information_schema.tables where table_name = 't') = 1, '{sql}', 'select 1');\nprepare s from @s;\nexecute s;"
            ),
            format!(
                "DELIMITER //\ncreate procedure p() begin {sql}; end//\nDELIMITER ;\ncall p();"
            ),
        ] {
            let found = followed(T, &MYSQL, &script);
            assert_eq!(codes(&found), plain, "{script}");
            let last = script.lines().count() as u64;
            assert!(found.iter().all(|f| f.loc.line == last), "{script}");
        }
    }
}

#[test]
fn scripts_that_do_nothing_or_too_much() {
    let ask = |c: &str| {
        format!(
            "do $$ begin if not exists (select 1 from information_schema.columns where table_name = 't' and column_name = '{c}') then alter table t alter column a type bigint; end if; end $$;"
        )
    };
    // The condition does not hold.
    assert!(followed(T, &POSTGRESQL, &ask("a")).is_empty());
    assert_eq!(followed(T, &POSTGRESQL, &ask("zz")).len(), 1);
    // A table that the script makes has no users.
    let new = "do $$ begin create table n (id int, a int); create index i on n (a); end $$;";
    assert!(followed(T, &POSTGRESQL, new).is_empty());
    let rows =
        "do $$ begin if (select count(*) from p) > 0 then create index i on t (a); end if; end $$;";
    let found = followed(T, &POSTGRESQL, rows);
    assert!(
        found[0].problems[0]
            .notes
            .iter()
            .any(|n| n.contains("only a server can tell"))
    );
    let unclear = "do $$ declare r record; begin for r in select x from p loop execute r.x; end loop; end $$;";
    let found = followed(T, &POSTGRESQL, unclear);
    assert_eq!(found[0].problems[0].code, "unclear-script");
    // What comes after it is still checked.
    let more = format!("{unclear}\ncreate index i on t (a);");
    assert_eq!(followed(T, &POSTGRESQL, &more).len(), 2);
}

#[test]
fn the_same_problem_is_written_once() {
    let folder = std::env::temp_dir().join(format!("weir-same-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("schema.sql"), T).unwrap();
    let run = |sql: &str, more: &[&str]| {
        std::fs::write(folder.join("m.sql"), sql).unwrap();
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_weir"));
        command.args([
            "migration",
            "--database",
            "postgresql",
            "--schema",
            "schema.sql",
            "m.sql",
        ]);
        let output = command.args(more).current_dir(&folder).output().unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    let four = "create index i on t (a);\ncreate index j on t (d);\ncreate index k on p (id);\ncreate index l on t (s);\n";
    let text = run(four, &[]);
    let all = run(four, &["--json"]);
    let two = run("create index i on t (a);\ncreate index j on t (d);\n", &[]);
    std::fs::remove_dir_all(&folder).unwrap();
    assert_eq!(text.matches("warning[").count(), 1, "{text}");
    assert!(
        text.contains(
            "- the same for 3 more statements:\n      `t` on lines 2, 4\n      `p` on line 3\n"
        ),
        "{text}"
    );
    assert!(text.ends_with("4 statements get in the way of others\n"));
    assert_eq!(all.matches("\"blocks-writes\"").count(), 4);
    assert_eq!(two.matches("warning[").count(), 2);
}

/// The line of the note about waiting, and how many more statements it is for.
fn waits(rules: &'static Rules, sql: &str) -> Option<(u64, usize)> {
    let ignores = Ignores::default();
    let mut migrations = Migrations::new(T, rules, &ignores).unwrap();
    migrations.read(sql, "m.sql").unwrap();
    let found = migrations.waiting()?;
    assert_eq!(found.problems[0].code, "waits-for-lock");
    let last = found.problems[0].notes.last().unwrap();
    let more = last
        .contains("more statement")
        .then(|| last.split(' ').next().unwrap());
    let more = more.map_or(0, |n| n.parse().unwrap_or(1));
    Some((found.loc.line, more))
}

/// Measured with an open transaction that had read the table: whether a plain SELECT waits
/// behind the change.
#[test]
fn queries_wait_behind_these() {
    for sql in [
        "alter table t add x int",
        "alter table t rename column a to z",
        "truncate table t",
        "alter table t rename to n",
        "alter table t alter column a set default 1",
    ] {
        assert_eq!(waits(&POSTGRESQL, sql), Some((1, 0)), "{sql}");
        assert_eq!(waits(&MYSQL, sql), Some((1, 0)), "{sql}");
        assert_eq!(waits(&MARIADB, sql), Some((1, 0)), "{sql}");
    }
    for sql in [
        "create index i on t (a)",
        "alter table t add constraint f foreign key (a) references p (id)",
        "create trigger g before insert on t for each row set new.a = 1",
    ] {
        assert_eq!(waits(&MYSQL, sql), Some((1, 0)), "{sql}");
        assert_eq!(waits(&POSTGRESQL, sql), None, "{sql}");
    }
    for sql in [
        "create index concurrently i on t (a)",
        "alter table t validate constraint c",
        "alter table t alter column a set statistics 100",
        "alter table t set (fillfactor = 90)",
        "create view v as select id from t",
        "create table n (id int); alter table n add x int",
    ] {
        assert_eq!(waits(&POSTGRESQL, sql), None, "{sql}");
    }
    let index = "create index i on t (a);\ndrop index";
    assert_eq!(waits(&POSTGRESQL, &format!("{index} i")), Some((2, 0)));
    assert_eq!(waits(&POSTGRESQL, &format!("{index} concurrently i")), None);
}

#[test]
fn a_limit_ends_the_waiting() {
    let change = "alter table t add x int;\nalter table t add y int;\nalter table p add x int;";
    assert_eq!(waits(&POSTGRESQL, change), Some((1, 2)));
    for limit in [
        "set lock_timeout = '5s'",
        "set local lock_timeout to 2000",
        "select set_config('lock_timeout', '3s', true)",
    ] {
        assert_eq!(
            waits(&POSTGRESQL, &format!("{limit};\n{change}")),
            None,
            "{limit}"
        );
    }
    for limit in [
        "set session lock_wait_timeout = 5",
        "set @@session.lock_wait_timeout = 5",
        "set lock_wait_timeout = @own",
    ] {
        assert_eq!(
            waits(&MYSQL, &format!("{limit};\n{change}")),
            None,
            "{limit}"
        );
    }
    // These take it back.
    for none in [
        "set lock_timeout = 0",
        "reset lock_timeout",
        "set lock_timeout to default",
    ] {
        let sql = format!(
            "set lock_timeout = '5s';\nalter table t add x int;\n{none};\nalter table t add y int;"
        );
        assert_eq!(waits(&POSTGRESQL, &sql), Some((4, 0)), "{none}");
    }
    assert_eq!(waits(&MARIADB, "alter table t nowait add x int"), None);
}

#[test]
fn a_limit_elsewhere_can_be_noted() {
    let ignores = Ignores::read(
        "[[ignore]]\nproblems = [\"waits-for-lock\"]\nreason = \"set for the role\"",
        &POSTGRESQL,
    )
    .unwrap();
    let mut migrations = Migrations::new(T, &POSTGRESQL, &ignores).unwrap();
    migrations.read("alter table t add x int", "m.sql").unwrap();
    let found = migrations.waiting().unwrap();
    assert_eq!(
        found.problems[0].ignored.as_deref(),
        Some("set for the role")
    );
    // Other problems need more than that.
    let all = "[[ignore]]\nproblems = [\"waits-for-lock\", \"blocks-table\"]\nreason = \"x\"";
    assert!(Ignores::read(all, &POSTGRESQL).is_err());
}
