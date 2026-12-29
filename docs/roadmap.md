# Roadmap

Weir should answer two questions in a pull request: **how does the database
structure change, and which queries get worse because of it?**

```
base:   migrations -> empty MySQL -> schema map --+
                                                  +--> schema diff --> affected queries
branch: migrations -> empty MySQL -> schema map --+
```

The goal is to cover every stack, not one ORM or migration tool. So Weir takes
its input where all of them meet: the database that the migrations produced, and
the SQL that reached it.

## Status

| Part | State |
|---|---|
| Analyze queries against one schema | Done |
| Compare the same queries across two schemas | Done |
| Load partitioned tables and invisible indexes | Done |
| Schema map | Done |
| Read a schema from SQL migrations and changelogs of Liquibase | Done for MySQL, MariaDB and PostgreSQL |
| Compare changed queries, not only changed schemas | Done |
| Collect queries from an application | Done for any client of MySQL |
| Run on pull requests | Done |
| Other databases and ORMs | See [the support plan](support.md) |
| Analyze UPDATE, DELETE and INSERT | Done |
| Derived tables, UNION and common table expressions | Done, recursive ones too |
| Window functions | Done |
| Views | Done |
| ROLLUP, CUBE and GROUPING SETS | Done |
| Ignore problems of a table or a query | Done, with `weir.toml` |
| Suggest an index that avoids a problem | Done, for full scans, sorts and correlated subqueries |
| Find queries that run once per row (N+1) | Done, except for Oracle |
| Find queries of the running version that a migration breaks | Done, except for values that do not fit a new type |
| Find migrations that block a table | Done, except for SQLite |
| Find indexes that another one makes unnecessary | Done |
| Row counts from production | Not designed |

## Schema map

A schema map is the structure of one database, written to a file:

- tables, columns, types, collations, and nullability
- primary keys, unique keys, and indexes, with column order and direction
- relations between tables

Relations come from foreign keys. Many databases do not declare them, so joins
in the queries can suggest more. The map marks those as inferred, because a join
does not prove a relation.

The map holds structure only, never rows, so it is safe to keep as a CI artifact.

### Where it comes from

The pull request job starts an empty MySQL, applies the branch's migrations, and
reads the result. This works with any migration tool and needs no access to a
real database. `mysqldump --no-data` turns that server into a file for `weir map`.

## Baseline

A map means little alone. It is compared with a baseline:

| Baseline | Shows |
|---|---|
| The commit the branch started from | What this pull request changes |
| Production | Drift, such as an index someone added by hand |

The first one decides whether the check fails. It is built in the same job, by
running the migrations of that commit against a second empty MySQL. The latest
`main` would not do: other people's merges would show up as changes in this pull
request.

The production baseline is optional and only informs. It needs a schema dump
from someone with access, and no connection from CI.

## Report

The pull request comment shows only what changed:

1. A diagram of the changed tables and their direct neighbors.
2. The list of added, dropped, and changed columns, indexes, and relations.
3. The queries that get worse, each next to the change that causes it.

## Open questions

- Whether to read row counts. Without them a full scan of a 100-row table looks
  as bad as one of 10 million rows. `weir.toml` can say that a table stays small.
