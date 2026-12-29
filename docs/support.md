# Support plan

The goal is to cover the databases and ORMs that most teams use.

## What support means

An ORM needs no code in Weir, because its queries are read from the database log.
A database does: a dialect, a schema dump, a log format, and planning rules. So
the two are tracked differently.

| Level | Database | ORM or migration tool |
|---|---|---|
| Expected | - | Works in theory, since it talks to a supported database |
| Verified | The fuzzer finds no wrong claim on a real server | CI runs a real application from migration to report |

Only verified combinations are listed as supported.

## Databases

| Order | Database | Schema from | Queries from | State |
|---|---|---|---|---|
| - | MySQL 8 | `mysqldump` | general log | Verified on 8.4 |
| 1 | PostgreSQL 15 or later | `pg_dump` | JSON log | Verified on 17 |
| 2 | MariaDB | `mariadb-dump` | general log | Verified on 11.4 |
| 3 | SQL Server 2017 or later | `scripts/mssql-schema.sql` | Extended Events | Verified on 2022 |
| 4 | SQLite | `.schema` | trace hook of the driver | Verified on 3.53 |
| 5 | Oracle 12.2 or later | `scripts/oracle-schema.sql` | unified audit trail | Verified on 23 |

PostgreSQL comes first because developer surveys put it ahead of every other
database. MariaDB is next because it costs little after MySQL. Databases without
SQL, such as MongoDB, are out of scope: the analysis depends on relational plans.

## ORMs

| Stack | MySQL | MariaDB | PostgreSQL | SQL Server | SQLite | Oracle |
|---|---|---|---|---|---|---|
| Hibernate with Liquibase | Yes | Yes | Yes | | | Yes |
| MyBatis with Flyway | Yes | | Yes | | | |
| Drizzle | Yes | | Yes | | | |
| Prisma 7 | Yes | Yes | Yes | | | |
| Prisma 8 | | | Yes | | | |
| TypeORM | Yes | | Yes | | | |
| SQLAlchemy with Alembic | Yes | Yes | Yes | | Yes | Yes |
| Django | Yes | Yes | Yes | | | |
| Kysely | Yes | | Yes | | | |
| Knex | Yes | | Yes | | | |
| Sequelize with Umzug | Yes | | Yes | | | |
| EF Core | Yes | | Yes | Yes | | |
| Active Record | Yes | | Yes | | | |
| Eloquent | Yes | Yes | Yes | | | |
| GORM with goose | Yes | | Yes | | | |

Each "Yes" is an application in `examples/apps` that CI migrates, runs and compares.
Where no other tool is named, the migrations are those of the ORM itself.

Those of Node.js and Python were chosen by weekly downloads, read from the npm
and PyPI statistics on 2026-12-28. Downloads include CI runs, so they only rank
packages roughly and do not compare across languages.

| Package | Downloads in a week |
|---|---|
| sqlalchemy | 107 million |
| alembic | 57 million |
| drizzle-orm | 57 million |
| kysely | 34 million |
| prisma | 26 million |
| django | 12 million |
| typeorm | 6 million |
| knex | 6 million |
| sequelize | 4 million |

## Why a database needs its own rules

Measured on MySQL 8.4 and PostgreSQL 17:

| Question | MySQL | PostgreSQL |
|---|---|---|
| `ORDER BY a, s LIMIT 5` with an index on `a` | Sorts every row | Stops early with an incremental sort |
| `SELECT DISTINCT k LIMIT 3` | Stops at 3 distinct rows | Reads every row |
| `UNION` with `LIMIT 3` | Stops at 3 distinct rows | Reads every row |
| Secondary index ends with the primary key | Yes | No |
| `LIKE 'x%'` with a plain index | Uses it | Does not, unless the collation is C |
| `a = 1 OR b = 2` with an index on each | `index_merge` | `BitmapOr` |
| Text column compared with a number | Converts every row | Rejects the query |
| Selected column fixed by a unique key other than the primary key | Accepted | Rejected |
| CTE used twice | Merged into each use | Built once, without the conditions of either use |

MariaDB 11.4 behaves like MySQL except in these points: a `UNION` reads every row
before `LIMIT` applies, a column that is not grouped is accepted by default, and
`date(c)` and `year(c)` can use an index on `c`.

SQL Server 2022 differs again. It knows that `ORDER BY id, s` needs no sort by `s`,
stops early for `GROUP BY` without aggregates, never accepts a column that is not
grouped, allows one NULL in a unique index, and does not use an index on a
`varchar` column for an `nvarchar` value.

SQLite 3.53 sorts in batches like PostgreSQL and knows keys like SQL Server. `LIKE`
needs an index that ignores case, `UNION` and `GROUP BY` read every row before
`LIMIT` applies, and `EXISTS` is checked for every row instead of becoming a join.
A value is converted to the type of the column, so only a text column compared with a
number column loses its index.

Oracle 23 leaves a row out of an index if all columns of its key are NULL. So an index
on a nullable column gives no order and does not find `IS NULL`, unless a condition
or another column of the index rules that out. A `DATE` column compared with a
`TIMESTAMP` loses its index, as does `varchar2` compared with a number or with
`nvarchar2`. `ROWNUM <= n` ends a read like `LIMIT`. Of the window functions, only
`row_number()`, `rank()`, `dense_rank()` and frames of `ROWS` up to the current row can
stop early.

Window functions were measured on the other five:

| Question | MySQL | MariaDB | PostgreSQL | SQL Server | SQLite |
|---|---|---|---|---|---|
| `row_number() OVER (ORDER BY a) ... LIMIT 5` with an index on `a` | Sorts every row | Sorts every row | Stops early | Stops early | Stops early |
| `row_number() OVER () ... LIMIT 5` | Stops early | Sorts every row | Stops early | Stops early | Stops early |
| `OVER (PARTITION BY g ORDER BY a DESC)` with an index on `(g, a)` | Sorts every row | Sorts every row | Sorts one partition at a time | Sorts every row | Sorts one partition at a time |
| `WHERE n <= 20` on a `row_number()` from a subquery | Numbers every row | Numbers every row | Stops early | Stops early | Numbers every row |
| `ORDER BY` the `row_number()` itself | Sorts again | Sorts again | Sorts again | No second sort | Sorts again |

A condition from outside enters such a subquery only if it is on a column of
PARTITION BY. SQLite also wants all windows to have the same partition and no UNION
around them, and MariaDB no GROUP BY below them.

All six expand a view where it is used, as if its query stood there, and push
conditions into it up to a LIMIT or a window. What keeps its rows is treated as a
table with its own indexes: a materialized view of PostgreSQL and an indexed view of
SQL Server. The planner of SQL Server may still go to the tables behind an indexed
view, which depends on the edition.

Every round of a recursive CTE looks up what follows the round before, so the column
it joins by needs an index on all of them. A `LIMIT` around it ends the recursion early
on PostgreSQL, SQL Server and SQLite, while MySQL and MariaDB build all of it first.
Only SQL Server takes conditions from outside into the first part, and only on columns
that every round passes on unchanged; Weir does not count on that.

`ROLLUP` with a `LIMIT` stops early on MySQL and SQL Server if an index has the order
of the keys. PostgreSQL reads everything for the grand total, and `CUBE` needs several
orders on every database.

`tests/corpus` holds statements that each database accepts and that Weir has to
understand in full.

An answer for one is often wrong for the other, so these rules are kept in one
place per database, and each has to be confirmed on a real server.
