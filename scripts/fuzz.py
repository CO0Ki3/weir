#!/usr/bin/env python3
"""Checks the analyzer's claims against a real MySQL or MariaDB server using random queries.

A claim that would change a query's result if acted on counts as wrong and fails
the run. Disagreements about whether a LIMIT stops early are only counted, since
the plans tried here are a sample. Suggested indexes are created on MySQL, and have to
show up in a plan without the problem.

usage: scripts/fuzz.py [--database mysql|mariadb] [--container NAME] [--count N] [--seed N]

Needs a running container that accepts root without a password:
  docker run -d --rm --name weir-mysql -e MYSQL_ALLOW_EMPTY_PASSWORD=1 mysql:8.4
  docker run -d --rm --name weir-mariadb -e MARIADB_ALLOW_EMPTY_ROOT_PASSWORD=1 mariadb:11.4

The database `weir_fuzz_SEED` in that container is dropped and recreated, so runs
with different seeds can share a server.
"""
import argparse, collections, json, pathlib, random, re, subprocess, sys, tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCHEMA = """
create table t1 (id int not null, a int not null, b int, s varchar(5), primary key (id), unique key ub (b), key ka (a));
create table t2 (id int not null, t1_id int not null, a int, s varchar(5) not null, primary key (id), unique key uta (t1_id, a), key ks (s));
create table t3 (x int not null, y int not null, v int, primary key (x, y), key kv (v, y desc));
create view vt1 as select d.* from t1 d where d.id < 150;
create view wt1 as select distinct d.* from t1 d;
create view vt2 as select d.* from t2 d where d.id < 150;
create view wt2 as select distinct d.* from t2 d;
create view vt3 as select d.* from t3 d where d.x < 150;
create view wt3 as select distinct d.* from t3 d;
"""
COLUMNS = {"t1": ["id", "a", "b", "s"], "t2": ["id", "t1_id", "a", "s"], "t3": ["x", "y", "v"]}
INDEXES = {"t1": ["PRIMARY", "ub", "ka"], "t2": ["PRIMARY", "uta", "ks"], "t3": ["PRIMARY", "kv"]}


def rows(rng):
    maybe = lambda v: "null" if rng.random() < 0.3 else v
    text = lambda: rng.choice(["'a'", "'A'", "'b'", "'1'", "'01'"])
    out = [f"insert into t1 values ({i},{rng.randrange(6)},{maybe(i)},{maybe(text())});" for i in range(40)]
    out += [f"insert ignore into t2 values ({i},{rng.randrange(20)},{maybe(rng.randrange(6))},{text()});" for i in range(80)]
    out += [f"insert into t3 values ({x},{y},{maybe(rng.randrange(6))});" for x in range(12) for y in range(6)]
    return "\n".join(out + ["analyze table t1, t2, t3;"])


