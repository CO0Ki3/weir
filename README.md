# weir

Finds slow SQL queries before they are deployed.

A weir is a low dam that measures how much water flows over it. This one reads
the queries an application sends to its database.

It answers three questions about a pull request, without row counts and without
access to a database in production:

- Which queries get slower, and which index would help? See [`diff`](#comparing-two-schemas).
- Which queries of the version that is still running will [fail](#queries-of-the-version-that-is-still-running)?
- Which migrations [keep others from a table](#checking-migrations)?

It reads the schema of a MySQL, MariaDB, PostgreSQL, SQL Server, SQLite or
Oracle database and the statements sent to it and reports problems that follow
from the shape of the query.

## Installing

[A release](https://github.com/CO0Ki3/weir/releases) has programs for Linux, macOS and
Windows that need nothing else:

```
curl -fL https://github.com/CO0Ki3/weir/releases/latest/download/weir-aarch64-apple-darwin.tar.gz | tar -xz
weir-aarch64-apple-darwin/weir --help
```

| System | Archive |
|---|---|
| Linux | `weir-x86_64-unknown-linux-musl`, or `weir-aarch64-unknown-linux-musl` on ARM |
| macOS | `weir-aarch64-apple-darwin`, or `weir-x86_64-apple-darwin` on Intel |
| Windows | `weir-x86_64-pc-windows-msvc` |

`gh attestation verify <archive> --repo CO0Ki3/weir` shows that an archive was built from
this repository. With Rust, `cargo install --locked --git https://github.com/CO0Ki3/weir --tag v0.1.0`
builds the same version. In a pull request, use [the action](#running-on-pull-requests).

## Comparing two schemas

```
weir diff --before main.sql --after branch.sql queries.sql
```

```
schema changes
  index orders.idx_user_created (user_id, created_at) was dropped

queries.sql:2 got worse
  select id from orders where user_id = ? order by created_at desc limit 20
  index orders.idx_user_created (user_id, created_at) was dropped
+ warning[limit-not-bounding]: LIMIT 20 does not bound the rows read
  - all matching rows are sorted by `orders.created_at` first: no index gives it

2 queries compared, 1 got worse
```

A schema file holds `CREATE TABLE` statements or the output of
`mysqldump --no-data`. `--database mariadb` takes that of `mariadb-dump --no-data`,
and `--database postgresql` that of `pg_dump --schema-only`. SQL Server has no such
tool, so for `--database sqlserver` run `scripts/mssql-schema.sql`, which writes the
schema in a form that Weir reads. `--database sqlite` takes the output of
`sqlite3 app.db .schema`, and `--database oracle` that of `scripts/oracle-schema.sql`
in SQL*Plus. Without query files only the schemas are compared.

Tables of the same name in several schemas go by both names, as in `stock.items`, except
in the default schema. A query has to name the schema then, because Weir does not know
the search path of its session or the current database. If it does not, the query is
reported as not understood. For MySQL, `mysqldump --databases sales stock` writes several
databases into one file.

Only problems that the new schema adds are listed, so existing ones do not block
anyone. The exit code is 1 if a query got worse, 0 if none did, and 2 on errors.

When a branch changes queries too, give each side its own file:

```
weir diff --before main.sql --after branch.sql \
  --before-queries main-queries.sql --after-queries branch-queries.sql
```

Queries are the same if they differ only in values and formatting, or if both
have the same `-- name: recent_orders` comment. Anything else on the branch is
new. Problems in new queries are listed, and fail the check only with `--strict`.

### Without a database

For MySQL, MariaDB and PostgreSQL, a schema can also be a folder of SQL migrations, as
Flyway, Prisma 7, Drizzle, goose and others keep them. Weir works out what they lead to:

```
mkdir base && git archive main db/migration | tar -x -C base
weir diff --before base/db/migration --after db/migration queries.sql
```

Files are read in the order of their versions or names. A statement that could change a
table and is not understood stops Weir with its line, since a guessed schema would give
wrong reports. That happens with a change in a loop over rows, and with `${...}`, which
only the migration tool can fill in. Take a dump then. A table without a character set
gets the default of the server.

Scripts that change something only if it is needed are followed: `DO` blocks of
PostgreSQL, `PREPARE` of MySQL, and calls of procedures and functions. Weir answers their
questions to `information_schema` and `pg_catalog` from the schema so far. Where a
condition asks for rows, it takes the change as needed and says so with its line.

`scripts/projects.py` reads the whole history of nine public projects in this way,
Keycloak, Metabase and Mattermost among them. The schemas have the size that they have on
real servers.

### Changelogs of Liquibase

A changelog in XML, YAML, JSON or SQL can stand wherever a schema or a migration can:

```
mkdir base && git archive main src/main/resources/db | tar -x -C base
weir diff --before base/src/main/resources/db/changelog.xml \
  --after src/main/resources/db/changelog.xml queries.sql
weir migration --schema base/src/main/resources/db/changelog.xml \
  src/main/resources/db/changelog.xml
```

Weir writes the same SQL as Liquibase 5 for the chosen database and points to the line of
the change. This also shows what a change set does besides its purpose: on MySQL,
`modifyDataType` and `renameColumn` drop `NOT NULL` and the default of the column.

- `migration` leaves out the change sets of the changelog given with `--schema`. If that is
  a dump, give the old changelog with `--known`.
- `--contexts test,dev` chooses change sets. Without it all of them run, as in Liquibase.
- Preconditions ask the schema so far, and `changeSetExecuted` the changelog. Those that
  only a server can answer, such as `sqlCheck`, count as met, unless the change is
  impossible then. Weir says where it assumed that.
- A `customChange` in Java is taken to leave tables and indexes as they are, which Weir
  says as well. If one of them does more, take a dump.
- In a project with several modules, included files are also looked for in
  `src/main/resources` of the others.
- A `regExpReplace` in `modifySql` and a filter in Java for `includeAll` stop Weir with
  their place. There is no filter by label.

SQL Server and Oracle need a dump as the schema, and `migration` takes a changelog for
them as well.

### Queries of the version that is still running

During a rollout the old version of an application runs against the new schema for a
while. With `--before-queries`, `diff` also checks what the old version sends:

```
fails in the version that is still running
+ warning[breaks-running-version]: column `users.nickname` is gone
  - make this change in a later release, once no running version depends on it
  base-queries.sql:1 select id, email, nickname from users where email = ?
```

It finds dropped and renamed tables and columns, new columns that an `INSERT` would have
to fill, names that have become ambiguous, and index hints without their index. These
fail the check, since the database rejects the queries. If you stop the application for
a migration, [ignore](#ignoring-a-problem) `breaks-running-version` for the table. A value
that does not fit the new type of its column is not found, and nothing is reported for
SQLite, which an application brings along.

`--mermaid` draws the changed tables and the tables related to them, which GitHub
renders in comments.

## Checking migrations

```
weir migration --schema main.sql $(git diff --name-only main -- db/migration)
```

```
db/migration/V12__longer_names.sql:3
  ALTER TABLE `products` MODIFY `name` varchar(100) NOT NULL
warning[blocks-writes]: `products` cannot be written to while it is copied
  - `name` changes from varchar(60) to varchar(100)
  - a length of up to 63 would need no copy, since its values take at most 255 bytes
  - gh-ost or pt-online-schema-change can do this while the table is written to
```

A migration that takes no time on the empty tables of a test can stop an application
for minutes on full ones. This tells which statements read, copy or check every row
while others wait, and how to avoid that. `--schema` is the schema before the
migrations, which are files or a folder of them. Give it only the new ones, since it
cannot tell which others have run. Files that take a migration back, such
as `U12__x.sql` and `x.down.sql`, are left out, and tables that the migrations create
themselves are not reported.

For MySQL and MariaDB with InnoDB, for PostgreSQL, for SQL Server, and for Oracle, where a
change never keeps others from reading. The rules for SQL Server are those of the Enterprise
Edition. Others also write a new `NOT NULL` column with a default to every row, and have no
`ONLINE`. MariaDB copies tables without
blocking writes from 11.2 on, so the version in the dump counts. The lengths of locks
are not known without the number of rows, so the check fails only with `--strict`.

The [action](#running-on-pull-requests) does this by itself: the logs of the tests hold
the migrations as well, and those that only the branch ran are new. By hand, that is
`weir collect --migrations branch.log > new.sql`, and the same for the other side in a
file for `--known`.

Even a quick change waits for each open transaction that has read the table, and all later
queries wait behind it. If a file for MySQL, MariaDB or PostgreSQL sets no `lock_timeout`
or `lock_wait_timeout`, the report has one note about that, `waits-for-lock`. If the limit
comes with the connection, say so once in `weir.toml`:

```toml
[[ignore]]
problems = ["waits-for-lock"]
reason = "the role of the migrations has a lock_timeout"
```

Not found: an index of Oracle that answers a new condition without reading the table; and what a transaction
with several statements holds until its end.

What `DO` blocks, prepared statements and procedures do inside is checked on MySQL,
MariaDB and PostgreSQL, on the line of the block or the call. If that is not clear, the
report says `unclear-script`. The same problem of three or more statements in one file is
written once, with the lines of the others. `--json` has all of them, and `--github`
writes commands that show them on the lines of a pull request.

## Collecting queries

```
weir collect general.log > queries.sql
```

Turn on the log of the server that the tests use, and this extracts every distinct
statement from it. For MySQL and MariaDB that is the general log. For PostgreSQL 15 or later it
is the JSON log with `log_statement = all`, read with `--database postgresql`.
For SQL Server, `scripts/mssql-log-start.sql` and `scripts/mssql-log-read.sql`
record what arrives, including the types of parameters. For Oracle,
`scripts/oracle-log-start.sql` and `scripts/oracle-log-read.sql` do so with an audit
policy. SQLite has no server to
keep a log, so the driver has to write one: a line such as `{"sql": "select 1"}` per
statement, which most drivers can do through a trace hook.
`examples/apps/sqlalchemy` does it in a few lines. This works for any language
and ORM. It misses
queries that no test runs.

### Queries that run once per row

Loading a list and then one more query for each entry, known as N+1, makes a page slow
although every single query is fast. `collect` notes how often a query ran in a row on
one connection, with at most nine others in between, and `check` and `diff` report it
from three times on:

```
warning[repeated-query]: runs 40 times in a row
  - each time with other values; if these are the rows of another query, a join or IN (...) can read all of them at once
```

`diff` reports a query that runs at least twice as often in a row as before, or that is
new. A log cannot tell a loop in the application from three tests of one page, so this
fails the check only with `--strict`. To keep tests apart, a write or the end of a
transaction with several queries ends a row.

Give your tests a list with three entries or more, or there is nothing to see. Queries
that an application sends in parallel over several connections are not found, and none
are for Oracle, whose audit log repeats statements by itself. For SQLite, add the key
`session` to each line if there are several connections, and `values` if the values are
not in the text.

A log does not say which code sent a query, but many libraries can add that as a
comment. Reports then show the place, such as `from app/models/order.rb:31`. Both
of these are understood, with any of the keys:

```sql
select ... /*source_location='app%2Fmodels%2Forder.rb%3A31',controller='orders',action='index'*/
select ... /*source_location:app/models/order.rb:31*/
```

The first is the [sqlcommenter](https://google.github.io/sqlcommenter/) format,
which has libraries for several ORMs. In Rails, set `query_log_tags_enabled` and
add `:source_location` to `query_log_tags`, for the test environment only, since
looking up the place is slow. For Hibernate,
`examples/apps/hibernate-liquibase` has a small class, `CallerComment`, to copy.

`examples/apps` has applications to try it with.

### From MyBatis mappers

```
weir mybatis src/main/resources > queries.sql
```

MyBatis keeps its SQL in XML files, so nothing has to run. Every statement is
written under its namespace and id, with the file and line it comes from. Values
become placeholders and `<foreach>` a list of two.

Optional parts are left in. A statement with a `<choose>`, or with `<if>` tests that
cannot all hold, is written once for each branch, up to 16 times, and named after the
test, as in `shop.find[by == 'email']`. With `--bare` it also comes without its
optional parts, which shows what is read when a caller passes no condition at all.

Text that is pasted in by `${...}` is only known to the application. Where a value
belongs it counts as one, and elsewhere the query is reported as not understood.
Statements that call procedures, the `Example` queries of MyBatis Generator, and SQL in
annotations are left out.

## Running on pull requests

Weir only needs two schema dumps and two general logs, so your workflow keeps
its own way to migrate and test. Do this once for the base commit and once for
the pull request, then hand over the four files:

```yaml
# A MySQL container named db, and `$side` as base or branch
- run: |
    docker exec db mysql -e "create database $side; set global general_log_file = '/var/lib/mysql/$side.log'; set global general_log = on"
    # run your migrations and tests against the database here
    docker exec db mysql -e "set global general_log = off"
    docker exec db cat "/var/lib/mysql/$side.log" > "$side.log"
    docker exec db mysqldump --no-data "$side" > "$side.sql"
```

For PostgreSQL, `scripts/example-app.sh` shows the same steps.

```yaml
- uses: CO0Ki3/weir@v0.1.0
  with:
    database: mysql  # or mariadb, postgresql, sqlserver, sqlite, oracle
    before-schema: base.sql
    after-schema: branch.sql
    before-log: base.log
    after-log: branch.log
```

The action downloads the program of its release, and builds one with Rust where there is
none, such as for `@master`.

`weir.toml` in the root of the repository is read, or the file in the input `config`.

In place of a log, `before-log` and `after-log` also take a `.sql` file, such as the
output of `weir mybatis`. An empty log fails the check, since nothing would look worse.

New migrations are checked as well, from the same logs. To see their problems on the
lines of the pull request, name the folder or the changelog of your migrations:

```yaml
    migrations: db/migration  # or src/main/resources/db/changelog.xml
```

What the base commit has is left out. This needs no permission, and works for the
databases whose migrations Weir can read from files.

The report goes to the job summary and to one comment that later pushes update.
The comment needs `pull-requests: write` and is skipped for forks. It contains
the SQL of your tests, including the values that the log shows in it. Set `comment: "false"` to
leave it out.

`.github/workflows/ci.yml` runs the applications in `examples/apps` this way.
They use Hibernate with Liquibase, MyBatis with Flyway, Drizzle, Prisma 7 and 8, TypeORM, SQLAlchemy with
Alembic, Django, EF Core, Active Record, Eloquent, and GORM with goose.

## Mapping a database

```
weir map --schema schema.sql queries.sql > map.json
weir map --schema schema.sql --mermaid
```

The map lists tables, columns, keys, indexes, and relations. Relations come from
foreign keys. If query files are given, joins on a unique key add more, marked as
`inferred` and drawn with a dotted line.

## Checking queries

```
cd examples/mysql/limit-blocked-by-sort
weir check --schema schema.sql query.sql
```

```
warning[limit-not-bounding]: LIMIT 20 does not bound the rows read
  - all matching rows are sorted by `u.email`, `o.created_at` first: no single index spans them
```

`examples` has a folder for each database, and in it one per kind of problem with
its expected output.

`--json` prints the plan and the diagnostics as JSON.

### Suggested indexes

`check` and `diff` suggest an index where one avoids the problem:

```
warning[limit-not-bounding]: LIMIT 20 does not bound the rows read
  - all matching rows are sorted by `orders.created_at` first: no index gives it
  - an index on orders (user_id, created_at) would avoid this and may replace idx_user
```

Weir adds the index to the schema and analyzes the query again, and only suggests it if
the problem is gone and no other one appears. It does not know your data, so weigh it:

- An index on a column with few values, such as a status that most rows share, helps little.
- Every index makes writes slower. One that serves several queries is worth more.
- An index that may be replaced can still serve other queries, so check them first.

Nothing is suggested where a condition would be checked row by row in the order of the
index, since that can take longer than a sort.

### Indexes that nothing needs

```
weir indexes --schema schema.sql queries.sql
```

```
index orders.orders_user (user_id) does nothing that orders_user_created (user_id, created_at) does not
```

An index whose columns start another index helps no read, but every write maintains it. With
queries, only those are listed that none of the queries would miss. `diff` notes such a
pair if the branch makes it, for example when a longer index is added and the shorter
one stays. It does not fail the check.

## Ignoring a problem

Weir does not know how large a table is, and one that is small today can grow, so it
warns either way. If you know that a problem will not matter, say so in `weir.toml`:

```toml
[[ignore]]
tables = ["countries"]
problems = ["full-scan", "limit-not-bounding"]
reason = "a fixed list of about 200 rows"

[[ignore]]
query = "shop.OrderMapper.export"
problems = ["full-scan"]
reason = "runs once a night on a replica"
```

`problems` takes the codes below, and the reason is required. `query` is the name of a
query, from its `-- name:` comment or from `weir mybatis`, where it covers all branches
of a statement. `sql` takes the text of a query without a name, in which values and
formatting do not matter. An entry with several of these needs all of them to fit.

A problem that involves several tables is only ignored if all of them are listed. A
sort over `orders` joined with `countries` is still reported, since `orders` is large.
Tables that a subquery or a view reads count as well.

Ignored problems do not fail the check, and stay in the report with their reason.
`check` and `diff` read `weir.toml` in the current folder, or the file given with
`--config`.

## Diagnostics

| Code | Meaning |
|---|---|
| `limit-not-bounding` | Grouping or sorting has to finish before `LIMIT` applies |
| `full-scan` | No index narrows a table the query restricts |
| `every-partition` | A lookup without a condition on what the table is partitioned by, so it repeats in each partition |
| `index-lost` | Only from `diff`: an index the query could seek on is gone |
| `breaks-running-version` | Only from `diff`: a query of the old version that the new schema rejects |
| `missing-value` | `INSERT` that leaves out a required column or has the wrong number of values |
| `generated-column` | A write that gives a value to a generated column |
| `read-only-view` | A write through a view that the database does not write to, such as one with `DISTINCT` |
| `missing-index` | An index hint or `ON CONFLICT` refers to an index that does not exist |
| `converted-column` | A comparison with another type that keeps the index of the column from being used |
| `type-mismatch` | PostgreSQL has no operator between the types compared |
| `repeated-query` | A query that a log shows several times in a row, such as once for each row of another |
| `redundant-aggregate` | `GROUP BY` or `DISTINCT` where every group has one row |
| `arbitrary-value` | A selected column that `GROUP BY` does not determine |
| `outer-join-nullified` | `LEFT JOIN` whose unmatched rows are filtered out later |
| `or-across-columns` | `OR` that no single index range can serve |
| `correlated-subquery` | Scalar subquery that runs once per outer row |
| `unindexable-pattern` | `REGEXP`, or `LIKE` with a leading wildcard |
| `wrapped-column` | Indexed column hidden inside a function |
| `blocks-writes` | Only from `migration`: nobody can write to a table while all its rows are worked through |
| `blocks-table` | The same, and nobody can read it either |
| `rebuilds-table` | A migration writes the whole table anew, while others go on |
| `waits-for-lock` | A change in a migration that waits for open transactions without a limit, while all queries on the table wait behind it |
| `unclear-script` | A `DO` block or a call in a migration that Weir cannot follow, so what it does is not checked |
| `fails-on-rows` | A migration that only works on an empty table |
| `writes-every-row` | A migration that updates or deletes all rows in one transaction |
| `not-understood` | Input the tool could not represent |
| `not-modelled` | Locks and hints, which were read but not analyzed |

For an `UPDATE` or `DELETE`, a full scan also means that InnoDB locks every row it
reads. `INSERT` statements are checked against the schema, because a new required
column breaks the version of the application that is still running.

No warning means that nothing on this list was found. It does not mean the query
is fast: a selective-looking plan can still read many rows before it finds
enough matches.

Query files and the JSON output are described in [docs/queries.md](docs/queries.md).

## Design

- The plan is logical. It records what a query computes; indexes and MySQL's
  planning rules live in the analyzer.
- Anything that cannot be lowered becomes an `unknown` node and is reported.
- Facts about keys are conservative, because a wrong one would tell someone to
  delete a `GROUP BY` they need.
- Ordering rules follow what MySQL does rather than what is possible. It sorts
  by `id, name` even when `id` is unique, for example.

## Not supported yet

- Schemas given as migrations of SQL Server, SQLite and Oracle, or in a form other than
  SQL and the changelogs of Liquibase. Run them against an empty database and dump the result.
- Partitions of SQL Server and Oracle, whose schema scripts leave them out.
- Migrations of SQLite, which lets nobody else write during any of them.

## Tests

`cargo test` needs nothing else. The fuzzers in `scripts` compare what Weir says with
what a real server does, on random queries, schema changes and migrations. See their
headers for setup. CI runs them for every database.
[CONTRIBUTING.md](CONTRIBUTING.md) says how to report or fix a wrong warning.

## License

[MIT](LICENSE)
