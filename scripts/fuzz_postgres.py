#!/usr/bin/env python3
"""Checks the analyzer's claims against a real PostgreSQL server.

The counterpart of fuzz.py; see there for what counts as wrong. PostgreSQL also
rejects queries whose columns are not grouped, so that verdict is compared too.

usage: scripts/fuzz_postgres.py [--container NAME] [--count N] [--seed N]

  docker run -d --rm --name weir-pg -e POSTGRES_HOST_AUTH_METHOD=trust postgres:17

The database `weir_fuzz_SEED` in that container is dropped and recreated.
"""
import argparse, collections, json, pathlib, random, re, subprocess, sys, tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCHEMA = """
create table t1 (id int primary key, a int not null, b int unique, s text);
create index ka on t1 (a); create index low on t1 (lower(s)); create index live on t1 (s) where b is null;
create table t2 (id int primary key, t1_id int not null, a int, s text not null, unique (t1_id, a));
create index ks on t2 (s); create index kn on t2 (a desc nulls last, id);
create table t3 (x int not null, y int not null, v int, primary key (x, y));
create index kv on t3 (v, y desc); create index part on t3 (y) where v = 3;
create view vt1 as select d.* from t1 d where d.id < 150;
create view wt1 as select distinct d.* from t1 d;
create view vt2 as select d.* from t2 d where d.id < 150;
create view wt2 as select distinct d.* from t2 d;
create view vt3 as select d.* from t3 d where d.x < 150;
create view wt3 as select distinct d.* from t3 d;
"""
INT = {"t1": ["id", "a", "b"], "t2": ["id", "t1_id", "a"], "t3": ["x", "y", "v"]}
TEXT = {"t1": ["s"], "t2": ["s"], "t3": []}
LEAD = {"t1_pkey": "id", "t1_b_key": "b", "ka": "a", "low": "lower", "live": "s", "t2_pkey": "id",
        "t2_t1_id_a_key": "t1_id", "ks": "s", "kn": "a", "t3_pkey": "x", "kv": "v", "part": "y"}
# Each pushes the planner towards indexes and away from one kind of work.
SETTINGS = [
    "",
    "set enable_seqscan = off; set enable_bitmapscan = off; set enable_hashagg = off; set enable_hashjoin = off; set enable_mergejoin = off;",
    "set enable_seqscan = off; set enable_bitmapscan = off; set enable_hashagg = off; set enable_hashjoin = off; set enable_nestloop = off;",
    "set enable_seqscan = off; set enable_sort = off; set enable_hashagg = off; set enable_hashjoin = off; set enable_mergejoin = off; set enable_material = off;",
]
RESET = "reset all;"


def rows(rng):
    maybe = lambda v: "null" if rng.random() < 0.3 else v
    text = lambda: rng.choice(["'a'", "'A'", "'b'", "'ab'"])
    out = [f"insert into t1 values ({i},{rng.randrange(6)},{maybe(i)},{maybe(text())});" for i in range(200)]
    out += [f"insert into t2 values ({i},{rng.randrange(60)},{maybe(rng.randrange(6))},{text()}) on conflict do nothing;" for i in range(300)]
    out += [f"insert into t3 values ({x},{y},{maybe(rng.randrange(6))});" for x in range(30) for y in range(8)]
    return "\n".join(out + ["analyze;"])


