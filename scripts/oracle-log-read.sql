-- Writes the recorded statements of the given user, one line of JSON each.
--
--   sqlplus -s SYSTEM/PASSWORD@HOST/SERVICE @scripts/oracle-log-read.sql USER > app.log
set verify off feedback off heading off pagesize 0 linesize 32767 trimspool on serveroutput on size unlimited format wrapped
declare
    line clob;
begin
    -- A statement has a row for each table that it reads. `weir collect` lists it once.
    for s in (
        select sql_text from unified_audit_trail
        where dbusername = upper('&1') and unified_audit_policies like '%WEIR_STATEMENTS%' and sql_text is not null
        order by event_timestamp
    ) loop
        select json_object('sql' value rtrim(s.sql_text, chr(0)) returning clob) into line from dual;
        -- SQL*Plus cannot print a longer line in one piece.
        if dbms_lob.getlength(line) < 32000 then
            dbms_output.put_line(line);
        else
            dbms_output.put_line('{"skipped":' || dbms_lob.getlength(line) || '}');
        end if;
    end loop;
end;
/
exit
