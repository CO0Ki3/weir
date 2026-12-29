#!/usr/bin/env python3
"""Compares the schema that Weir builds from migrations with that of a real server.

Random series of migrations run on the server. Those that it accepts go to a folder,
and `weir map` has to show the same for that folder as for the dump of the server.

usage: scripts/fuzz_replay.py --database mysql|mariadb|postgresql [--container NAME] [--count N] [--seed N]

Needs a running container, as for `fuzz_migration.py`. The databases `weir_replay_*` in it
are dropped and recreated.
"""
import argparse, json, pathlib, random, re, subprocess, sys, tempfile

parser = argparse.ArgumentParser()
parser.add_argument("--database", choices=["mysql", "mariadb", "postgresql"], default="mysql")
parser.add_argument("--container")
parser.add_argument("--count", type=int, default=100)
parser.add_argument("--seed", type=int, default=random.randrange(10**6))
parser.add_argument("--shown", type=int, default=3)
args = parser.parse_args()
DATABASE, POSTGRES = args.database, args.database == "postgresql"
CONTAINER = args.container or {"mysql": "weir-mysql", "mariadb": "weir-mariadb", "postgresql": "weir-pg"}[DATABASE]
ROOT = pathlib.Path(__file__).resolve().parent.parent
WEIR = ROOT / "target/debug/weir"
STEPS = 45
rng = random.Random(args.seed)
pick = rng.choice


def docker(command, text=""):
    done = subprocess.run(["docker", "exec", "-i", CONTAINER, *command], input=text, capture_output=True, text=True)
    return done.stdout, done.stderr


TABLES, COLUMNS = ["users", "orders", "items"], list("abcdef")


def column_type():
    if POSTGRES:
        return pick(["int", "integer", "bigint", "bigint", "bigint", "smallint", "varchar(20)", "character varying(30)", "text", "numeric(10,2)",
                     "decimal(8,3)", "timestamptz", "timestamp", "timestamp(3) with time zone", "timestamptz(3)", "date", "bool",
                     "uuid", "jsonb", "float8", "real", "int[]", "char(4)", "varchar(9) collate \"C\"", "serial", "bigserial"])
    return pick(["int", "integer", "bigint", "bigint", "bigint", "bigint unsigned", "varchar(20)", "varchar(30)", "char(4)", "text", "decimal(10,2)",
                 "numeric(8,3)", "datetime", "datetime(6)", "timestamp null", "date", "boolean", "bool", "double", "json",
                 "enum('a','b')", "varchar(20) character set latin1", "varchar(20) collate utf8mb4_bin", "smallint", "tinyint(1)"])


def options(kind, table):
    out = ""
    if rng.random() < 0.3 and "serial" not in kind:
        out += " not null" if "null" not in kind else ""
    if rng.random() < 0.2 and re.match(r"(int|big|small|dec|num)", kind) and "[" not in kind:
        out += " default 1"
    chance = rng.random()
    if chance < 0.06:
        out += " unique"
    elif chance < 0.09:
        out += f" references {pick(TABLES)} (id)"
    elif chance < 0.11:
        out += f" references {pick(TABLES)}"
    elif chance < 0.14:
        out += " check (id > 0)" if POSTGRES or DATABASE == "mariadb" else ""
    return out


def column(name, table):
    kind = column_type()
    return f"{name} {kind}{options(kind, table)}"


def some():
    return ", ".join(rng.sample(COLUMNS, pick([1, 1, 2, 2, 3])))


def first(table):
    """A table that every server takes."""
    lines = ["id bigint not null primary key"] + [f"{c} {column_type()}" for c in COLUMNS[:5]]
    return f"create table {table} ({', '.join(lines)})"


def create(table):
    lines = [f"id bigint {pick(['primary key', 'not null primary key'])}"]
    lines += [column(c, table) for c in rng.sample(COLUMNS, 4)]
    if rng.random() < 0.3:
        lines[0] = "id bigint not null"
        lines.append(pick(["primary key (id)", f"constraint {table}_pk primary key (id)"]))
    if rng.random() < 0.3:
        lines.append(pick([f"unique ({some()})", f"constraint {table}_u unique ({some()})"]))
    if rng.random() < 0.2:
        c = pick(COLUMNS)
        lines.append(pick([f"foreign key ({c}) references {pick(TABLES)} (id)",
                           f"constraint {table}_f foreign key ({c}) references {pick(TABLES)} (id) on delete cascade"]))
    if rng.random() < 0.2:
        lines.append(pick([f"check ({pick(COLUMNS)} is not null)", f"constraint {table}_c check (id > 0)"]))
    if not POSTGRES and rng.random() < 0.4:
        lines.append(pick([f"key ({some()})", f"index {table}_i ({some()})", f"key {table}_i ({some()}) using btree"]))
    tail = "" if POSTGRES else pick(["", "", " engine=innodb", " default charset=latin1", " charset utf8mb4 collate utf8mb4_unicode_ci", " collate=utf8mb4_bin"])
    return f"create table {pick(['', 'if not exists '])}{table} ({', '.join(lines)}){tail}"