def generate(rng, mariadb):
    rels = [(rng.choice(list(COLUMNS)), f"r{i}") for i in range(rng.choice([1, 2, 2, 3]))]
    column = lambda pool: (lambda r: f"{r[1]}.{rng.choice(COLUMNS[r[0]])}")(rng.choice(pool))

    def condition(pool):
        c, kind = column(pool), rng.random()
        if kind < 0.45:
            return f"{c} = {rng.randrange(6)}"
        if kind < 0.55:
            return f"{c} = 'a'"
        if kind < 0.7:
            return f"{c} is not null"
        if kind < 0.8:
            return f"{c} is null"
        if kind < 0.9:
            return f"({c} = {rng.randrange(6)} or {column(pool)} > 2)"
        return f"{c} in (1, 2, 3)"

    # Some tables hide behind a derived table, merged or not. The one inside is
    # called d0 where the outer query says r0.
    def table(i):
        name, kind = rels[i][0], rng.random()
        if rng.random() < 0.08:
            return f"{rng.choice('vvw')}{name} r{i}"
        inner = f"select d{i}.* from {name} d{i}"
        if kind < 0.1:
            return f"({inner}) r{i}"
        if kind < 0.2:
            return f"({inner} where d{i}.{rng.choice(COLUMNS[name])} = {rng.randrange(6)}) r{i}"
        if kind < 0.25:
            return f"(select distinct d{i}.* from {name} d{i}) r{i}"
        if kind < 0.3:
            return f"({inner} where d{i}.{COLUMNS[name][0]} < 5 union all {inner.replace(f'd{i}', f'e{i}')}) r{i}"
        return f"{name} r{i}"

    source, kinds = table(0), []
    for i in range(1, len(rels)):
        on = [f"{column(rels[i:i+1])} = {column(rels[:i])}" for _ in range(rng.choice([1, 1, 2]))]
        if rng.random() < 0.3:
            on.append(condition(rels[: i + 1]))
        if rng.random() < 0.15:
            on.append(f"{column(rels[i:i+1])} = (select max(q.id) from t2 q where q.t1_id = {column(rels[:i])})")
        kinds.append(rng.choice(["join", "left join"]))
        shared = sorted(set(COLUMNS[rels[i][0]]) & set(COLUMNS[rels[i - 1][0]]))
        if i == 1 and shared and rng.random() < 0.15:
            source += f" {kinds[-1]} {table(i)} using ({rng.choice(shared)})"
            continue
        source += f" {kinds[-1]} {table(i)} on {' and '.join(on)}"
    where = [condition(rels) for _ in range(rng.choice([0, 1, 1, 2]))]
    if rng.random() < 0.1:
        where.append(f"{rng.choice(['', '', 'not '])}exists (select 1 from t2 e where e.t1_id = {column(rels)} and e.id = {rng.randrange(6)})")
    if where:
        source += " where " + " and ".join(where)
    group = sorted({column(rels) for _ in range(rng.choice([0, 1, 1, 2]))})
    order = [f"{column(rels)}{rng.choice(['', ' desc'])}" for _ in range(rng.choice([0, 1, 1, 2]))]
    extra = column(rels)
    # A window function, sometimes in the order the query asks for anyway.
    def window():
        part = f"partition by {column(rels)}" if rng.random() < 0.5 else ""
        keys = order[:1] if order and rng.random() < 0.4 else [f"{column(rels)}{rng.choice(['', ' desc'])}" for _ in range(rng.choice([0, 1, 1, 2]))]
        by = f"order by {', '.join(dict.fromkeys(keys))}" if keys else ""
        # MariaDB wants an order to rank by.
        func = rng.choice(["row_number()", "rank()" if keys else "row_number()", "count(*)", "sum(%s)" % column(rels)])
        return f"{func} over ({part} {by})"

    windows = []
    if not group and rng.random() < 0.3:
        windows = [window() for _ in range(rng.choice([1, 1, 2]))]
    head = ", ".join(group + [extra, "count(*)"]) if group else extra
    if windows:
        head = ", ".join([extra] + windows)
    elif not group and rng.random() < 0.2:
        # MySQL wants the sort keys of a DISTINCT query among its columns.
        head = "distinct " + ", ".join([extra] + [o.split()[0] for o in order])
    # MariaDB does not take both ROLLUP and ORDER BY.
    totals = " with rollup" if group and rng.random() < 0.15 and not (mariadb and order) else ""
    tail = (f" group by {', '.join(group)}{totals}" if group else "") + (f" order by {', '.join(order)}" if order else "")
    return dict(source=source, group=group, extra=extra, order=order, rels=rels,
                sql=f"select {head} from {source}{tail} limit 3", head=head, tail=tail)


