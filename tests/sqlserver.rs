use weir::analyze::analyze;
use weir::catalog::Catalog;
use weir::diff::{Match, Queries, compare};
use weir::lower::lower_script;
use weir::rules::SQLSERVER;

const SCHEMA: &str = "
CREATE TABLE [dbo].[t] ([id] int NOT NULL GENERATED ALWAYS AS IDENTITY, [a] int NOT NULL, [b] int, [v] varchar(20) COLLATE SQL_Latin1_General_CP1_CI_AS NOT NULL, [w] varchar(20) COLLATE Latin1_General_CI_AS NOT NULL DEFAULT 0, [n] nvarchar(20) COLLATE Latin1_General_CI_AS NOT NULL, [c] datetime2 NOT NULL DEFAULT 0);
CREATE TABLE [dbo].[o] ([id] int NOT NULL GENERATED ALWAYS AS IDENTITY, [t_id] int NOT NULL, [k] int);
ALTER TABLE [dbo].[t] ADD CONSTRAINT [pk_t] PRIMARY KEY CLUSTERED ([id]);
ALTER TABLE [dbo].[o] ADD CONSTRAINT [pk_o] PRIMARY KEY ([id]);
CREATE CLUSTERED INDEX [co] ON [dbo].[o] ([t_id], [id]);
CREATE INDEX [ia] ON [dbo].[t] ([a]);
CREATE UNIQUE INDEX [ub] ON [dbo].[t] ([b]);
CREATE INDEX [iv] ON [dbo].[t] ([v]);
CREATE INDEX [iw] ON [dbo].[t] ([w]);
CREATE INDEX [in] ON [dbo].[t] ([n]);
CREATE INDEX [ic] ON [dbo].[t] ([c]);
CREATE INDEX [part] ON [dbo].[t] ([c], [a]) WHERE ([b]=(1));";

fn codes(sql: &str) -> Vec<&'static str> {
    let catalog = Catalog::read(SCHEMA, &SQLSERVER).unwrap();
    let statements = lower_script(sql, "q.sql", &catalog).unwrap();
    analyze(&statements[0], &catalog)
        .iter()
        .map(|d| d.code)
        .collect()
}

#[test]
fn text_types() {
    // The slow query that drivers cause by sending text as nvarchar.
    assert_eq!(
        codes("select id from t where v = N'x'"),
        ["full-scan", "converted-column"]
    );
    assert_eq!(
        codes("-- params: @p0 nvarchar(4000), @p1 int\nselect id from t where v = @p0"),
        ["full-scan", "converted-column"]
    );
    assert_eq!(
        codes("select id from t where v = 5"),
        ["full-scan", "converted-column"]
    );
    for sql in [
        "select id from t where v = 'x'",
        "-- params: @p0 varchar(8000)\nselect id from t where v = @p0",
        "-- params: @p0 nvarchar(4000)\nselect id from t where n = @p0",
        "select id from t where n = N'x'",
        // Windows collations sort both types alike, so the index still works.
        "select id from t where w = N'x'",
        "select id from t where n = 'x'",
        "select id from t where v like 'x%'",
        "select id from t where v = @unknown",
    ] {
        assert!(codes(sql).is_empty(), "{sql}: {:?}", codes(sql));
    }
}

#[test]
fn top_and_order() {
    for sql in [
        "select top 3 id from t order by id, v",
        "select top (3) a from t where a = 1 order by id",
        "select distinct top 3 n from t",
        "select top 3 n from t group by n",
        "select id from t order by a offset 0 rows fetch next 5 rows only",
        "select top 3 k from o union select a from t",
    ] {
        assert!(codes(sql).is_empty(), "{sql}: {:?}", codes(sql));
    }
    assert_eq!(
        codes("select top 3 id from t order by a, v"),
        ["limit-not-bounding"]
    );
    assert_eq!(
        codes("select top 3 n, count(*) from t group by n order by count(*)"),
        ["limit-not-bounding"]
    );
}

#[test]
fn grouping_and_functions() {
    assert_eq!(
        codes("select id, v, count(*) from t group by id"),
        ["redundant-aggregate", "arbitrary-value"]
    );
    assert!(codes("select id from t where cast(c as date) = '2026-01-01'").is_empty());
    assert_eq!(
        codes("select id from t where year(c) = 2026"),
        ["full-scan", "wrapped-column"]
    );
    // A unique index holds one NULL, so NULL forms a group of one as well.
    assert_eq!(
        codes("select b, count(*) from t group by b"),
        ["redundant-aggregate"]
    );
}

