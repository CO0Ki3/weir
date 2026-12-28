use weir::analyze::analyze;
use weir::catalog::Catalog;
use weir::lower::lower_script;
use weir::rules::SQLSERVER;

const SCHEMA: &str = "
CREATE TABLE [dbo].[t] ([id] int NOT NULL GENERATED ALWAYS AS IDENTITY, [a] int NOT NULL, [b] int, [v] varchar(20) COLLATE Latin1_General_CI_AS NOT NULL, [n] nvarchar(20) COLLATE Latin1_General_CI_AS NOT NULL, [c] datetime2 NOT NULL DEFAULT 0);
CREATE TABLE [dbo].[o] ([id] int NOT NULL GENERATED ALWAYS AS IDENTITY, [t_id] int NOT NULL, [k] int);
ALTER TABLE [dbo].[t] ADD CONSTRAINT [pk_t] PRIMARY KEY CLUSTERED ([id]);
ALTER TABLE [dbo].[o] ADD CONSTRAINT [pk_o] PRIMARY KEY ([id]);
CREATE CLUSTERED INDEX [co] ON [dbo].[o] ([t_id], [id]);
CREATE INDEX [ia] ON [dbo].[t] ([a]);
CREATE UNIQUE INDEX [ub] ON [dbo].[t] ([b]);
CREATE INDEX [iv] ON [dbo].[t] ([v]);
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