# Names that a server or an earlier step may have given
def names(table, columns):
    c, d = pick(COLUMNS), pick(COLUMNS)
    if POSTGRES:
        return pick([f"{table}_u", f"{table}_f", f"{table}_c", f"{table}_pk", f"{table}_pkey", f"{table}_{c}_key", f"{table}_{c}_fkey",
                     f"{table}_id_check", f"{table}_check", f"{table}_{c}_{d}_key", "x1", "x2", "x3", f"{table}_{c}_check"])
    return pick([f"{table}_u", f"{table}_f", f"{table}_c", f"{table}_i", c, c, f"{c}_2", f"{table}_ibfk_1", f"{table}_chk_1", "x1", "x2", "x3"])


def change(table):
    c, d = pick(COLUMNS), pick(COLUMNS)
    name, new = names(table, None), pick(["x1", "x2", "x3"])
    both = [
        f"add column {column(c, table)}", f"add column {column(c, table)}", f"add {column(c, table)}",
        f"drop column {c}", f"drop {c}", f"rename column {c} to {d}",
        f"add constraint {new} unique ({some()})", f"add unique ({some()})",
        f"add constraint {new} foreign key ({c}) references {pick(TABLES)} (id)", f"add foreign key ({c}) references {pick(TABLES)} (id)",
        f"add constraint {new} check ({c} is not null)", f"add check ({c} is not null)",
        f"alter column {c} set default 1", f"alter {c} drop default", f"rename to {pick(TABLES)}",
        f"drop constraint {name}", f"drop constraint {name}",
    ]
    if POSTGRES:
        return pick(both + [
            f"alter column {c} type {column_type()}", f"alter {c} set data type text using {c}::text",
            f"alter column {c} set not null", f"alter column {c} drop not null", f"rename {c} to {d}",
            f"add column if not exists {column(c, table)}", f"drop column if exists {c} cascade", f"drop constraint if exists {name}",
            f"rename constraint {name} to {new}", f"add constraint {new} foreign key ({c}) references {pick(TABLES)} not valid",
            f"alter column id drop default", f"alter column {c} add generated by default as identity",
            f"add primary key (id)", f"add constraint {new} unique using index {pick(['i1', 'i2', 'i3'])}", "set (fillfactor = 80)",
            f"add column {c} int generated always as (id * 2) stored", f"alter column {c} drop identity if exists",
        ])
    return pick(both + [
        f"modify {column(c, table)}", f"modify column {column(c, table)}", f"change {c} {column(d, table)}", f"change column {c} {column(c, table)}",
        f"modify {c} int first", f"modify {c} int after {d}", f"add column {column(c, table)} first", f"add {c} int after {d}",
        f"add index ({some()})", f"add index {new} ({some()})", f"add key {new} ({some()} desc)", f"add unique key {new} ({some()})",
        f"add unique index ({some()})", f"drop index {name}", f"drop index {name}", f"drop key {name}", f"drop foreign key {name}",
        f"rename index {name} to {new}", "drop primary key", "drop primary key, add primary key (id)", f"drop primary key, add primary key (id, {c})",
        "convert to character set latin1", "convert to character set utf8mb4 collate utf8mb4_bin", "default character set latin1",
        "collate utf8mb4_unicode_ci", "engine=innodb", "comment='x', auto_increment=5", f"add column ({column(c, table)}, {column(d, table)})",
        f"add column {c} int generated always as (id + 1) stored", f"add column {c} int as (id + 1)", f"add index {new} ({c}(3))",
        f"modify id bigint not null auto_increment", f"drop index {name}, add index {name} ({some()})", f"rename as {pick(TABLES)}",
    ])


def step():
    table = pick(TABLES)
    chance = rng.random()
    if chance < 0.62:
        text = change(table)
        if rng.random() < 0.15 and "rename" not in text:
            more = change(table)
            # The type that MySQL picks for a text depends on both.
            sizes = "convert" in text + more and re.search(r"modify|change|text", text + more)
            text += f", {more}" if "rename" not in more and not sizes else ""
        return f"alter table {table} {text}"
    index = pick(["i1", "i2", "i3"])
    if chance < 0.84:
        if POSTGRES:
            return pick([
                f"create index {index} on {table} ({some()})", f"create unique index {index} on {table} ({some()})",
                f"create index on {table} ({some()})", f"create index concurrently if not exists {index} on {table} using btree ({pick(COLUMNS)} desc)",
                f"create index {index} on {table} ({pick(COLUMNS)}) where {pick(COLUMNS)} is not null",
                f"create index {index} on {table} ({pick(COLUMNS)}) include ({pick(COLUMNS)})",
                f"drop index {index}", f"drop index if exists {index}", f"alter index {index} rename to {pick(['i1', 'i2', 'i3'])}",
            ])
        return pick([
            f"create index {index} on {table} ({some()})", f"create unique index {index} on {table} ({some()})",
            f"create index {index} using btree on {table} ({pick(COLUMNS)} desc)", f"create index {index} on {table} ({pick(COLUMNS)}) algorithm=inplace",
            f"create fulltext index {index} on {table} ({pick(COLUMNS)})", f"drop index {index} on {table}", f"drop index {index} on {table}",
        ])
    if chance < 0.9:
        return create(table)
    if chance < 0.93:
        return f"drop table {pick(['', 'if exists '])}{table}{' cascade' if POSTGRES and rng.random() < 0.5 else ''}"
    if chance < 0.96 and not POSTGRES:
        return pick([f"create table {pick(TABLES)} like {table}", f"rename table {table} to {pick(TABLES)}"])
    return pick([f"insert into {table} (id) select 1 where 1 = 0", f"update {table} set id = id where 1 = 0", f"delete from {table}"])