def generate(rng):
    rels = [(rng.choice(list(INT)), f"r{i}") for i in range(rng.choice([1, 2, 2, 3]))]
    pick = lambda pool, kinds: rng.choice([f"{n}.{c}" for t, n in pool for c in kinds[t]] or [None])
    either = lambda pool: pick(pool, INT if rng.random() < 0.75 else {t: INT[t] + TEXT[t] for t in INT})

    def condition(pool):
        c, kind, text = pick(pool, INT), rng.random(), pick(pool, TEXT)
        if text and kind < 0.2:
            return rng.choice([f"{text} = 'a'", f"lower({text}) = 'a'", f"{text} like 'a%'", f"{text} ilike 'a%'", f"{text} is null"])
        if kind < 0.5:
            return f"{c} = {rng.randrange(6)}"
        if kind < 0.6:
            return f"{c} is not null"
        if kind < 0.7:
            return f"{c} is null"
        if kind < 0.8:
            return f"({c} = {rng.randrange(6)} or {pick(pool, INT)} > 2)"
        return rng.choice([f"{c} in (1, 2, 3)", f"{c} = any (array[1, 2])", f"{c} > 3"])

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
    if rng.random() < 0.15:
        where.append(f"{rng.choice(['', '', 'not '])}exists (select 1 from t2 e where e.t1_id = {pick(rels, INT)} and e.id = {rng.randrange(6)})")
    if where:
        source += " where " + " and ".join(where)
    group = sorted({either(rels) for _ in range(rng.choice([0, 1, 1, 2]))})
    extra = either(rels)
    # Sorting by something that is not grouped is an error, so mostly avoid it.
    pool = group if group and rng.random() < 0.9 else [either(rels) for _ in range(2)]
    order = [f"{rng.choice(pool)}{rng.choice(['', ' desc', ' desc nulls last', ' nulls first'])}" for _ in range(rng.choice([0, 1, 1, 2]))]
    # A window function, sometimes in the order the query asks for anyway.
    def window():
        part = f"partition by {pick(rels, INT)}" if rng.random() < 0.5 else ""
        keys = order[:1] if order and rng.random() < 0.4 else [f"{pick(rels, INT)}{rng.choice(['', ' desc'])}" for _ in range(rng.choice([0, 1, 1, 2]))]
        by = f"order by {', '.join(dict.fromkeys(keys))}" if keys else ""
        # MariaDB wants an order to rank by.
        func = rng.choice(["row_number()", "rank()" if keys else "row_number()", "count(*)", "sum(%s)" % pick(rels, INT)])
        return f"{func} over ({part} {by})"

    windows = []
    if not group and rng.random() < 0.3:
        windows = [window() for _ in range(rng.choice([1, 1, 2]))]
    head = ", ".join(group + ([extra] if rng.random() < 0.5 else []) + ["count(*)"]) if group else extra
    if windows:
        head = ", ".join([extra] + windows)
    elif not group and rng.random() < 0.2:
        head = "distinct " + ", ".join([extra] + [o.split()[0] for o in order])
    keys = ", ".join(group)
    if group and rng.random() < 0.2:
        keys = rng.choice([f"rollup ({keys})", f"cube ({keys})", f"grouping sets (({keys}), ())", f"grouping sets (({keys}), ({group[0]}))", f"{group[0]}, rollup ({keys})"])
    tail = (f" group by {keys}" if group else "") + (f" order by {', '.join(order)}" if order else "")
    return dict(source=source, group=group, rels=rels, sql=f"select {head} from {source}{tail} limit 3")


def psql(container, sql, database="postgres"):
    # Errors have to stay next to the query they belong to, so psql does not
    # buffer and both streams are joined before Docker passes them on.
    shell = f"stdbuf -o0 psql -U postgres -X -q -A -t {database} 2>&1"
    command = ["docker", "exec", "-i", container, "sh", "-c", shell]
    done = subprocess.run(command, input=sql, text=True, stdout=subprocess.PIPE)
    return done.stdout


