#!/usr/bin/env python3
"""Checks the analyzer's claims against a real Oracle server using random queries.

The counterpart of fuzz.py; see there for what counts as wrong.

usage: scripts/fuzz_oracle.py [--container NAME] [--count N] [--seed N]

Needs a running container of Oracle Database Free:
  docker run -d --rm --name weir-oracle -e ORACLE_PASSWORD=weir gvenzl/oracle-free:slim

The user `weir_fuzz_SEED` in that container is dropped and recreated.
"""
import argparse, collections, json, pathlib, random, re, subprocess, sys, tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCHEMA = """
create table t1 (id number(10) not null primary key, a number(10) not null, b number(10) unique, s varchar2(5));
create index ka on t1 (a);
create index sb on t1 (s, b);
create table t2 (id number(10) not null primary key, t1_id number(10) not null, a number(10), s nvarchar2(5) not null, constraint uta unique (t1_id, a));
create index ks on t2 (s);
create index low on t2 (lower(s));
create table t3 (x number(10) not null, y number(10) not null, v number(10), primary key (x, y));
create index kv on t3 (v, y desc);
create view vt1 as select d.* from t1 d where d.id < 150;
create view wt1 as select distinct d.* from t1 d;
create view vt2 as select d.* from t2 d where d.id < 150;
create view wt2 as select distinct d.* from t2 d;
create view vt3 as select d.* from t3 d where d.x < 150;
create view wt3 as select distinct d.* from t3 d;
"""
INT = {"t1": ["id", "a", "b"], "t2": ["id", "t1_id", "a"], "t3": ["x", "y", "v"]}
TEXT = {"t1": ["s"], "t2": ["s"], "t3": []}
HINTS = ["", "/*+ first_rows(1) */", "/*+ first_rows(1) index(r0) index(r1) index(r2) */", "/*+ first_rows(1) ordered use_nl(r0 r1 r2) index(r0) index(r1) index(r2) */"]


def rows(rng):
    maybe = lambda v: "null" if rng.random() < 0.3 else v
    text = lambda: rng.choice(["'a'", "'A'", "'b'", "'ab'"])
    out = [f"insert into t1 values ({i},{rng.randrange(6)},{1000 + i if i else 'null'},{maybe(text())});" for i in range(200)]
    out += [f"insert /*+ ignore_row_on_dupkey_index(t2, uta) */ into t2 values ({i},{rng.randrange(60)},{maybe(rng.randrange(6))},N{text()});" for i in range(300)]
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
            by = "order by null"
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
            head = "distinct " + ", ".join(f"{c} e{i}" for i, c in enumerate([extra] + [o.split()[0] for o in order]))
    keys = ", ".join(group)
    if group and rng.random() < 0.2:
        keys = rng.choice([f"rollup ({keys})", f"cube ({keys})", f"grouping sets (({keys}), ())", f"{group[0]}, rollup ({keys})"])
    tail = (f" group by {keys}" if group else "") + (f" order by {', '.join(order)}" if order else "")
    return dict(source=source, group=group, rels=rels, sql=f"select {head} from {source}{tail} fetch first 3 rows only")


def sqlplus(container, sql, user="system"):
    settings = "set pagesize 0 linesize 250 feedback off heading off define off trimspool on long 100000 sqlblanklines on\n"
    command = ["docker", "exec", "-i", container, "sqlplus", "-s", f"{user}/weir@//localhost/FREEPDB1"]
    return subprocess.run(command, input=settings + sql, text=True, capture_output=True).stdout


def narrowed(plan, name):
    """Whether something is looked up in the table `name` by an index."""
    # The plan numbers its steps, and a list below it says what each one reads.
    steps = dict(re.findall(r"^\|[* ]*(\d+) \| +([A-Z ]+?) +\|", plan, re.M))
    aliases = re.findall(rf'^ +(\d+) - .*"{name}"@"', plan, re.M | re.I) or re.findall(rf"^ +(\d+) - .*[/ ]\W?{name}\W?@", plan, re.M | re.I)
    return any(re.match(r"INDEX (RANGE|UNIQUE|SKIP) SCAN", steps.get(i, "")) for i in aliases)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--container", default="weir-oracle")
    parser.add_argument("--count", type=int, default=500)
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--show-missed", action="store_true")
    args = parser.parse_args()
    rng = random.Random(args.seed)
    database = f"weir_fuzz_{args.seed}"
    queries = [generate(rng) for _ in range(args.count)]

    sqlplus(args.container, f"drop user {database} cascade;\ncreate user {database} identified by weir quota unlimited on users;\n"
            f"grant create session, create table, create view to {database};\n")
    out = sqlplus(args.container, f"{SCHEMA}\n{rows(rng)}\ncommit;\nexec dbms_stats.gather_schema_stats(user)\n", database)
    if "ORA-" in out:
        sys.exit(out[:2000])
    schema = sqlplus(args.container, (ROOT / "scripts/oracle-schema.sql").read_text(), database)

    subprocess.run(["cargo", "build", "--quiet"], cwd=ROOT, check=True)
    with tempfile.TemporaryDirectory() as tmp:
        tmp = pathlib.Path(tmp)
        (tmp / "schema.sql").write_text(schema)
        (tmp / "queries.sql").write_text(";\n".join(q["sql"] for q in queries))
        report = json.loads(subprocess.run(
            [ROOT / "target/debug/weir", "check", "--database", "oracle", "--schema", tmp / "schema.sql",
             "--json", tmp / "queries.sql"], check=True, capture_output=True, text=True).stdout)
    assert len(report) == len(queries)

    counts, plans = [], []
    for i, (q, r) in enumerate(zip(queries, report)):
        known = [d for d in r["diagnostics"] if d["severity"] != "unknown"]
        q["unknown"] = [d["message"] for d in r["diagnostics"] if d["severity"] == "unknown"]
        q["codes"] = {d["code"] for d in known if not d["message"].startswith("DISTINCT")}
        ask = lambda tag, sql: counts.append(f"prompt #{i} {tag}\n{sql};")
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
        for hint in HINTS:
            hinted = q["sql"].replace("select ", f"select {hint} ", 1)
            plans.append(f"prompt #{i} plan\nexplain plan for {hinted};\n"
                         "select * from table(dbms_xplan.display(format => 'BASIC ALIAS'));")

    answers = [collections.defaultdict(list) for _ in queries]
    for text in (counts, plans):
        out = sqlplus(args.container, "\n".join(text) + "\n", database)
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
        codes, found = q["codes"], a["plan"]
        if q["unknown"]:
            wrong.append(("not understood: " + "; ".join(q["unknown"]), q))
        errors = {e for p in found for e in re.findall(r"ORA-\d+", p)}
        # The parser of Oracle stumbles over some long joins (ORA-02000).
        if errors - {"ORA-00979"}:
            missed[f"skipped for {', '.join(sorted(errors))}"] += 1
            continue
        rejected = bool(errors)
        if rejected != ("arbitrary-value" in codes):
            wrong.append((f"grouping: Oracle {'rejects' if rejected else 'accepts'} it", q))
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
        if any(re.search(r"\| +FILTER +\|", p) and "null" in q["sql"] for p in found) or (q["group"] and int(a["groups"][0]) <= 1):
            continue
        streams = any(not re.search(r"SORT ORDER BY|SORT GROUP BY(?! NOSORT)|HASH (GROUP BY|UNIQUE)|SORT UNIQUE(?! NOSORT)|WINDOW (SORT|BUFFER)", p) for p in found)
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
