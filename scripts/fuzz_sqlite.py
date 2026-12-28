#!/usr/bin/env python3
"""Checks the analyzer's claims against SQLite, through the module of Python.

The counterpart of fuzz.py; see there for what counts as wrong.

usage: scripts/fuzz_sqlite.py [--count N] [--seed N]
"""
import argparse, collections, json, pathlib, random, re, sqlite3, subprocess, sys, tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCHEMA = """
create table t1 (id integer primary key, a int not null, b int unique, s text collate nocase);
create index ka on t1 (a); create index sn on t1 (s); create index live on t1 (a) where b is null;
create table t2 (id int not null primary key, t1_id int not null, a int, s text not null, unique (t1_id, a));
create index ks on t2 (s); create index low on t2 (lower(s));
create table t3 (x int not null, y int not null, v int, primary key (x, y)) without rowid;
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


def rows(rng, db):
    maybe = lambda v: None if rng.random() < 0.3 else v
    text = lambda: rng.choice(["a", "A", "b", "ab", "1", "01"])
    db.executemany("insert into t1 values (?, ?, ?, ?)", [(i, rng.randrange(6), maybe(i), maybe(text())) for i in range(200)])
    db.executemany("insert or ignore into t2 values (?, ?, ?, ?)", [(i, rng.randrange(60), maybe(rng.randrange(6)), text()) for i in range(300)])
    db.executemany("insert into t3 values (?, ?, ?)", [(x, y, maybe(rng.randrange(6))) for x in range(30) for y in range(8)])


def generate(rng):
    rels = [(rng.choice(list(INT)), f"r{i}") for i in range(rng.choice([1, 2, 2, 3]))]
    pick = lambda pool, kinds: rng.choice([f"{n}.{c}" for t, n in pool for c in kinds[t]] or [None])
    either = lambda pool: pick(pool, INT if rng.random() < 0.7 else {t: INT[t] + TEXT[t] for t in INT})

    def condition(pool):
        c, kind, text = pick(pool, INT), rng.random(), pick(pool, TEXT)
        if text and kind < 0.25:
            return rng.choice([f"{text} = 'a'", f"{text} = 1", f"lower({text}) = 'a'", f"{text} like 'a%'", f"{text} glob 'a*'", f"{text} is null"])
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
        # Integers with texts too, since SQLite converts between them.
        on = [f"{either(rels[i:i+1])} = {either(rels[:i])}" for _ in range(rng.choice([1, 1, 2]))]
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
    order = [f"{either(rels)}{rng.choice(['', ' desc'])}" for _ in range(rng.choice([0, 1, 1, 2]))]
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
    head = ", ".join(group + [extra, "count(*)"]) if group else extra
    if windows:
        head = ", ".join([extra] + windows)
    elif not group and rng.random() < 0.2:
        head = "distinct " + ", ".join([extra] + [o.split()[0] for o in order])
    tail = (f" group by {', '.join(group)}" if group else "") + (f" order by {', '.join(order)}" if order else "")
    return dict(source=source, group=group, extra=extra, rels=rels, head=head, tail=tail,
                sql=f"select {head} from {source}{tail} limit 3")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--count", type=int, default=1000)
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--show-missed", action="store_true")
    args = parser.parse_args()
    rng = random.Random(args.seed)
    queries = [generate(rng) for _ in range(args.count)]
    db = sqlite3.connect(":memory:")
    db.executescript(SCHEMA)
    rows(rng, db)
    one = lambda sql: db.execute(sql).fetchone()[0]

    subprocess.run(["cargo", "build", "--quiet"], cwd=ROOT, check=True)
    with tempfile.TemporaryDirectory() as tmp:
        tmp = pathlib.Path(tmp)
        schema = [sql for (sql,) in db.execute("select sql from sqlite_schema where sql is not null")]
        (tmp / "schema.sql").write_text(";\n".join(schema))
        (tmp / "queries.sql").write_text(";\n".join(q["sql"] for q in queries))
        report = json.loads(subprocess.run(
            [ROOT / "target/debug/weir", "check", "--database", "sqlite", "--schema", tmp / "schema.sql",
             "--json", tmp / "queries.sql"], check=True, capture_output=True, text=True).stdout)
    assert len(report) == len(queries)

    wrong, missed, claims = [], collections.Counter(), collections.Counter()

    def look(kind, q):
        missed[kind] += 1
        if args.show_missed:
            print(f"{kind.upper()}: {q['sql']}")

    for q, r in zip(queries, report):
        known = [d for d in r["diagnostics"] if d["severity"] != "unknown"]
        unknown = [d["message"] for d in r["diagnostics"] if d["severity"] == "unknown"]
        codes = {d["code"] for d in known if not d["message"].startswith("DISTINCT")}
        if unknown:
            wrong.append(("not understood: " + "; ".join(unknown), q))
        try:
            plans = ["\n".join(row[3] for row in db.execute("explain query plan " + q["sql"]))]
        except sqlite3.Error as e:
            wrong.append((f"SQLite rejected the query: {e}", q))
            continue
        # CROSS JOIN fixes the order, so it shows what other plans would do.
        for start in ("t1", "t2", "t3"):
            crossed = re.sub(r"(?<!left )(?<!full )\bjoin\b", "cross join", q["source"])
            for hint in ("", " not indexed"):
                forced = re.sub(rf"\b{start} (r\d)\b", rf"{start} \1{hint}", crossed)
                sql = f"explain query plan select {q['head']} from {forced}{q['tail']} limit 3"
                plans.append("\n".join(row[3] for row in db.execute(sql)))
        if q["group"]:
            keys = ", ".join(q["group"])
            grouped = f"from {q['source']} group by {keys}"
            if "redundant-aggregate" in codes:
                claims["redundant-aggregate"] += 1
                if one(f"select coalesce(max(n), 0) from (select count(*) n {grouped}) z") > 1:
                    wrong.append(("redundant-aggregate, but a group has several rows", q))
            elif "arbitrary-value" not in codes and not re.search(r"\(select distinct|\bwt\d", q["source"]):
                claims["value is determined"] += 1
                values = f"count(distinct {q['extra']}) + max({q['extra']} is null)"
                if one(f"select coalesce(max(n), 0) from (select {values} n {grouped}) z") > 1:
                    wrong.append(("no arbitrary-value, but a group has several values", q))
        inner = q["source"]
        for d in known:
            if d["code"] == "outer-join-nullified":
                name = re.search(r"`(\w+)`", d["message"]).group(1)
                inner = re.sub(rf"left join (\w+ {name} |\(select {name}\.)", r"join \1", inner)
        if inner != q["source"]:
            claims["outer-join-nullified"] += 1
            if one(f"select count(*) from {q['source']}") != one(f"select count(*) from {inner}"):
                wrong.append(("outer-join-nullified, but the row counts differ", q))
        for d in known:
            names = re.findall(r"`(\w+)`", d["message"])
            # An automatic index is built on the spot, by reading everything.
            if d["code"] == "full-scan" and "e" not in names:
                claims["full-scan"] += 1
                if any(all(re.search(rf"SEARCH {n} USING (?!AUTOMATIC)", p) for n in names) for p in plans):
                    look("full-scan, but an index was used", q)
        if q["group"] and one(f"select count(*) from (select 1 {grouped}) z") <= 1:
            continue
        # Sorting only the last terms goes in small batches.
        streams = any(not re.search(r"TEMP B-TREE FOR (ORDER|GROUP) BY|MATERIALIZE", p) for p in plans)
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
    print(f"SQLite {sqlite3.sqlite_version}: {len(queries)} queries, {len(wrong)} wrong")
    print("claims checked:", dict(claims))
    print("not errors, but worth a look:", dict(missed))
    sys.exit(bool(wrong))


if __name__ == "__main__":
    main()
