CREATE TABLE [dbo].[orders] ([id] bigint NOT NULL GENERATED ALWAYS AS IDENTITY, [user_id] bigint NOT NULL, [code] varchar(20) COLLATE SQL_Latin1_General_CP1_CI_AS NOT NULL, [status] varchar(20) COLLATE Latin1_General_CI_AS NOT NULL, [created_at] datetime2 NOT NULL);
ALTER TABLE [dbo].[orders] ADD CONSTRAINT [pk_orders] PRIMARY KEY CLUSTERED ([id]);
CREATE INDEX [idx_user_created] ON [dbo].[orders] ([user_id], [created_at]);
CREATE INDEX [idx_code] ON [dbo].[orders] ([code]);
