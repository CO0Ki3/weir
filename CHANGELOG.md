# Changelog

Until 1.0, a release can change commands, the names of problems and the JSON output. What
does is listed here under "Changes to look at".

## 0.1.0

The first release.

- `check` finds queries that read more than they need: full scans, sorts, limits that do not
  bound the rows, conversions that keep an index from being used, and more. It suggests an
  index where one would help.
- `diff` compares two schemas, or the queries of two versions of an application, and says
  which queries get slower, which fail in the version that is still running, and which
  run once per row.
- `migration` tells which schema changes keep others from reading or writing a table.
- `indexes` lists indexes that another one makes unnecessary.
- `map` writes the structure of a database as JSON or a diagram.
- `collect` reads queries from the log of a database, and `mybatis` from XML mappers.
- Works with MySQL, MariaDB, PostgreSQL, SQL Server, SQLite and Oracle. Reads schemas from
  dumps, and for the first three also from SQL migrations and changelogs of Liquibase.
- An action for GitHub that reports on pull requests.