def mysql(container, sql, database=""):
    client = "mariadb" if "mariadb" in container else "mysql"
    command = ["docker", "exec", "-i", container, client, "-N", "--raw", "--force"]
    done = subprocess.run(command + ([database] if database else []), input=sql, text=True, capture_output=True)
    return done.stdout, done.stderr


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--database", choices=["mysql", "mariadb"], default="mysql")
    parser.add_argument("--container", help="defaults to weir-DATABASE; the name has to contain mariadb for MariaDB")
    parser.add_argument("--count", type=int, default=1000)
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--show-missed", action="store_true")
    args = parser.parse_args()
    args.container = args.container or f"weir-{args.database}"
    mariadb = args.database == "mariadb"
    rng = random.Random(args.seed)
    database = f"weir_fuzz_{args.seed}"
    queries = [generate(rng, mariadb) for _ in range(args.count)]

    subprocess.run(["cargo", "build", "--quiet"], cwd=ROOT, check=True)
    with tempfile.TemporaryDirectory() as tmp:
        tmp = pathlib.Path(tmp)
        (tmp / "schema.sql").write_text(SCHEMA)
        (tmp / "queries.sql").write_text(";\n".join(q["sql"] for q in queries))
        report = json.loads(subprocess.run(
            [ROOT / "target/debug/weir", "check", "--database", args.database, "--schema", tmp / "schema.sql", "--json", tmp / "queries.sql"],
            check=True, capture_output=True, text=True).stdout)
    assert len(report) == len(queries)

    out, err = mysql(args.container, f"drop database if exists {database}; create database {database};")
    out, err = mysql(args.container, SCHEMA + rows(rng), database)
    if "ERROR" in err:
        sys.exit(err)

    batch = ["set sql_mode = '';"]
    for i, (q, r) in enumerate(zip(queries, report)):
        # A DISTINCT inside a derived table can be redundant too. That is not about this GROUP BY.
        q["codes"] = {d["code"] for d in r["diagnostics"]
                      if d["severity"] != "unknown" and not d["message"].startswith("DISTINCT")}
        # The keys of a derived table that is not merged are not worked out, so nothing is claimed.
        q["opaque"] = "distinct" in q["source"] or re.search(r"\bwt\d", q["source"]) or "union" in q["source"]
        q["unknown"] = [d["message"] for d in r["diagnostics"] if d["severity"] == "unknown"]
        ask = lambda tag, sql: batch.append(f"select '#{i} {tag}'; {sql};")
        if q["group"]:
            keys = ", ".join(q["group"])
            ask("size", f"select coalesce(max(n), 0) from (select count(*) n from {q['source']} group by {keys}) z")
            ask("values", f"select coalesce(max(n), 0) from (select count(distinct {q['extra']}) + max({q['extra']} is null) n from {q['source']} group by {keys}) z")
            ask("groups", f"select count(*) from (select 1 from {q['source']} group by {keys}) z")
        scans = [re.findall(r"`(\w+)`", d["message"]) for d in r["diagnostics"] if d["code"] == "full-scan"]
        q["scans"] = [names for names in scans if not {n[0] for n in names} & {"q", "d", "e"}]
        inner = q["source"]
        for d in r["diagnostics"]:
            if d["code"] == "outer-join-nullified":
                found = re.search(r"`(\w+)`", d["message"])
                name = found.group(1)
                if name[0] == "d":  # merged: the table inside the derived one
                    inner = re.sub(rf"left join (\(select {name}\.)", r"join \1", inner)
                inner = re.sub(rf"left join (\w+ {name} )", r"join \1", inner)
        if inner != q["source"]:
            ask("outer", f"select count(*) from {q['source']}")
            ask("inner", f"select count(*) from {inner}")
        if mariadb:
            # Without hints for a join order: read the tables as written, and
            # force one index at a time.
            ask("plan", f"explain select {q['head']} from {q['source']}{q['tail']} limit 3")
            for table, name in q["rels"]:
                for index in INDEXES[table]:
                    forced = re.sub(rf"\b{table} {name}\b", rf"{table} {name} force index ({index})", q["source"])
                    for start in ("select", "select straight_join"):
                        ask("plan", f"explain {start} {q['head']} from {forced}{q['tail']} limit 3")
            continue
        for table, name in q["rels"]:
            for index in INDEXES[table]:
                ask("plan", f"explain format=tree select /*+ JOIN_PREFIX({name}) INDEX({name} {index}) */ {q['head']} from {q['source']}{q['tail']} limit 3")
        # All that are suggested for this query, as one can depend on another.
        q["advice"] = [d for d in r["diagnostics"] if "suggestion" in d]
        advice = {(d["suggestion"]["table"], ", ".join(d["suggestion"]["columns"])) for d in q["advice"]}
        advice = [(f"advice{n}", *a) for n, a in enumerate(sorted(advice))]
        batch += [f"create index {index} on {table} ({columns});" for index, table, columns in advice]
        for index, table, _ in advice:
            for name in [name for t, name in q["rels"] if t == table]:
                for first in [name for _, name in q["rels"]]:
                    ask("advised", f"explain format=tree select /*+ JOIN_PREFIX({first}) INDEX({name} {index}) */ {q['head']} from {q['source']}{q['tail']} limit 3")
        batch += [f"drop index {index} on {table};" for index, table, _ in advice]
    out, err = mysql(args.container, "\n".join(batch), database)

    answers = [collections.defaultdict(list) for _ in queries]
    for part in re.split(r"^#", out, flags=re.M)[1:]:
        head, _, body = part.partition("\n")
        number, tag = head.split(" ")
        answers[int(number)][tag].append(body.strip())

    wrong, missed, claims = [], collections.Counter(), collections.Counter()
    for q, a in zip(queries, answers):
        codes = q["codes"]
        if q["unknown"]:
            wrong.append(("not understood: " + "; ".join(q["unknown"]), q))
        if not a["plan"] or not all(a["plan"]):
            wrong.append(("MySQL rejected the query", q))
            continue
        narrowed = lambda plan, name: re.search(
            rf"\t{name}\t(ref|eq_ref|range|const|ref_or_null|index_merge)\t" if mariadb
            else rf"(lookup|range scan) on {name} using", plan)
        for names in q["scans"]:
            claims["full-scan"] += 1
            if any(all(narrowed(plan, n) for n in names) for plan in a["plan"]):
                missed["full-scan, but MySQL used an index"] += 1
                if args.show_missed:
                    print("SCAN", names, q["sql"])
        for d in q.get("advice", []):
            # Hints do not reach into derived tables, whose aliases start with another letter.
            names = re.findall(r"`(\w+)`", d["message"])
            if not a["advised"] or q["opaque"] or re.search(r"\(select d|\bvt\d", q["source"]):
                continue
            # Nothing is read at all, so no index is either.
            if any("Zero rows" in plan or "Rows fetched before" in plan for plan in a["advised"]):
                continue
            if d["code"] == "full-scan":
                claims["suggestion for full-scan"] += 1
                works = any(narrowed(plan, n) or "index merge" in plan for plan in a["advised"] for n in names)
            elif d["code"] == "limit-not-bounding":
                claims["suggestion for limit"] += 1
                works = any("Limit table size" in plan or not re.search(r"Sort|temporary|Materialize", plan) for plan in a["advised"])
            else:
                continue
            if not works:
                missed[f"suggestion for {d['code']} not used"] += 1
                if args.show_missed:
                    print("ADVICE", d["code"], d["suggestion"], q["sql"], a["advised"][0], sep="\n  ")
        if q["group"]:
            single = int(a["size"][0]) <= 1
            if "redundant-aggregate" in codes:
                claims["redundant-aggregate"] += 1
                if not single:
                    wrong.append(("redundant-aggregate, but a group has several rows", q))
            elif "arbitrary-value" not in codes and not q["opaque"]:
                claims["value is determined"] += 1
                if int(a["values"][0]) > 1:
                    wrong.append(("no arbitrary-value, but a group has several values", q))
        if a["outer"]:
            claims["outer-join-nullified"] += 1
            if a["outer"] != a["inner"]:
                wrong.append(("outer-join-nullified, but the row counts differ", q))
        # "Limit table size" means that removing duplicates stops early. MariaDB
        # does not show it, so a temporary table for DISTINCT is left out.
        if mariadb and q["head"].startswith("distinct"):
            continue
        streams = any("Limit table size" in plan
                      or not re.search(r"Sort|temporary|Materialize|filesort|DERIVED", plan, re.I)
                      for plan in a["plan"])
        # An empty or one-row input needs no sort whatever the indexes are.
        trivial = any(re.search(r"Zero rows|Rows fetched before execution|Impossible|no matching row|\tconst\t|\tsystem\t", plan) for plan in a["plan"])
        if q["group"] and int(a["groups"][0]) <= 1:
            continue  # One group needs no sort, yet still reads every row.
        if "limit-not-bounding" in codes:
            claims["limit-not-bounding"] += 1
            if streams and not trivial:
                missed["warned, but MySQL found a streaming plan"] += 1
                if args.show_missed:
                    print("STRICT", q["sql"])
        elif not streams:
            missed["no warning, but every tried plan sorts"] += 1
            if args.show_missed:
                print("MISSED", q["sql"])
        else:
            claims["limit can stop early"] += 1

    for reason, q in wrong[:15]:
        print(f"WRONG {reason}\n  {q['sql']}")
    print(f"{len(queries)} queries, {len(wrong)} wrong")
    print("claims checked:", dict(claims))
    print("not errors, but worth a look:", dict(missed))
    sys.exit(bool(wrong))


if __name__ == "__main__":
    main()
