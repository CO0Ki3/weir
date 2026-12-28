#!/usr/bin/env python3
"""Checks the analyzer's claims against a real SQL Server.

The counterpart of fuzz.py; see there for what counts as wrong. Whether SQL
Server accepts the grouping of a query is compared too.

usage: scripts/fuzz_sqlserver.py [--container NAME] [--count N] [--seed N]

  docker run -d --rm --user root --name weir-mssql -e ACCEPT_EULA=Y \\
    -e MSSQL_SA_PASSWORD=Weir_test_1 mcr.microsoft.com/mssql/server:2022-latest

The database `weir_fuzz_SEED` in that container is dropped and recreated.
"""
import argparse, collections, json, pathlib, random, re, subprocess, sys, tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCHEMA = """
create table t1 (id int not null primary key, a int not null, b int, s varchar(10) collate Latin1_General_CI_AS);
create unique index ub on t1 (b); create index ka on t1 (a); create index live on t1 (s) where b is not null;
create table t2 (id int not null primary key nonclustered, t1_id int not null, a int, s nvarchar(10) not null);
create unique clustered index uta on t2 (t1_id, a, id); create index ks on t2 (s);
create table t3 (x int not null, y int not null, v int, primary key (x, y));
create index kv on t3 (v, y desc); create index part on t3 (y) where v = 3;
GO
create view vt1 as select d.* from t1 d where d.id < 150;
GO
create view wt1 as select distinct d.* from t1 d;
GO
create view vt2 as select d.* from t2 d where d.id < 150;
GO
create view wt2 as select distinct d.* from t2 d;
GO
create view vt3 as select d.* from t3 d where d.x < 150;
GO
create view wt3 as select distinct d.* from t3 d;
GO
"""
INT = {"t1": ["id", "a", "b"], "t2": ["id", "t1_id", "a"], "t3": ["x", "y", "v"]}
TEXT = {"t1": ["s"], "t2": ["s"], "t3": []}
OPTIONS = ["", "option (fast 1)", "option (fast 1, loop join)", "option (fast 1, force order, loop join)", "option (order group, fast 1)"]


def rows(rng):
    maybe = lambda v: "null" if rng.random() < 0.3 else v
    text = lambda: rng.choice(["'a'", "'A'", "'b'", "'ab'"])
    out = [f"insert into t1 values ({i},{rng.randrange(6)},{1000 + i if i else 'null'},{maybe(text())});" for i in range(200)]
    out += [f"insert into t2 values ({i},{rng.randrange(60)},{maybe(rng.randrange(6))},N{text()});" for i in range(300)]
    out += [f"insert into t3 values ({x},{y},{maybe(rng.randrange(6))});" for x in range(30) for y in range(8)]
    return "\n".join(out)


