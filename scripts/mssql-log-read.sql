-- Writes what mssql-log-start.sql recorded in the current database, as one JSON
-- object per line, for `weir collect --database sqlserver`.
set nocount on;

-- Leaves the file complete. It is already stopped if another database was read.
if exists (select 1 from sys.dm_xe_sessions where name = 'weir')
    alter event session weir on server state = stop;

declare @files nvarchar(300) = (
    select replace(cast(f.value as nvarchar(260)), '.xel', '*.xel')
    from sys.server_event_sessions s
    join sys.server_event_session_fields f on f.event_session_id = s.event_session_id
    where s.name = 'weir' and f.name = 'filename');

select (select e.x.value('(event/data[@name="statement" or @name="batch_text"]/value)[1]', 'nvarchar(max)') as sql,
               e.x.value('(event/action[@name="session_id"]/value)[1]', 'int') as session
        for json path, without_array_wrapper)
from (
    select cast(event_data as xml) as x, file_name, file_offset
    from sys.fn_xe_file_target_read_file(@files, null, null, null)
) e
where e.x.value('(event/action[@name="database_name"]/value)[1]', 'sysname') = db_name()
order by e.file_name, e.file_offset;
