-- Writes the schema of a SQL Server database as statements that Weir reads.
-- SQL Server has no tool for this. Needs SQL Server 2017 or later.
--
--   sqlcmd -I -d DATABASE -i scripts/mssql-schema.sql -y 0 -o schema.sql
set nocount on;

select concat('CREATE TABLE ', quotename(s.name), '.', quotename(t.name), ' (', string_agg(cast(concat(
    quotename(c.name), ' ',
    -- Types such as geography have no system type of their own.
    coalesce(type_name(c.system_type_id), type_name(c.user_type_id)),
    case
        when type_name(c.system_type_id) in ('varchar', 'char', 'varbinary', 'binary') and c.max_length > 0 then concat('(', c.max_length, ')')
        when type_name(c.system_type_id) in ('nvarchar', 'nchar') and c.max_length > 0 then concat('(', c.max_length / 2, ')')
        when type_name(c.system_type_id) in ('varchar', 'nvarchar', 'varbinary') and c.max_length = -1 then '(max)'
        when type_name(c.system_type_id) in ('datetime2', 'datetimeoffset', 'time') then concat('(', c.scale, ')')
        when type_name(c.system_type_id) in ('decimal', 'numeric') then concat('(', c.precision, ',', c.scale, ')')
    end,
    case when c.collation_name is not null then concat(' COLLATE ', c.collation_name) end,
    case when c.is_nullable = 0 then ' NOT NULL' end,
    -- Weir only needs to know that the server fills these in.
    case when c.is_identity = 1 then ' GENERATED ALWAYS AS IDENTITY'
         when c.is_computed = 1 or type_name(c.system_type_id) = 'timestamp' then ' GENERATED ALWAYS AS (0) STORED'
         when c.default_object_id <> 0 or c.generated_always_type <> 0 then ' DEFAULT 0' end) as nvarchar(max)), ', ') within group (order by c.column_id), ');')
from sys.tables t
join sys.schemas s on s.schema_id = t.schema_id
join sys.columns c on c.object_id = t.object_id
where t.is_ms_shipped = 0
group by s.name, t.name
order by s.name, t.name;

select concat(
    case when i.is_primary_key = 1 or i.is_unique_constraint = 1
        then concat('ALTER TABLE ', quotename(s.name), '.', quotename(t.name), ' ADD CONSTRAINT ', quotename(i.name),
                    case when i.is_primary_key = 1 then ' PRIMARY KEY' else ' UNIQUE' end,
                    case when i.type = 1 then ' CLUSTERED' end, ' (')
        else concat('CREATE ', case when i.is_unique = 1 then 'UNIQUE ' end,
                    case when i.type = 1 then 'CLUSTERED ' end, 'INDEX ', quotename(i.name),
                    ' ON ', quotename(s.name), '.', quotename(t.name), ' (') end,
    string_agg(cast(concat(quotename(c.name),
        case when ic.is_descending_key = 1 then ' DESC' end) as nvarchar(max)), ', ')
        within group (order by ic.key_ordinal), ')',
    (select concat(' INCLUDE (', string_agg(cast(quotename(c2.name) as nvarchar(max)), ', ') within group (order by c2.name), ')')
     from sys.index_columns x join sys.columns c2 on c2.object_id = x.object_id and c2.column_id = x.column_id
     where x.object_id = i.object_id and x.index_id = i.index_id and x.is_included_column = 1 having count(*) > 0),
    case when i.has_filter = 1 then concat(' WHERE ', i.filter_definition) end, ';')
from sys.indexes i
join sys.tables t on t.object_id = i.object_id
join sys.schemas s on s.schema_id = t.schema_id
join sys.index_columns ic on ic.object_id = i.object_id and ic.index_id = i.index_id and ic.key_ordinal > 0
join sys.columns c on c.object_id = i.object_id and c.column_id = ic.column_id
where t.is_ms_shipped = 0 and i.type in (1, 2, 7) and i.is_disabled = 0 and i.is_hypothetical = 0
group by s.name, t.name, i.object_id, i.index_id, i.name, i.is_primary_key, i.is_unique_constraint, i.is_unique, i.type, i.has_filter, i.filter_definition
order by i.is_primary_key desc, s.name, t.name, i.name;

select concat('ALTER TABLE ', quotename(s.name), '.', quotename(t.name), ' ADD CONSTRAINT ', quotename(k.name), ' FOREIGN KEY (',
    string_agg(cast(quotename(c.name) as nvarchar(max)), ', ') within group (order by kc.constraint_column_id), ') REFERENCES ',
    quotename(rs.name), '.', quotename(r.name), ' (',
    string_agg(cast(quotename(rc.name) as nvarchar(max)), ', ') within group (order by kc.constraint_column_id), ');')
from sys.foreign_keys k
join sys.tables t on t.object_id = k.parent_object_id
join sys.schemas s on s.schema_id = t.schema_id
join sys.tables r on r.object_id = k.referenced_object_id
join sys.schemas rs on rs.schema_id = r.schema_id
join sys.foreign_key_columns kc on kc.constraint_object_id = k.object_id
join sys.columns c on c.object_id = kc.parent_object_id and c.column_id = kc.parent_column_id
join sys.columns rc on rc.object_id = kc.referenced_object_id and rc.column_id = kc.referenced_column_id
group by s.name, t.name, k.name, rs.name, r.name
order by s.name, t.name, k.name;

-- The definition keeps the name that the view had at first.
select concat('-- view: ', quotename(s.name), '.', quotename(v.name), char(10), m.definition, char(10), ';')
from sys.views v
join sys.schemas s on s.schema_id = v.schema_id
join sys.sql_modules m on m.object_id = v.object_id
where v.is_ms_shipped = 0 and m.definition is not null
order by v.name;

-- The first index of a view makes it keep its rows.
select concat('CREATE ', case when i.is_unique = 1 then 'UNIQUE ' end, case when i.type = 1 then 'CLUSTERED ' end,
    'INDEX ', quotename(i.name), ' ON ', quotename(s.name), '.', quotename(v.name), ' (',
    string_agg(cast(concat(quotename(c.name), case when ic.is_descending_key = 1 then ' DESC' end) as nvarchar(max)), ', ')
        within group (order by ic.key_ordinal), ');')
from sys.indexes i
join sys.views v on v.object_id = i.object_id
join sys.schemas s on s.schema_id = v.schema_id
join sys.index_columns ic on ic.object_id = i.object_id and ic.index_id = i.index_id and ic.key_ordinal > 0
join sys.columns c on c.object_id = i.object_id and c.column_id = ic.column_id
where v.is_ms_shipped = 0 and i.type in (1, 2) and i.is_disabled = 0
group by s.name, v.name, i.name, i.is_unique, i.type
order by i.type, s.name, v.name, i.name;

-- Such a trigger decides what a write does.
select concat('CREATE TRIGGER ', quotename(g.name), ' INSTEAD OF ', case e.type when 1 then 'INSERT' when 2 then 'UPDATE' else 'DELETE' end, ' ON ', quotename(s.name), '.', quotename(o.name), ';')
from sys.triggers g
join sys.trigger_events e on e.object_id = g.object_id
join sys.objects o on o.object_id = g.parent_id
join sys.schemas s on s.schema_id = o.schema_id
where g.is_instead_of_trigger = 1 and g.is_disabled = 0;