#[test]
fn t_sql() {
    for sql in [
        "SELECT TOP(1) [t].[id] FROM [t] WITH (NOLOCK, INDEX([ia])) WHERE [t].[a] = 1",
        "INSERT INTO [t] ([a], [v], [n]) OUTPUT INSERTED.[id] VALUES (@p0, @p1, @p2)",
        "UPDATE x SET x.a = 2 FROM [dbo].[t] AS x JOIN o ON o.t_id = x.id WHERE o.t_id = 5",
        "UPDATE [t] SET [a] = @p0 OUTPUT 1 WHERE [id] = @p1",
        "DELETE FROM [t] OUTPUT 1 WHERE [id] = @p0",
        "DELETE x FROM t x JOIN o ON o.t_id = x.id WHERE o.t_id = 5",
        "SELECT x.id, y.id FROM t x CROSS APPLY (SELECT TOP 1 o.id FROM o WHERE o.t_id = x.id ORDER BY o.id DESC) y WHERE x.id = 1",
        "SELECT x.id FROM t x OUTER APPLY (SELECT TOP 1 o.id FROM o WHERE o.t_id = x.id) y WHERE x.id = 1",
        "SELECT isnull(x.b, 0) FROM t x WHERE x.id = 1",
    ] {
        let found = codes(sql);
        assert!(
            found.iter().all(|c| *c == "not-modelled"),
            "{sql}: {found:?}"
        );
    }
    assert_eq!(
        codes("select id from t with (index(gone)) where a = 1"),
        ["missing-index", "not-modelled"]
    );
}

fn worse(before: &str, after: &str, sql: &str) -> Vec<&'static str> {
    let (before, after) = (
        Catalog::read(before, &SQLSERVER).unwrap(),
        Catalog::read(after, &SQLSERVER).unwrap(),
    );
    let old = lower_script(sql, "q.sql", &before).unwrap();
    let new = lower_script(sql, "q.sql", &after).unwrap();
    let change = compare((&old[0], &before), (&new[0], &after), &Default::default());
    change.worse.iter().map(|d| d.code).collect()
}

// The rest are cases that a review found, each confirmed on SQL Server 2022.

#[test]
fn single_nulls_and_outer_joins() {
    let schema = "CREATE TABLE fa (id int NOT NULL, n int); CREATE TABLE fb (id int NOT NULL, n int);
        ALTER TABLE fa ADD CONSTRAINT pa PRIMARY KEY CLUSTERED (id); ALTER TABLE fb ADD CONSTRAINT pb PRIMARY KEY CLUSTERED (id);
        ALTER TABLE fa ADD CONSTRAINT ua UNIQUE (n); ALTER TABLE fb ADD CONSTRAINT ub UNIQUE (n);";
    let catalog = Catalog::read(schema, &SQLSERVER).unwrap();
    for (sql, redundant) in [
        (
            "select a.n, b.n, count(*) from fa a full join fb b on b.id = a.id group by a.n, b.n",
            false,
        ),
        ("select a.n, count(*) from fa a group by a.n", true),
    ] {
        let found = analyze(&lower_script(sql, "q.sql", &catalog).unwrap()[0], &catalog);
        assert_eq!(
            found.iter().any(|d| d.code == "redundant-aggregate"),
            redundant,
            "{sql}"
        );
    }
}

#[test]
fn a_number_matches_several_texts() {
    let schema = "CREATE TABLE u (id int NOT NULL, code varchar(20) NOT NULL, a int);
        ALTER TABLE u ADD CONSTRAINT pu PRIMARY KEY CLUSTERED (id); ALTER TABLE u ADD CONSTRAINT uc UNIQUE (code);";
    let catalog = Catalog::read(schema, &SQLSERVER).unwrap();
    for (types, redundant) in [("@p0 int", false), ("@p0 varchar(20)", true)] {
        let sql = format!("-- params: {types}\nselect distinct a from u where code = @p0");
        let found = analyze(&lower_script(&sql, "q.sql", &catalog).unwrap()[0], &catalog);
        assert_eq!(
            found.iter().any(|d| d.code == "redundant-aggregate"),
            redundant,
            "{types}"
        );
    }
}