def narrowed(plan, name):
    """Whether an index condition limits what is read of the table `name`."""
    lines = plan.splitlines()
    for i, line in enumerate(lines):
        if re.search(rf"Index (Only )?Scan .*on \w+ {name}\b", line):
            # Details of a node follow it, up to the next node.
            lead = LEAD[re.search(r"using (\w+)", line).group(1)]
            for detail in lines[i + 1:]:
                if "->" in detail:
                    break
                # A condition on a later column still walks the whole index.
                if "Index Cond" in detail and re.search(rf"\b{lead}\b", detail):
                    return True
    return False


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--container", default="weir-pg")
    parser.add_argument("--count", type=int, default=1000)
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--show-missed", action="store_true")
    args = parser.parse_args()
    rng = random.Random(args.seed)
    database = f"weir_fuzz_{args.seed}"
    queries = [generate(rng) for _ in range(args.count)]

    psql(args.container, f"drop database if exists {database};")
    psql(args.container, f"create database {database};")
    out = psql(args.container, SCHEMA + rows(rng), database)
    if "ERROR" in out:
        sys.exit(out[:2000])
    dump = subprocess.run(["docker", "exec", args.container, "pg_dump", "-U", "postgres", "--schema-only", database],
                          capture_output=True, text=True, check=True).stdout

    subprocess.run(["cargo", "build", "--quiet"], cwd=ROOT, check=True)
    with tempfile.TemporaryDirectory() as tmp:
        tmp = pathlib.Path(tmp)
        (tmp / "schema.sql").write_text(dump)
        (tmp / "queries.sql").write_text(";\n".join(q["sql"] for q in queries))
        report = json.loads(subprocess.run(
            [ROOT / "target/debug/weir", "check", "--database", "postgresql", "--schema", tmp / "schema.sql",
             "--json", tmp / "queries.sql"], check=True, capture_output=True, text=True).stdout)
    assert len(report) == len(queries)

    batch = []
    for i, (q, r) in enumerate(zip(queries, report)):
        known = [d for d in r["diagnostics"] if d["severity"] != "unknown"]
        q["unknown"] = [d["message"] for d in r["diagnostics"] if d["severity"] == "unknown"]
        q["codes"] = {d["code"] for d in known if not d["message"].startswith("DISTINCT")}
        ask = lambda tag, sql, setting="": batch.append(f"\\echo '#{i} {tag}'\n{setting} {sql}; {RESET if setting else ''}")
        if q["group"]:
            keys = ", ".join(q["group"])
            ask("size", f"select coalesce(max(n), 0) from (select count(*) n from {q['source']} group by {keys}) z")
            ask("groups", f"select count(*) from (select 1 from {q['source']} group by {keys}) z")
        inner = q["source"]
        for d in known:
            if d["code"] == "outer-join-nullified":
                name = re.search(r"`(\w+)`", d["message"]).group(1)
                inner = re.sub(rf"left join (\w+ {name} |\(select {name}\.)", r"join \1", inner)
        if inner != q["source"]:
            ask("outer", f"select count(*) from {q['source']}")
            ask("inner", f"select count(*) from {inner}")
        scans = [re.findall(r"`(\w+)`", d["message"]) for d in known if d["code"] == "full-scan"]
        q["scans"] = [names for names in scans if "e" not in names]
        for setting in SETTINGS:
            ask("plan", f"explain (costs off) {q['sql']}", setting)
    out = psql(args.container, "\n".join(batch), database)

    answers = [collections.defaultdict(list) for _ in queries]
    for part in re.split(r"^#(?=\d+ \w+$)", out, flags=re.M)[1:]:
        head, _, body = part.partition("\n")
        number, tag = head.split(" ")
        answers[int(number)][tag].append(body.strip())

    wrong, missed, claims = [], collections.Counter(), collections.Counter()

    def look(kind, q):
        missed[kind] += 1
        if args.show_missed:
            print(f"{kind.upper()}: {q['sql']}")

    for q, a in zip(queries, answers):
        codes, plans = q["codes"], a["plan"]
        if q["unknown"]:
            wrong.append(("not understood: " + "; ".join(q["unknown"]), q))
        ungrouped = any("must appear in the GROUP BY" in p for p in plans)
        if ungrouped != ("arbitrary-value" in codes):
            # The keys of a derived table are not looked at.
            if not re.search(r"\(select|\b[vw]t\d", q["source"]):
                wrong.append((f"grouping: PostgreSQL {'rejects' if ungrouped else 'accepts'} it", q))
            continue
        claims["grouping verdict"] += 1
        if any("ERROR" in p for p in plans):
            if not ungrouped:
                wrong.append(("PostgreSQL rejected the query: " + plans[0][:200], q))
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
            if any(all(narrowed(p, n) for n in names) for p in plans):
                look("full-scan, but an index was used", q)
        if any("One-Time Filter: false" in p for p in plans):
            continue
        if q["group"] and int(a["groups"][0]) <= 1:
            continue  # One group needs no sort, yet still reads every row.
        blocking = lambda p: re.search(r"(^|->|\s)(Sort  |Sort$|HashAggregate|Aggregate$|HashSetOp)", p.replace("Incremental Sort", "Incremental"), re.M)
        streams = any(not blocking(p) for p in plans)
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
