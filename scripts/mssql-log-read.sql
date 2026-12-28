-- Writes what mssql-log-start.sql recorded in the current database, as one JSON
-- object per line, for `weir collect --database sqlserver`.
set nocount on;

-- Leaves the file complete.
alter event session weir on server state = stop;

select (select e.x.value('(event/data[@name="statement" or @name="batch_text"]/value)[1]', 'nvarchar(max)') as sql
        for json path, without_array_wrapper)
from (
    select cast(event_data as xml) as x, file_name, file_offset
    from sys.fn_xe_file_target_read_file('weir*.xel', null, null, null)
) e
where e.x.value('(event/action[@name="database_name"]/value)[1]', 'sysname') = db_name()
order by e.file_name, e.file_offset;
