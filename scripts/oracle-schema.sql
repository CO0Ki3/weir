-- Writes the schema of the connected user as statements that Weir reads.
-- Needs Oracle Database 12.2 or later.
--
--   sqlplus -s USER/PASSWORD@HOST/SERVICE @scripts/oracle-schema.sql > schema.sql
set serveroutput on size unlimited format wrapped
set feedback off heading off pagesize 0 linesize 32767 trimspool on verify off define off
declare
    line varchar2(32767);

    function quoted(name varchar2) return varchar2 is
    begin
        return '"' || name || '"';
    end;

    -- The columns of a constraint.
    function columns_of(constraint varchar2) return varchar2 is
        list varchar2(4000);
    begin
        for c in (select column_name from user_cons_columns where constraint_name = constraint order by position) loop
            list := list || case when list is not null then ', ' end || quoted(c.column_name);
        end loop;
        return list;
    end;
begin
    for t in (
        select table_name from user_tables
        where nested = 'NO' and secondary = 'N' and dropped = 'NO'
            and table_name not in (select mview_name from user_mviews)
            and table_name not in (select log_table from user_mview_logs)
        order by table_name
    ) loop
        dbms_output.put_line('CREATE TABLE ' || quoted(t.table_name) || ' (');
        line := null;
        for c in (
            select column_name, data_type, data_length, char_length, data_precision, data_scale, nullable,
                default_length, virtual_column, identity_column
            from user_tab_cols where table_name = t.table_name and hidden_column = 'NO' order by column_id
        ) loop
            if line is not null then
                dbms_output.put_line(line || ',');
            end if;
            line := '  ' || quoted(c.column_name) || ' ' || case
                when c.data_type in ('VARCHAR2', 'CHAR', 'NVARCHAR2', 'NCHAR') then c.data_type || '(' || c.char_length || ')'
                when c.data_type = 'RAW' then 'RAW(' || c.data_length || ')'
                when c.data_type = 'NUMBER' and c.data_precision is not null then 'NUMBER(' || c.data_precision || ',' || nvl(c.data_scale, 0) || ')'
                -- Types such as SDO_GEOMETRY and INTERVAL DAY(2) TO SECOND(6).
                when regexp_like(c.data_type, '^(NUMBER|DATE|TIMESTAMP.*|CLOB|NCLOB|BLOB|FLOAT|BINARY_FLOAT|BINARY_DOUBLE|JSON|BOOLEAN)$') then c.data_type
                else 'OTHER' end
                || case when c.nullable = 'N' then ' NOT NULL' end
                -- Weir only needs to know that the server fills these in.
                || case when c.identity_column = 'YES' then ' GENERATED ALWAYS AS IDENTITY'
                        when c.virtual_column = 'YES' then ' GENERATED ALWAYS AS (0) STORED'
                        when c.default_length is not null then ' DEFAULT 0' end;
        end loop;
        dbms_output.put_line(line);
        dbms_output.put_line(');');
    end loop;

    for c in (
        select table_name, constraint_name, constraint_type from user_constraints
        where constraint_type in ('P', 'U') and status = 'ENABLED'
            and table_name in (select table_name from user_tables where dropped = 'NO')
        order by constraint_type, table_name, constraint_name
    ) loop
        dbms_output.put_line('ALTER TABLE ' || quoted(c.table_name) || ' ADD CONSTRAINT ' || quoted(c.constraint_name)
            || case c.constraint_type when 'P' then ' PRIMARY KEY (' else ' UNIQUE (' end || columns_of(c.constraint_name) || ');');
    end loop;

    for v in (select mview_name name, query text from user_mviews order by mview_name) loop
        dbms_output.put_line('CREATE MATERIALIZED VIEW ' || quoted(v.name) || ' AS');
        dbms_output.put_line(v.text);
        dbms_output.put_line(';');
    end loop;

    for i in (
        select index_name, table_name, uniqueness, index_type from user_indexes
        where index_type in ('NORMAL', 'NORMAL/REV', 'BITMAP', 'FUNCTION-BASED NORMAL', 'FUNCTION-BASED BITMAP')
            and visibility = 'VISIBLE' and status in ('VALID', 'N/A') and dropped = 'NO'
            -- Made by materialized views for themselves.
            and index_name not like 'I\_SNAP$%' escape '\'
            -- Those of keys are listed above.
            and index_name not in (select index_name from user_constraints
                                   where constraint_type in ('P', 'U') and index_name is not null)
        order by table_name, index_name
    ) loop
        line := null;
        for c in (
            select c.column_name, c.descend, e.column_expression
            from user_ind_columns c
            left join user_ind_expressions e on e.index_name = c.index_name and e.column_position = c.column_position
            where c.index_name = i.index_name order by c.column_position
        ) loop
            line := line || case when line is not null then ', ' end
                || nvl(c.column_expression, quoted(c.column_name))
                || case when c.descend = 'DESC' then ' DESC' end;
        end loop;
        dbms_output.put_line('CREATE ' || case when i.uniqueness = 'UNIQUE' then 'UNIQUE ' end || 'INDEX '
            || quoted(i.index_name) || ' ON ' || quoted(i.table_name)
            -- These have no order to read in.
            || case when i.index_type like '%BITMAP' or i.index_type = 'NORMAL/REV' then ' USING hash' end
            || ' (' || line || ');');
    end loop;

    for k in (
        select c.table_name, c.constraint_name, r.table_name parent, r.constraint_name parent_key
        from user_constraints c join user_constraints r on r.constraint_name = c.r_constraint_name
        where c.constraint_type = 'R' and c.r_owner = user
        order by c.table_name, c.constraint_name
    ) loop
        dbms_output.put_line('ALTER TABLE ' || quoted(k.table_name) || ' ADD CONSTRAINT ' || quoted(k.constraint_name)
            || ' FOREIGN KEY (' || columns_of(k.constraint_name) || ') REFERENCES ' || quoted(k.parent)
            || ' (' || columns_of(k.parent_key) || ');');
    end loop;

    for v in (select view_name, text from user_views order by view_name) loop
        line := null;
        for c in (select column_name from user_tab_columns where table_name = v.view_name order by column_id) loop
            line := line || case when line is not null then ', ' end || quoted(c.column_name);
        end loop;
        dbms_output.put_line('CREATE VIEW ' || quoted(v.view_name) || ' (' || line || ') AS');
        dbms_output.put_line(v.text);
        dbms_output.put_line(';');
    end loop;

    -- A trigger can fill in a column, or decide what a write to a view does.
    for g in (
        select trigger_name, table_name, trigger_type, triggering_event from user_triggers
        where status = 'ENABLED' and base_object_type in ('TABLE', 'VIEW')
            and (trigger_type like 'BEFORE%' or trigger_type like 'INSTEAD%')
        order by trigger_name
    ) loop
        dbms_output.put_line('CREATE TRIGGER ' || quoted(g.trigger_name) || ' '
            || case when g.trigger_type like 'INSTEAD%' then 'INSTEAD OF' else 'BEFORE' end || ' '
            || g.triggering_event || ' ON ' || quoted(g.table_name) || ';');
    end loop;
end;
/
exit