def run(series):
    """Runs each series in a database of its own, and returns what was accepted and the dumps."""
    lines, places = [], {}
    for n, steps in enumerate(series):
        name = f"weir_replay_{n}"
        if POSTGRES:
            lines += [f"drop database if exists {name};", f"create database {name};", f"\\c {name}"]
        else:
            lines += [f"drop database if exists {name};", f"create database {name};", f"use {name};"]
        for s, text in enumerate(steps):
            lines.append(text + ";")
            places[len(lines)] = (n, s)
    text = "\n".join(lines) + "\n"
    if POSTGRES:
        _, errors = docker(["psql", "-U", "postgres", "-qAt", "-f", "-"], text)
        failed = {places.get(int(n)) for n in re.findall(r"^psql:<stdin>:(\d+): ERROR", errors, re.M)}
    else:
        _, errors = docker([DATABASE, "-uroot", "-f"], text)
        failed = {places.get(int(n)) for n in re.findall(r"ERROR \d+ \(\w+\) at line (\d+)", errors)}
    good = [[t for s, t in enumerate(steps) if (n, s) not in failed] for n, steps in enumerate(series)]
    # All dumps in one go, with a line between them
    if POSTGRES:
        dump = "pg_dump -U postgres --schema-only weir_replay_$n"
    else:
        dump = f"{'mariadb-dump' if DATABASE == 'mariadb' else 'mysqldump'} -uroot --no-data weir_replay_$n"
    script = f"for n in $(seq 0 {len(series) - 1}); do {dump}; echo '==== weir ===='; done"
    out, _ = docker(["sh", "-c", script])
    return good, out.split("==== weir ====\n")[:len(series)]


def described(schema):
    done = subprocess.run([WEIR, "map", "--database", DATABASE, "--schema", schema], capture_output=True, text=True)
    if done.returncode:
        return done.stderr.strip()
    return json.loads(done.stdout)


def same_prefix(text):
    """How much of a text MariaDB indexes depends on its character set."""
    return re.sub(r"\((768|3072|1024)\)", "(768)", text) if DATABASE == "mariadb" else text


def plain(value):
    """Without the order of indexes and keys, which means nothing."""
    if isinstance(value, dict):
        return {k: plain(v) for k, v in value.items()}
    if isinstance(value, list):
        items = [plain(v) for v in value]
        if items and isinstance(items[0], dict) and "nullable" not in items[0]:
            items.sort(key=lambda v: json.dumps(v, sort_keys=True))
        return items
    return same_prefix(value) if isinstance(value, str) else value


def differences(a, b, path=""):
    if isinstance(a, dict) and isinstance(b, dict):
        for k in sorted(set(a) | set(b)):
            yield from differences(a.get(k), b.get(k), f"{path}/{k}")
    elif isinstance(a, list) and isinstance(b, list) and len(a) == len(b):
        for i, (x, y) in enumerate(zip(a, b)):
            yield from differences(x, y, f"{path}/{i}")
    elif a != b:
        yield f"{path}: server {json.dumps(a)[:300]}\n      weir {json.dumps(b)[:300]}"


def main():
    subprocess.run(["cargo", "build", "--quiet"], cwd=ROOT, check=True)
    done = wrong = steps = 0
    left = args.count
    while left > 0:
        size = min(left, 25)
        left -= size
        series = [[first(t) for t in TABLES] + [step() for _ in range(STEPS)] for _ in range(size)]
        good, dumps = run(series)
        for statements, dump in zip(good, dumps):
            with tempfile.TemporaryDirectory() as folder:
                folder = pathlib.Path(folder)
                (folder / "dump.sql").write_text(dump)
                (folder / "migrations").mkdir()
                half = len(statements) // 2
                for i, part in enumerate([statements[:half], statements[half:]]):
                    (folder / "migrations" / f"V{i + 1}__x.sql").write_text("".join(f"{t};\n" for t in part))
                server, weir = plain(described(folder / "dump.sql")), plain(described(folder / "migrations"))
            done += 1
            steps += len(statements)
            if server != weir:
                wrong += 1
                if wrong <= args.shown:
                    print("\n" + ";\n".join(statements))
                    found = [weir] if isinstance(weir, str) else [f"server: {server}"] if isinstance(server, str) else list(differences(server, weir))
                    print("  -> " + "\n  -> ".join(found[:6]))
    print(f"seed {args.seed}: {done} schemas from {steps} statements, {wrong} wrong")
    sys.exit(wrong > 0)


main()
