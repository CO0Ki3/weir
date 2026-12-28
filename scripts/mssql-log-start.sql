-- Starts recording every statement that reaches a SQL Server, for tests.
--
--   sqlcmd -I -i scripts/mssql-log-start.sql
--   # run the tests, then
--   sqlcmd -I -d DATABASE -i scripts/mssql-log-read.sql -y 0 -o queries.log
if exists (select 1 from sys.server_event_sessions where name = 'weir')
    drop event session weir on server;
GO
-- A file of its own for each start, so that runs do not mix.
declare @sql nvarchar(max) = concat('create event session weir on server
    -- What drivers send with parameters, and what they send without.
    add event sqlserver.rpc_completed (action (sqlserver.database_name, sqlserver.session_id)),
    add event sqlserver.sql_batch_completed (action (sqlserver.database_name, sqlserver.session_id))
    add target package0.event_file (set filename = ''weir_', format(sysutcdatetime(), 'yyyyMMddHHmmssfff'), '.xel'', max_file_size = 256)
    with (max_dispatch_latency = 1 seconds, event_retention_mode = no_event_loss);');
exec (@sql);
GO
alter event session weir on server state = start;
GO
