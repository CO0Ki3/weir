# Examples

- `mysql/`, `mariadb/`, `postgresql/`,
  `sqlserver/`,
  `sqlite/`, `oracle/`: one folder per kind of problem. `schema.sql` or `before.sql` and
  `after.sql` hold the schema, `query.sql` the query with a note on what is wrong,
  and `expected.txt` what Weir says.
- `apps/`: whole applications that CI migrates, runs, and checks.

Other databases get a folder next to them. `cargo test` compares every
`expected.txt` with the real output.
