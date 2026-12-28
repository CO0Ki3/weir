# Roadmap

Weir should answer one question in a pull request: **which queries get worse if
this is merged?** That takes a map of the queries on each side and a comparison
between the two.

```
base:   schema + queries -> map --+
                                  +--> diff -> report, exit code
branch: schema + queries -> map --+
```

## Status

| Part | State |
|---|---|
| Analyze queries against one schema | Done |
| Compare the same queries across two schemas | In review, #1 |
| Load partitioned tables and invisible indexes | Planned, #2 |
| Query map | Planned, #5 |
| Compare maps, so changed queries count too | Planned, #3 |
| Collect queries from an application | Not designed |
| Row counts from production | Not designed |

## Query map

`weir map --schema schema.sql queries.sql > map.json`

One entry per query:

| Field | Purpose |
|---|---|
| `id` | Matches the query with its other version |
| `loc` | File and line, shown in reports |
| `sql` | The text, so a report can show what changed |
| `tables`, `columns` | What breaks if this column is dropped? |
| `paths` | Index prefixes the query can seek on |
| `diagnostics` | Problems on this side |
| `unknown` | Parts that were not understood |

The map also stores the version of Weir and the schema it was built from.

The `paths` are what the schema allows. Which one MySQL picks depends on row
counts, so the map must not present them as the plan.

## Baseline

The baseline is the map of the commit that the branch started from, not of the
latest `main`. Otherwise other people's merges show up as changes in this pull
request.

Both maps are built in the same CI run by the same version of Weir. A map stored
earlier could come from an older version, and new diagnostics would then look
like regressions. Stored maps are still useful for history, and `diff` should
refuse to compare maps from different versions.

## Matching queries

A query on one side is matched with the other side by the first rule that applies:

1. The same name, from a `-- name: recent_orders` comment above the query.
2. The same text, ignoring whitespace, letter case of keywords, and literal values.
3. The same file and position between two matched queries.

What is left counts as added or removed. An added query has no baseline, so its
problems are reported but do not fail the check by default. A project can choose
to be stricter.

## Open questions

- How to collect queries from an ORM. Recording the SQL that tests run, with the
  call stack, avoids parsing application code but misses untested queries.
- Whether to read row counts. Without them a full scan of a 100-row table looks
  as bad as one of 10 million rows.
