# Query files

Weir reads queries from plain SQL files. `weir collect` and `weir mybatis` write them,
and so can any other tool, or you by hand. Statements end with a semicolon, and
comments in front of one can say more about it. All of them are optional:

```sql
-- name: orders.recent
-- from: app/models/order.rb:31
-- params: @user nvarchar(50), @limit int
-- runs: 12
select id from orders where user_id = @user order by created_at desc limit 20;
```

| Comment | Meaning |
|---|---|
| `-- name:` | Tells which query this is. With `--before-queries` and `--after-queries`, a rewritten query is compared with the old one of its name, and `weir.toml` can refer to it. |
| `-- from:` | A place in the code, which reports show. There can be several. |
| `-- params:` | Types of the parameters, for databases that compare another way if they differ. |
| `-- runs:` | How often it ran in a row on one connection. `-- runs: 12 same` says that the values were the same each time. |

`/* name: orders.recent */` works as well, and so do tags in the format of
[sqlcommenter](https://google.github.io/sqlcommenter/).

## Values

`?`, `$1`, `:name` and `@name` all stand for a value. So does a value itself, and two
queries that only differ in values are the same. There are two exceptions, because an
index depends on them: whether a pattern of `LIKE` starts with a wildcard, and the
position in `ORDER BY 2`.

## Writing your own source

To support a tool that keeps SQL in files of its own, print them in this format and pass
the result to `weir check` or `weir diff`. Use the name for what stays the same when
someone edits the query. A statement that Weir cannot read is reported as
`not-understood`, and the others are still checked.

# JSON output

`check`, `diff`, `indexes` and `migration` print JSON with `--json`. A problem looks the
same in all of them:

```json
{
  "severity": "warning",
  "code": "full-scan",
  "message": "no index can narrow the read of `orders`",
  "notes": ["no index narrows the first read by: orders.status"],
  "tables": ["orders"]
}
```

`severity` is `warning`, `info` or `unknown`. Depend on `code` and `tables` rather than on
the text of a message, which can change. `ignored` holds the reason if `weir.toml`
ignores the problem, and `suggestion` an index that would solve it.

| Command | Output |
|---|---|
| `check` | A list with `statement`, which is the plan, and its `diagnostics` |
| `diff` | `schema`, `redundant`, `queries` with what got `worse` or `better`, `added`, `broken` and `ignored` |
| `indexes` | A list with `table`, `index` and `covered_by` |
| `migration` | A list with `loc`, `sql` and `problems` |

The format can change until 1.0. [The changelog](../CHANGELOG.md) says when it does.
