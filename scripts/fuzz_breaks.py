#!/usr/bin/env python3
"""Changes random schemas and compares which queries of the old version `weir diff`
reports as failing with which ones a real server rejects.

usage: scripts/fuzz_breaks.py --database mysql|mariadb|postgresql [--container NAME] [--count N] [--seed N]

Needs a running container, as for `fuzz.py` and `fuzz_postgres.py`. The databases
or schemas `weir_breaks_N` in it are dropped and recreated.

A value that does not fit the new type of its column, such as 'x' for a number,
fails as well. That depends on the value and is not compared.
"""
import argparse, json, pathlib, random, re, subprocess, sys, tempfile

parser = argparse.ArgumentParser()
parser.add_argument("--database", choices=["mysql", "mariadb", "postgresql"], default="mysql")
parser.add_argument("--container")
parser.add_argument("--count", type=int, default=2400)
parser.add_argument("--seed", type=int, default=random.randrange(10**6))
args = parser.parse_args()
DATABASE, SEED = args.database, args.seed
CONTAINER = args.container or {"mysql": "weir-mysql", "mariadb": "weir-mariadb", "postgresql": "weir-pg"}[DATABASE]
ROOT = pathlib.Path(__file__).resolve().parent.parent
WEIR = ROOT / "target/debug/weir"
POSTGRES = DATABASE == "postgresql"
QUERIES = 60
ROUNDS = max(1, args.count // QUERIES)
VALUES = ["Incorrect integer value", "Truncated incorrect", "invalid input syntax"]
rng = random.Random(SEED)

NUMBER, TEXT = "int", "varchar(50)"
NAMES = ["a", "b", "c", "d", "e", "f"]


class Column:
    def __init__(self, name):
        self.name = name
        self.type = rng.choice([NUMBER, NUMBER, TEXT])
        self.required = rng.random() < 0.3
        self.default = rng.random() < 0.4

    def sql(self):
        default = {NUMBER: " default 1", TEXT: " default 'x'"}[self.type]
        return f"{self.name} {self.type}{' not null' * self.required}{default * self.default}"


def schema():
    tables = {}
    for name in ["t", "u", "v"]:
        columns = [Column(c) for c in rng.sample(NAMES, rng.randint(2, 4))]
        tables[name] = (columns, rng.sample([c.name for c in columns], 1))
    return tables


def change(tables):
    """Another version of the schema, as a few migrations would leave it."""
    new = {t: (list(columns), list(indexes)) for t, (columns, indexes) in tables.items()}
    for _ in range(rng.randint(1, 3)):
        table = rng.choice(list(new))
        columns, indexes = new[table]
        free = [n for n in NAMES if n not in [c.name for c in columns]]
        what = rng.randrange(6)
        if what == 0 and len(columns) > 1:
            gone = columns.pop(rng.randrange(len(columns)))
            indexes[:] = [i for i in indexes if i != gone.name]
        elif what in (1, 2) and free:
            columns.append(Column(rng.choice(free)))
        elif what == 3 and len(new) > 1:
            del new[table]
        elif what == 4:
            indexes.clear()
        elif what == 5:
            at = rng.randrange(len(columns))
            columns[at] = Column(columns[at].name)
    return new


def ddl(tables):
    out = []
    for name, (columns, indexes) in tables.items():
        key = "id serial primary key" if POSTGRES else "id int primary key auto_increment"
        inside = [key] + [c.sql() for c in columns]
        if not POSTGRES:
            inside += [f"key i_{c} ({c})" for c in indexes]
        out.append(f"create table {name} ({', '.join(inside)});")
        if POSTGRES:
            out += [f"create index i_{name}_{c} on {name} ({c});" for c in indexes]
    return out


def value(column):
    return str(rng.randint(1, 9)) if column.type == NUMBER else "'x'"


def query(tables):
    name = rng.choice(list(tables))
    columns, indexes = tables[name]
    c, d = rng.choice(columns), rng.choice(columns)
    kind = rng.randrange(10)
    if kind == 0:
        return f"select {c.name}, {d.name} from {name} where {c.name} = {value(c)} order by {d.name}"
    if kind == 1:
        return f"select * from {name} where {c.name} = {value(c)}"
    if kind == 2:
        given = rng.sample(columns, rng.randint(1, len(columns)))
        names, values = ", ".join(g.name for g in given), ", ".join(value(g) for g in given)
        return f"insert into {name} ({names}) values ({values})"
    if kind == 3:
        first = "default" if POSTGRES else "null"
        return f"insert into {name} values ({', '.join([first] + [value(g) for g in columns])})"
    if kind == 4:
        return f"update {name} set {c.name} = {value(c)} where {d.name} = {value(d)}"
    if kind == 5:
        return f"delete from {name} where {c.name} = {value(c)}"
    if kind == 6:
        return f"select {c.name}, count(*) from {name} group by {c.name}"
    if kind == 7 and indexes and not POSTGRES:
        return f"select id from {name} force index (i_{indexes[0]}) where {indexes[0]} = 1"
    other = rng.choice([t for t in tables if t != name] or [name])
    if other == name:
        return f"select id from {name}"
    e = rng.choice(tables[other][0])
    if kind == 8:
        return f"select x.{c.name}, y.{e.name} from {name} x join {other} y on y.id = x.id where {rng.choice([c.name, e.name])} is null"
    return f"select id from {name} x where exists (select 1 from {other} y where y.id = x.id and y.{e.name} = {value(e)})"


def client(args, text):
    done = subprocess.run(
        ["docker", "exec", "-i", CONTAINER, *args], input=text, capture_output=True, text=True
    )
    return done.stdout + done.stderr


def admin(text):
    """Runs one statement per line and returns the errors by line."""
    if POSTGRES:
        out = client(["psql", "-U", "postgres", "-q", "-f", "-"], text)
        return {int(n): e for n, e in re.findall(r"psql:<stdin>:(\d+): ERROR:\s+(.*)", out)}
    out = client([DATABASE, "-uroot", "-f"], text)
    return {int(n): e for n, e in re.findall(r"ERROR \d+ \(\w+\) at line (\d+): (.*)", out)}


def server(schemas, queries):
    """The errors of each query in each schema."""
    lines, places = [], {}
    for n, (tables, wanted) in enumerate(zip(schemas, queries)):
        if POSTGRES:
            lines += [f"drop schema if exists weir_breaks_{n} cascade; create schema weir_breaks_{n}; set search_path = weir_breaks_{n};"]
        else:
            lines += [f"drop database if exists weir_breaks_{n}; create database weir_breaks_{n}; use weir_breaks_{n};"]
        lines += ddl(tables)
        for i, q in enumerate(wanted):
            lines.append("begin;")
            lines.append(q + ";")
            places[len(lines)] = (n, i)
            lines.append("rollback;")
    found = {}
    for line, error in admin("\n".join(lines) + "\n").items():
        assert line in places, f"{lines[line - 1]}: {error}"
        found[places[line]] = error
    return found


def reported(before, after, queries):
    with tempfile.TemporaryDirectory() as folder:
        folder = pathlib.Path(folder)
        (folder / "a.sql").write_text("\n".join(ddl(before)))
        (folder / "b.sql").write_text("\n".join(ddl(after)))
        (folder / "old.sql").write_text(";\n".join(queries) + ";\n")
        (folder / "new.sql").write_text("select 1;\n")
        done = subprocess.run(
            [WEIR, "diff", "--database", DATABASE, "--json", "--before", "a.sql", "--after", "b.sql",
             "--before-queries", "old.sql", "--after-queries", "new.sql"],
            cwd=folder, capture_output=True, text=True,
        )
        assert done.returncode in (0, 1), done.stderr
        found = {}
        for b in json.loads(done.stdout)["broken"]:
            found.setdefault(b["loc"]["line"] - 1, []).append(b["problem"]["message"])
        return found


def main():
    subprocess.run(["cargo", "build", "--quiet"], cwd=ROOT, check=True)
    befores = [schema() for _ in range(ROUNDS)]
    afters = [change(b) for b in befores]
    queries = [[query(b) for _ in range(QUERIES)] for b in befores]
    old, new = server(befores, queries), server(afters, queries)
    wrong = right = 0
    for n in range(ROUNDS):
        found = reported(befores[n], afters[n], queries[n])
        for i, q in enumerate(queries[n]):
            fails = new.get((n, i))
            if (n, i) in old or fails and any(v in fails for v in VALUES):
                continue
            right += bool(fails) and i in found
            if bool(fails) != (i in found):
                wrong += 1
                if wrong <= 8:
                    print(f"\n{q}\n  server: {fails}\n  weir: {found.get(i)}")
                    print("  " + "\n  ".join(ddl(befores[n]) + ["->"] + ddl(afters[n])))
    print(f"seed {SEED}: {ROUNDS * QUERIES} queries, {right} fail as reported, {wrong} wrong")
    sys.exit(wrong > 0)


main()
