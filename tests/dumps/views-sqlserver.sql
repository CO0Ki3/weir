CREATE TABLE [dbo].[c] ([id] int NOT NULL, [parent_id] int, [name] varchar(20) COLLATE SQL_Latin1_General_CP1_CI_AS);
CREATE TABLE [dbo].[t] ([id] int NOT NULL, [g] int NOT NULL, [a] int, [b] int, [s] varchar(20) COLLATE SQL_Latin1_General_CP1_CI_AS);
ALTER TABLE [dbo].[c] ADD CONSTRAINT [PK__c__3213E83F2B0C0843] PRIMARY KEY CLUSTERED ([id]);
ALTER TABLE [dbo].[t] ADD CONSTRAINT [PK__t__3213E83F26F85FF8] PRIMARY KEY CLUSTERED ([id]);
CREATE INDEX [ip] ON [dbo].[c] ([parent_id]);
CREATE INDEX [ig] ON [dbo].[t] ([g]);
CREATE INDEX [iga] ON [dbo].[t] ([g], [a]);
create view v1 as select id, g, a from t where b > 0

;
create view vg as select g, count(*) as n from t group by g

;
create view vj (x, y, z) as select t.id, t.g, c.name from t left join c on c.id = t.id

;
create view vo as select id, g from t

;
create view vr as select id, row_number() over (partition by g order by a) as n, g from t

;
create view vs with schemabinding as
-- a comment; with a semicolon
select id, g, a from dbo.t where b > 0 -- end

;
create view vu as select id, g from t union all select id, parent_id from c

;
create view vv as select * from v1 where g < 100

;
CREATE UNIQUE CLUSTERED INDEX [ux] ON [dbo].[vs] ([g], [id]);
CREATE TRIGGER [tro] INSTEAD OF INSERT ON [dbo].[vo];