#[test]
fn inserts_that_name_no_columns() {
    let schema = "CREATE TABLE ord (id int NOT NULL GENERATED ALWAYS AS IDENTITY, name nvarchar(9), a int NOT NULL);
        CREATE TABLE cp (a int NOT NULL, c int GENERATED ALWAYS AS (0) STORED, b int NOT NULL);";
    let catalog = Catalog::read(schema, &SQLSERVER).unwrap();
    let codes = |sql: &str| -> Vec<&'static str> {
        analyze(&lower_script(sql, "q.sql", &catalog).unwrap()[0], &catalog)
            .iter()
            .map(|d| d.code)
            .collect()
    };
    assert!(codes("insert into ord values (N'x', 1)").is_empty());
    assert!(codes("insert into cp values (1, 2)").is_empty());
    assert_eq!(codes("insert into cp values (1, 2, 3)"), ["missing-value"]);
    assert_eq!(
        codes("insert into cp (a, b, c) values (1, 2, 3)"),
        ["generated-column"]
    );
    // Works after SET IDENTITY_INSERT, which is another statement.
    assert!(codes("insert into ord (id, name, a) values (1, N'x', 1)").is_empty());
}

#[test]
fn what_drivers_send() {
    for sql in [
        "select a, count_big(id) from t group by a",
        "select a, stdev(id), approx_count_distinct(b) from t group by a",
        "select id from t where a = @p2 order by id offset @p0 rows fetch next @p1 rows only",
        "select id from t where id = 1 option (recompile)",
        "delete from [x] from [t] as [x] where [x].[id] = 1",
        "insert into t (a, v, n) values (1, 'x', N'x') select SCOPE_IDENTITY() AS GENERATED_KEYS",
        "select convert(varchar(10), a) from t where id = 1",
        "select id from t where convert(date, c) = '2026-01-01'",
        "select x.id from t x where x.id in (select o.value from openjson(@ids) with (value int '$') o)",
        "merge t using (values (@p0, @p1, @p2, 0), (@p3, @p4, @p5, 1)) as i (a, v, n, _Position) on 1 = 0
         when not matched then insert (a, v, n) values (i.a, i.v, i.n) output inserted.id, i._Position",
    ] {
        assert!(codes(sql).is_empty(), "{sql}: {:?}", codes(sql));
    }
    assert!(codes("select a, count(*) from t group by rollup(a)").is_empty());
    assert_eq!(
        codes(
            "merge t using (values (1)) as i (a) on 1 = 0 when not matched then insert (a) values (i.a);"
        ),
        ["missing-value", "missing-value"]
    );
}

#[test]
fn breakage_between_schemas() {
    let dropped = SCHEMA
        .replace("[b] int, ", "")
        .replace("CREATE UNIQUE INDEX [ub] ON [dbo].[t] ([b]);\n", "")
        .replace(" WHERE ([b]=(1))", "");
    assert_eq!(
        worse(
            SCHEMA,
            &dropped,
            "delete from t output deleted.b where id = 1"
        ),
        ["not-understood"]
    );
    let paging = "select id, b from t order by id offset @p0 rows fetch next @p1 rows only";
    assert_eq!(worse(SCHEMA, &dropped, paging), ["not-understood"]);
    let guid = SCHEMA.replace("[a] int NOT NULL", "[a] uniqueidentifier NOT NULL");
    assert!(worse(SCHEMA, &guid, "select id from t where a = 5").contains(&"type-mismatch"));
}

#[test]
fn same_text_with_two_types_of_parameters() {
    let file = "-- params: @p0 varchar(20)\nselect id from t where v = @p0;\n-- params: @p0 nvarchar(20)\nselect id from t where v = @p0;";
    let catalog = Catalog::read(SCHEMA, &SQLSERVER).unwrap();
    let statements = lower_script(file, "q.sql", &catalog).unwrap();
    for s in &statements {
        assert!(
            matches!(Queries::new(&statements).find(s), Match::Same(o) if o.params == s.params)
        );
    }
}

#[test]
fn exported_details() {
    let schema = "CREATE TABLE p (a int NOT NULL, b int NOT NULL, g geography);
        ALTER TABLE p ADD CONSTRAINT pp PRIMARY KEY CLUSTERED (a, b DESC); CREATE INDEX i ON p (b) INCLUDE (a);";
    let catalog = Catalog::read(schema, &SQLSERVER).unwrap();
    let codes =
        |sql: &str| analyze(&lower_script(sql, "q.sql", &catalog).unwrap()[0], &catalog).len();
    assert_eq!(codes("select top 5 a from p order by a, b desc"), 0);
    assert_eq!(codes("select top 5 a from p order by a, b"), 1);
    assert_eq!(
        catalog.table("p").unwrap().indexes[1].describe(),
        "(b) include (a)"
    );
}