def generate(rng):
    rels = [(rng.choice(list(INT)), f"r{i}") for i in range(rng.choice([1, 2, 2, 3]))]
    pick = lambda pool, kinds: rng.choice([f"{n}.{c}" for t, n in pool for c in kinds[t]] or [None])
    either = lambda pool: pick(pool, INT if rng.random() < 0.75 else {t: INT[t] + TEXT[t] for t in INT})

    def condition(pool):
        c, kind, text = pick(pool, INT), rng.random(), pick(pool, TEXT)
        if text and kind < 0.2:
            return rng.choice([f"{text} = 'a'", f"{text} = N'a'", f"lower({text}) = 'a'", f"{text} like 'a%'", f"{text} is null"])
        if kind < 0.5:
            return f"{c} = {rng.randrange(6)}"
        if kind < 0.6:
            return f"{c} is not null"
        if kind < 0.7:
            return f"{c} is null"
        if kind < 0.8:
            return f"({c} = {rng.randrange(6)} or {pick(pool, INT)} > 2)"
        return rng.choice([f"{c} in (1, 2, 3)", f"{c} > 3"])

    def table(i):
        name, kind = rels[i][0], rng.random()
        if rng.random() < 0.08:
            return f"{rng.choice('vvw')}{name} r{i}"
        if kind < 0.08:
            return f"(select d{i}.* from {name} d{i} where d{i}.{rng.choice(INT[name])} = {rng.randrange(6)}) r{i}"
        if kind < 0.12:
            return f"(select distinct d{i}.* from {name} d{i}) r{i}"
        return f"{name} r{i}"

    source = table(0)
    for i in range(1, len(rels)):
        on = [f"{pick(rels[i:i+1], INT)} = {pick(rels[:i], INT)}" for _ in range(rng.choice([1, 1, 2]))]
        if rng.random() < 0.3:
            on.append(condition(rels[: i + 1]))
        source += f" {rng.choice(['join', 'join', 'left join', 'left join', 'full join'])} {table(i)} on {' and '.join(on)}"
    where = [condition(rels) for _ in range(rng.choice([0, 1, 1, 2]))]
    if where:
        source += " where " + " and ".join(where)
    group = sorted({either(rels) for _ in range(rng.choice([0, 1, 1, 2]))})
    extra = either(rels)
    # A column may be sorted by once only.
    pool = group if group and rng.random() < 0.9 else [either(rels) for _ in range(2)]
    order = [f"{c}{rng.choice(['', ' desc'])}" for c in rng.sample(sorted(set(pool)), rng.randint(0, len(set(pool))))]
    count = ["count(*) n"] if rng.random() < 0.8 else []
    # A window function, sometimes in the order the query asks for anyway.
    def window():
        part = f"partition by {pick(rels, INT)}" if rng.random() < 0.5 else ""
        keys = order[:1] if order and rng.random() < 0.4 else [f"{pick(rels, INT)}{rng.choice(['', ' desc'])}" for _ in range(rng.choice([0, 1, 1, 2]))]
        by = f"order by {', '.join({k.split()[0]: k for k in keys}.values())}" if keys else ""
        if not keys:
            by = "order by (select null)"
        # MariaDB wants an order to rank by.
        func = rng.choice(["row_number()", "rank()" if keys else "row_number()", "count(*)", "sum(%s)" % pick(rels, INT)])
        return f"{func} over ({part} {by})"

    windows = []
    if not group and rng.random() < 0.3:
        windows = [window() for _ in range(rng.choice([1, 1, 2]))]
    if group:
        named = [f"{c} g{i}" for i, c in enumerate(group)]
        head = ", ".join(named + ([f"{extra} e"] if rng.random() < 0.4 else []) + count)
    else:
        head = f"{extra} e"
        if windows:
            head += "".join(f", {w} w{i}" for i, w in enumerate(windows))
        elif rng.random() < 0.2:
            head = "distinct top 3 " + ", ".join(f"{c} e{i}" for i, c in enumerate([extra] + [o.split()[0] for o in order]))
    if not head.startswith("distinct"):
        head = "top 3 " + head
    keys = ", ".join(group)
    if group and rng.random() < 0.2:
        keys = rng.choice([f"rollup ({keys})", f"cube ({keys})", f"grouping sets (({keys}), ())", f"{group[0]}, rollup ({keys})"])
    tail = (f" group by {keys}" if group else "") + (f" order by {', '.join(order)}" if order else "")
    return dict(source=source, group=group, rels=rels, sql=f"select {head} from {source}{tail}")


