-- Records the statements of the given user. Run as SYSTEM before the application.
--
--   sqlplus -s SYSTEM/PASSWORD@HOST/SERVICE @scripts/oracle-log-start.sql USER
set verify off feedback off
whenever sqlerror exit failure
declare
    already_there exception;
    pragma exception_init(already_there, -46358);
begin
    execute immediate 'create audit policy weir_statements actions select, insert, update, delete, merge, create table, alter table, drop table, create index, alter index, drop index, rename';
exception
    when already_there then null;
end;
/
audit policy weir_statements by &1;
exit
