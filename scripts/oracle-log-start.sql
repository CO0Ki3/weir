-- Records the statements of the given user. Run as SYSTEM before the application.
--
--   sqlplus -s SYSTEM/PASSWORD@HOST/SERVICE @scripts/oracle-log-start.sql USER
set verify off feedback off
whenever sqlerror continue
create audit policy weir_statements actions select, insert, update, delete, merge;
whenever sqlerror exit failure
audit policy weir_statements by &1;
exit
