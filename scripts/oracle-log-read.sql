-- Writes the recorded statements of the given user, one line of JSON each.
--
--   sqlplus -s SYSTEM/PASSWORD@HOST/SERVICE @scripts/oracle-log-read.sql USER > app.log
set verify off feedback off heading off pagesize 0 linesize 32767 long 1000000 longchunksize 32767 trimspool on serveroutput on size unlimited format wrapped
begin
    -- A statement has a row for each table that it reads.
    for s in (
        select min(event_timestamp) at, sessionid, entry_id, min(dbms_lob.substr(sql_text, 32000 / 4, 1)) text
        from unified_audit_trail
        where dbusername = upper('&1') and unified_audit_policies like '%WEIR_STATEMENTS%' and sql_text is not null
        group by sessionid, statement_id, entry_id
        order by at
    ) loop
        dbms_output.put_line(json_object('sql' value rtrim(s.text, chr(0)) returning varchar2(32767)));
    end loop;
end;
/
exit