def sqlcmd(container, sql, database="master", *flags):
    command = ["docker", "exec", "-i", container, "/opt/mssql-tools18/bin/sqlcmd", "-I", "-C", "-S", "localhost",
               "-U", "sa", "-P", "Weir_test_1", "-d", database, "-i", "/dev/stdin", *flags]
    done = subprocess.run(command, input=sql, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    return done.stdout


def narrowed(plan, name):
    """Whether something is looked up in the table `name` by an index."""
    return any("Seek(" in line and f"AS [{name}]" in line and "SEEK:(" in line for line in plan.splitlines())


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--container", default="weir-mssql")
    parser.add_argument("--count", type=int, default=500)
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--show-missed", action="store_true")
    args = parser.parse_args()
    rng = random.Random(args.seed)
    database = f"weir_fuzz_{args.seed}"
    queries = [generate(rng) for _ in range(args.count)]

    sqlcmd(args.container, f"drop database if exists {database};\nGO\ncreate database {database};\nGO\n")
    # A unique index holds one NULL, so t1.b has just one.
    out = sqlcmd(args.container, f"set nocount on;\n{SCHEMA}\nGO\n{rows(rng)}\nGO\nexec sp_updatestats;\nGO\n", database)
    if "Msg " in out:
        sys.exit(out[:2000])
    schema = sqlcmd(args.container, (ROOT / "scripts/mssql-schema.sql").read_text(), database, "-y", "0")

    subprocess.run(["cargo", "build", "--quiet"], cwd=ROOT, check=True)
    with tempfile.TemporaryDirectory() as tmp:
        tmp = pathlib.Path(tmp)
        (tmp / "schema.sql").write_text(schema)
        (tmp / "queries.sql").write_text(";\n".join(q["sql"] for q in queries))
        report = json.loads(subprocess.run(
            [ROOT / "target/debug/weir", "check", "--database", "sqlserver", "--schema", tmp / "schema.sql",
             "--json", tmp / "queries.sql"], check=True, capture_output=True, text=True).stdout)
    assert len(report) == len(queries)

    counts, plans = ["set nocount on;"], ["set showplan_text on;\nGO"]
    for i, (q, r) in enumerate(zip(queries, report)):
        known = [d for d in r["diagnostics"] if d["severity"] != "unknown"]
        q["unknown"] = [d["message"] for d in r["diagnostics"] if d["severity"] == "unknown"]
        q["codes"] = {d["code"] for d in known if not d["message"].startswith("DISTINCT")}
        ask = lambda tag, sql: counts.append(f"print '#{i} {tag}';\n{sql};\nGO")
        if q["group"]:
            keys = ", ".join(q["group"])
            ask("size", f"select coalesce(max(n), 0) from (select count(*) n from {q['source']} group by {keys}) z")
            ask("groups", f"select count(*) from (select 1 n from {q['source']} group by {keys}) z")
        inner = q["source"]
        for d in known:
            if d["code"] == "outer-join-nullified":
                name = re.search(r"`(\w+)`", d["message"]).group(1)
                inner = re.sub(rf"left join (\w+ {name} |\(select {name}\.)", r"join \1", inner)
        if inner != q["source"]:
            ask("outer", f"select count(*) from {q['source']}")
            ask("inner", f"select count(*) from {inner}")
        q["scans"] = [re.findall(r"`(\w+)`", d["message"]) for d in known if d["code"] == "full-scan"]
        for option in OPTIONS:
            # The plan repeats the text, and with it the comment.
            plans.append(f"/*#{i} plan*/ {q['sql']} {option};\nGO")

    answers = [collections.defaultdict(list) for _ in queries]
    out = sqlcmd(args.container, "\n".join(counts), database, "-h", "-1", "-W")
    for part in re.split(r"^#(?=\d+ \w+$)", out, flags=re.M)[1:]:
        head, _, body = part.partition("\n")
        number, tag = head.split(" ")
        answers[int(number)][tag].append(body.strip().split("\n")[0].strip())
    # Rejected queries have no plan to carry the comment, so ask one by one.
    out = sqlcmd(args.container, "\n".join(plans), database, "-y", "0")
    for part in re.split(r"/\*#(?=\d+ plan\*/)", out)[1:]:
        number = int(part.split(" ")[0])
        answers[number]["plan"].append(part)

    wrong, missed, claims = [], collections.Counter(), collections.Counter()

    def look(kind, q):
        missed[kind] += 1
        if args.show_missed:
            print(f"{kind.upper()}: {q['sql']}")

    for q, a in zip(queries, answers):
        codes, found = q["codes"], a["plan"]
        if q["unknown"]:
            wrong.append(("not understood: " + "; ".join(q["unknown"]), q))
        rejected = not found
        if rejected != ("arbitrary-value" in codes):
            wrong.append((f"grouping: SQL Server {'rejects' if rejected else 'accepts'} it", q))
            continue
        claims["grouping verdict"] += 1
        if rejected:
            continue
        if "redundant-aggregate" in codes:
            claims["redundant-aggregate"] += 1
            if int(a["size"][0]) > 1:
                wrong.append(("redundant-aggregate, but a group has several rows", q))
        if a["outer"]:
            claims["outer-join-nullified"] += 1
            if a["outer"] != a["inner"]:
                wrong.append(("outer-join-nullified, but the row counts differ", q))
        for names in q["scans"]:
            claims["full-scan"] += 1
            if any(all(narrowed(p, n) for n in names) for p in found):
                look("full-scan, but an index was used", q)
        if any("Constant Scan" in p for p in found) or (q["group"] and int(a["groups"][0]) <= 1):
            continue
        streams = any(not re.search(r"--Sort\(|Hash Match\(Aggregate", p) for p in found)
        if "limit-not-bounding" in codes:
            claims["limit-not-bounding"] += 1
            if streams:
                look("warned, but a plan streams", q)
        elif streams:
            claims["limit can stop early"] += 1
        else:
            look("no warning, but every plan sorts", q)

    for reason, q in wrong[:15]:
        print(f"WRONG {reason}\n  {q['sql']}")
    print(f"{len(queries)} queries, {len(wrong)} wrong")
    print("claims checked:", dict(claims))
    print("not errors, but worth a look:", dict(missed))
    sys.exit(bool(wrong))


if __name__ == "__main__":
    main()
