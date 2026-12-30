# Contributing

`cargo test` runs everything that needs no database. CI also checks `cargo fmt` and
`cargo clippy --all-targets -- -D warnings`. `rust-toolchain` pins the version of Rust.

## A wrong or a missing warning

This is the most useful report. Please send the `CREATE TABLE` statements and the query,
with names changed if they are private, and what the database does, such as the output
of `EXPLAIN`. Never send real data.

Each folder in `examples/<database>` is one such case with its expected output. Add one
for what you fix, and write the output with

```
UPDATE_EXAMPLES=1 cargo test --test examples
```

Then read the difference before you commit it.

## Rules come from servers

Databases do not always do what their documentation or common advice says, so every rule
is compared with a real server. The scripts `scripts/fuzz*.py` make random tables,
queries or migrations, ask a server in a container, and print where Weir disagrees:

```
docker run -d --rm --name weir-mysql -e MYSQL_ALLOW_EMPTY_PASSWORD=1 mysql:8.4
python3 scripts/fuzz.py --count 1500
```

`python3 scripts/projects.py` needs no server and shows whether the migrations of real
projects are still read to the end.

Run the one for the database whose rules you change. A new rule needs a fuzzer that can
prove it wrong.

A wrong warning is worse than a missing one, because people stop reading. If the schema
and the query do not decide it, say less.

## Where things are

| Files in `src` | |
|---|---|
| `catalog.rs`, `postgres.rs` | Read a schema |
| `chunk.rs` | Splits a script into statements and prepares their text |
| `lower.rs` | Turns a statement into a logical plan |
| `plan.rs`, `print.rs` | The plan, and how it is written |
| `rules.rs` | What differs between databases |
| `facts.rs`, `access.rs` | Keys of a result, and the indexes that a query can use |
| `analyze.rs`, `suggest.rs`, `redundant.rs` | Problems, and indexes to add or drop |
| `diff.rs`, `breaks.rs` | Compare two schemas or two sets of queries |
| `migration.rs` | Locks and copies of a schema change |
| `collect.rs`, `shape.rs`, `origin.rs`, `mybatis.rs` | Where queries come from |

To support another database, start with its entry in `rules.rs` and a fuzzer. See
[the support plan](docs/support.md).

## Releasing

Between releases the version in `Cargo.toml` ends in `-dev`, and the action builds from
source. For a release:

1. In a pull request, remove `-dev`, write the section of the version in `CHANGELOG.md`,
   and put the version in the examples of `README.md`.
2. Tag the merged commit as `v<version>` and push the tag. A workflow builds the programs,
   tests them on each system and makes a draft.
3. Read the draft, try an archive, and publish it.
4. Set the next version with `-dev`.
