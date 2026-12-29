#!/usr/bin/env python3
"""Compares what `weir migration` says about random changes to tables with what a
real server does.

MySQL and MariaDB are asked for the gentlest ALGORITHM and LOCK that they accept.
PostgreSQL runs each change in a transaction, and then shows the locks it holds and
whether it has read or rewritten the table. Oracle runs it on a small and on a large
table: a trigger shows the lock right before the end, and the blocks that were read
and the redo tell whether the work depends on the number of rows. SQL Server does the
same with the locks of an open transaction, its pages and its log.

usage: scripts/fuzz_migration.py --database mysql|mariadb|postgresql|oracle|sqlserver [--container NAME] [--count N] [--seed N]

Needs a running container, as for `fuzz.py`, `fuzz_postgres.py`, `fuzz_oracle.py`
and `fuzz_sqlserver.py`.
The database, schema or user `weir_migration` in it is dropped and recreated.
"""
import argparse, collections, json, pathlib, random, re, subprocess, sys, tempfile

parser = argparse.ArgumentParser()
parser.add_argument("--database", choices=["mysql", "mariadb", "postgresql", "oracle", "sqlserver"], default="mysql")
parser.add_argument("--container")
parser.add_argument("--count", type=int, default=600)
parser.add_argument("--seed", type=int, default=random.randrange(10**6))
parser.add_argument("--shown", type=int, default=8)
args = parser.parse_args()
DATABASE = args.database
CONTAINER = args.container or {"mysql": "weir-mysql", "mariadb": "weir-mariadb", "postgresql": "weir-pg", "oracle": "weir-oracle", "sqlserver": "weir-mssql"}[DATABASE]
ROOT = pathlib.Path(__file__).resolve().parent.parent
WEIR = ROOT / "target/debug/weir"
POSTGRES = DATABASE == "postgresql"
ORACLE = DATABASE == "oracle"
SQLSERVER = DATABASE == "sqlserver"
rng = random.Random(args.seed)
FREE, REBUILDS, READ_ONLY, CLOSED, FAILS = range(5)
LEVELS = {"rebuilds-table": REBUILDS, "blocks-writes": READ_ONLY, "blocks-table": CLOSED}
if ORACLE or SQLSERVER:
    LEVELS["fails-on-rows"] = FAILS


def docker(command, text):
    done = subprocess.run(["docker", "exec", "-i", CONTAINER, *command], input=text, capture_output=True, text=True)
    return done.stdout, done.stderr


# ---- MySQL and MariaDB ----

SETS = ["utf8mb4", "utf8mb4", "utf8mb3", "latin1"]
COLLATIONS = {
    "utf8mb4": ["utf8mb4_bin", "utf8mb4_unicode_ci", "utf8mb4_general_ci"],
    "utf8mb3": ["utf8mb3_bin", "utf8mb3_general_ci"],
    "latin1": ["latin1_bin", "latin1_swedish_ci"],
}


def mysql_type():
    kind = rng.randrange(12)
    if kind < 5:
        text = f"varchar({rng.choice([10, 20, 60, 63, 64, 80, 85, 86, 200, 255, 256, 300])})"
        if rng.random() < 0.4:
            charset = rng.choice(SETS)
            text += f" character set {charset}"
            if rng.random() < 0.5:
                text += f" collate {rng.choice(COLLATIONS[charset])}"
        elif rng.random() < 0.3:
            text += f" collate {rng.choice(COLLATIONS['utf8mb4'])}"
        return text
    members = ["'a'", "'b'", "'c'", "'d'", "'e'", "'f'", "'g'", "'h'", "'i'", "'j'"]
    return rng.choice([
        "int", "int", "bigint", "int unsigned", "int(11)", "tinyint(1)", "smallint", "char(5)", "char(6)", "text",
        "longtext", "decimal(10,2)", "decimal(12,2)", "datetime", "datetime(6)", "timestamp null", "date",
        "double", "float", "json", "varbinary(20)", "varbinary(255)", "varbinary(256)", "blob", "boolean",
        f"enum({','.join(members[:rng.randint(1, 4)])})", f"set({','.join(members[:rng.randint(1, 10)])})",
    ])


def mysql_definition(old=None):
    text = old[0] if old and rng.random() < 0.5 else mysql_type()
    # Some of these need no copy, which Weir does not know.
    if old and old[0].startswith("varchar") and text.startswith("varbinary"):
        text = old[0]
    # Often only a little longer
    size = re.match(r"varchar\((\d+)\)(.*)", text)
    if old and size and rng.random() < 0.5:
        text = f"varchar({int(size[1]) + rng.choice([-1, 1, 5, 40])}){size[2]}"
    required = old[1] if old and rng.random() < 0.6 else rng.random() < 0.3
    null = " not null" if required else " null" if "timestamp" in text and " null" not in text else ""
    simple = re.match(r"(int|bigint|smallint|varchar|char)", text)
    default = ""
    if simple and rng.random() < 0.3:
        default = " default 'x'" if "char" in text else " default 1"
    return (text, required), f"{text.replace(' null', '')}{null}{default}"


def mysql_table(name):
    columns, lines = {}, ["id int not null"]
    for c in "abcd":
        columns[c], text = mysql_definition()
        lines.append(f"{c} {text}")
    lines.append("num int")
    lines.append("up int")
    lines.append("primary key (id)")
    plain = [c for c, (t, _) in columns.items() if not re.search("text|blob|json", t)]
    indexed = rng.sample(plain, min(len(plain), rng.randint(0, 2)))
    lines += [f"key k_{c} ({c})" for c in indexed]
    if indexed and rng.random() < 0.3:
        lines.append(f"unique key k_two (num, {indexed[0]})")
    lines.append("key k_up (up)")
    charset = rng.choice(["utf8mb4", "utf8mb4", "latin1", "utf8mb3"])
    return columns, indexed, f"create table {name} ({', '.join(lines)}) engine=innodb default charset={charset};"


def mysql_change(columns, indexed):
    c = rng.choice(list(columns))
    kind = rng.randrange(30)
    if kind < 11:
        _, text = mysql_definition(columns[c])
        place = rng.choice([""] * 6 + [" first", " after id"])
        return f"modify {c} {text}{place}" if kind < 8 else f"change column {c} {c}2 {text}"
    options = [
        f"add column x {mysql_definition()[1]}",
        f"add column x {mysql_definition()[1]} {rng.choice(['first', 'after id'])}",
        "add column (x int, y varchar(20) not null)",
        "add column x int generated always as (num + 1) stored",
        "add column x int as (num + 1) virtual",
        "add column x int unique",
        "add column x int check (x > 0)",
        "add column x int not null auto_increment unique",
        "add column x int references p (id)",
        f"drop column {c}",
        f"rename column {c} to x",
        "add index i_x (num)",
        "add unique index (num, id)",
        "add constraint i_x unique key (num)",
        "add index i_x (num, up desc)",
        "drop primary key",
        "drop primary key, add primary key (id, num)",
        "drop index k_up",
        "add constraint f_x_N foreign key (num) references p (id)",
        "add foreign key (up) references p (id) on delete cascade",
        "add constraint c_x_N check (num > 0)",
        "add check (num is not null or up > 1)",
        "engine=innodb", "force", "row_format=dynamic", "comment='x'", "auto_increment=5", "order by num",
        f"convert to character set {rng.choice(SETS)}",
        "convert to character set utf8mb4 collate utf8mb4_bin",
        "default character set latin1",
        "alter column num set default 5", "alter column num drop default",
        "modify id int not null auto_increment", "modify num int not null default 3",
        "modify num int comment 'hello'", "rename to other_N",
    ]
    return rng.choice(options)


def mysql_truth(tables, changes):
    maria = DATABASE == "mariadb"
    ways = [("INSTANT", None, FREE)] + [("NOCOPY", "NONE", FREE)] * maria
    ways += [("INPLACE", "NONE", FREE), ("INPLACE", "SHARED", READ_ONLY), ("COPY", "NONE", REBUILDS), ("COPY", "SHARED", READ_ONLY)]
    view = "innodb_sys_tables" if maria else "innodb_tables"
    lines = ["drop database if exists weir_migration;", "create database weir_migration;", "use weir_migration;",
             "create table p (id int primary key);"] + tables
    places = {}
    for i, change in enumerate(changes):
        number = f"select concat('id {i} ', coalesce(max(table_id), 0)) from information_schema.{view} where name = 'weir_migration/c{i}';"
        lines.append(number)
        for w, (algorithm, lock, _) in enumerate(ways):
            lines.append(f"alter table c{i} algorithm={algorithm}{f', lock={lock}' if lock else ''}, {change};")
            places[len(lines)] = (i, w)
            lines.append(number)
    command = [DATABASE, "-uroot", "-N", "-f"]
    # Only the tables, before anything changes
    _, errors = docker(command, "\n".join(lines[:4 + len(tables)]) + "\n")
    assert not errors, errors
    dump, _ = docker(["mariadb-dump" if maria else "mysqldump", "-uroot", "--no-data", "weir_migration"], "")
    out, errors = docker(command, "\n".join(lines) + "\n")
    failed = {places[int(n)]: e for n, e in re.findall(r"ERROR \d+ \(\w+\) at line (\d+): (.*)", errors) if int(n) in places}
    ids = collections.defaultdict(list)
    for i, number in re.findall(r"^id (\d+) (\d+)$", out, re.M):
        ids[int(i)].append(number)
    found = {}
    for i, change in enumerate(changes):
        for w, (algorithm, lock, level) in enumerate(ways):
            if (i, w) in failed:
                continue
            new = ids[i][w] != ids[i][w + 1] and not change.startswith("rename to")
            # A new list of columns gets a new number, too, but nothing is copied.
            found[i] = (max(level, REBUILDS) if new and algorithm != "INSTANT" else level, f"{algorithm} {lock}")
            break
    return dump, found


# ---- PostgreSQL ----


def postgres_type():
    return rng.choice([
        "int", "int", "bigint", "smallint", "varchar(20)", "varchar(40)", "varchar(10)", "varchar", "text", "text",
        "char(5)", "char(8)", "numeric(10,2)", "numeric(12,2)", "numeric(12,3)", "numeric", "decimal(8,2)",
        "timestamp", "timestamptz", "timestamp(3)", "timestamp(6)", "date", "boolean", "double precision", "real",
        "uuid", "jsonb", "int[]", "varchar(20) collate \"C\"", "text collate \"C\"", "time", "interval",
    ])


def postgres_table(name):
    columns, lines = {}, ["id bigint generated always as identity primary key"]
    for c in "abcd":
        columns[c] = postgres_type()
        required = rng.random() < 0.3
        proven = not required and rng.random() < 0.2
        check = f" constraint {name}_{c}_set check ({c} is not null)" * proven
        lines.append(f"{c} {columns[c]}{' not null' * required}{check}")
    lines += ["num int", "up int", f"constraint {name}_later check (num is not null)" if rng.random() < 0.2 else "extra int"]
    plain = [c for c, t in columns.items() if t != "jsonb"]
    indexed = rng.sample(plain, rng.randint(0, 2))
    out = [f"create table {name} ({', '.join(lines)});"]
    out += [f"create index {name}_{c} on {name} ({c});" for c in indexed]
    out.append(f"create unique index {name}_whole on {name} (num, id);")
    return columns, indexed, " ".join(out)


def postgres_change(name, columns):
    c = rng.choice(list(columns))
    kind = rng.randrange(20)
    if kind < 8:
        new = postgres_type()
        old = columns[c]
        size = re.match(r"varchar\((\d+)\)", old)
        if size and rng.random() < 0.5:
            new = f"varchar({int(size[1]) + rng.choice([-1, 1, 30])})"
        bare = new.split(" collate")[0]
        using = rng.choice(["", "", f" using {c}::text::{bare}", f" using {c}::{bare}", f" using cast({c} as {bare})"])
        return f"alter table {name} alter column {c} {rng.choice(['type', 'set data type'])} {new}{using}"
    defaults = ["1", "now()", "random()", "'x'", "null", "gen_random_uuid()", "clock_timestamp()", "current_date", "'{}'", "now() + interval '1 day'", "upper('a')", "nextval('seq')"]
    default = rng.choice(defaults)
    kinds = {"1": "int", "random()": "float8", "gen_random_uuid()": "uuid", "current_date": "date", "'{}'": "jsonb", "nextval('seq')": "bigint"}
    kind = kinds.get(default, "timestamptz" if "(" in default and "upper" not in default else "text")
    new = f"x {kind} default {default}"
    return rng.choice([
        f"alter table {name} add column {new}",
        f"alter table {name} add {new}{' not null' * (default != 'null')}",
        f"alter table {name} add column x {postgres_type()}",
        f"alter table {name} add column x {rng.choice(['serial', 'bigserial', 'int generated always as identity', 'int generated always as (num * 2) stored'])}",
        f"alter table {name} add column x int unique",
        f"alter table {name} add column x int check (x > 0)",
        f"alter table {name} add column x int references p (id)",
        f"alter table {name} add column x int default 1 references p (id)",
        f"alter table {name} drop column {c}",
        f"alter table {name} alter column {c} set not null",
        f"alter table {name} alter column {c} set not null, alter column num set not null",
        f"alter table {name} alter column {c} drop not null",
        f"alter table {name} alter column num set default 4",
        f"alter table {name} add constraint x check (num > 0){rng.choice(['', ' not valid'])}",
        f"alter table {name} add check (num is not null)",
        f"alter table {name} add constraint x foreign key (num) references p (id){rng.choice(['', ' not valid'])}",
        f"alter table {name} add constraint x unique (num)",
        f"alter table {name} add unique (num, id)",
        f"alter table {name} add constraint x unique using index {name}_whole",
        f"alter table {name} drop constraint {name}_pkey",
        f"alter table {name} rename column {c} to x",
        f"alter table {name} set unlogged",
        f"alter table {name} set (fillfactor = 70)",
        f"create index on {name} ({c})",
        f"create {rng.choice(['', 'unique '])}index x on {name} (num, id)",
        f"create index x on {name} using brin (id) where num > 1",
        f"drop index {name}_whole",
        f"reindex table {name}",
        f"reindex index {name}_whole",
        f"cluster {name} using {name}_whole",
    ])


def postgres_truth(tables, changes):
    lines = ["drop schema if exists weir_migration cascade; create schema weir_migration; set search_path = weir_migration;",
             "create sequence seq; create table p (id int primary key, num int); insert into p select g, g from generate_series(1, 9) g;"]
    lines += tables
    lines += [f"insert into c{i} (num, up) select g, g from generate_series(1, 9) g;" for i in range(len(tables))]
    command = ["psql", "-U", "postgres", "-qAt", "-f", "-"]
    docker(command, "\n".join(lines) + "\n")
    dump, _ = docker(["pg_dump", "-U", "postgres", "--schema-only", "-n", "weir_migration", "postgres"], "")
    # In UTC, a change between the types with and without a time zone is quick.
    lines = ["set search_path = weir_migration; set timezone = 'Asia/Seoul';"]
    for i, change in enumerate(changes):
        lines.append(f"create temp table was{i} as select oid, relfilenode from pg_class where oid = 'c{i}'::regclass;")
        lines.append(f"begin; {change};")
        lines.append(f"""select 'is {i} ' || coalesce(string_agg(l.mode, ' '), '') || ' '
          || (select case when c.relfilenode <> w.relfilenode then 'work' else '' end from pg_class c join was{i} w using (oid)) || ' '
          || (select case when pg_stat_get_xact_numscans(oid) > 0 then 'work' else '' end from was{i})
          from pg_locks l where l.pid = pg_backend_pid() and l.relation = (select oid from was{i});""".replace("\n", " "))
        lines.append("rollback;")
    out, errors = docker(command, "\n".join(lines) + "\n")
    found = {}
    for i, text in re.findall(r"^is (\d+) (.*)$", out, re.M):
        level = FREE
        if "work" in text and "AccessExclusiveLock" in text:
            level = CLOSED
        elif "work" in text and re.search(r"\b(ShareLock|ShareRowExclusiveLock)\b", text):
            level = READ_ONLY
        found[int(i)] = (level, text)
    return dump, found


# ---- Oracle ----


def oracle_type():
    return rng.choice([
        "number", "number(10)", "number(12)", "number(10,2)", "number(12,2)", "number(38)", "integer", "float",
        "varchar2(100)", "varchar2(150)", "varchar2(80)", "varchar2(100 char)", "char(8)", "char(10)", "nvarchar2(60)", "nvarchar2(90)",
        "date", "date", "timestamp", "timestamp(3)", "timestamp with time zone", "float(60)", "number(12)", "raw(20)", "nchar(8)", "raw(16)", "clob", "binary_double",
    ])


def oracle_value(kind):
    base = re.match(r"[a-z0-9_]+", kind)[0]
    return {"number": "mod(level, 90)", "integer": "level", "float": "level", "varchar2": "rpad(level, 70, 'x')", "nvarchar2": "rpad(level, 50, 'x')", "nchar": "'a'",
            "char": "'a'", "date": "sysdate", "timestamp": "systimestamp", "raw": "sys_guid()", "clob": "'a'", "binary_double": "level"}[base]


def oracle_table(name, rows):
    """The same table for each number of rows."""
    columns, lines = {}, [f"id number(18) constraint {name}_pk primary key"]
    for c in "abcd":
        columns[c] = (oracle_type(), rng.random() < 0.3)
        lines.append(f"{c} {columns[c][0]}{' not null' * columns[c][1]}")
    lines += ["num number(9)", "up number(9)", "pad varchar2(700)"]
    plain = [c for c, (t, _) in columns.items() if t not in ("clob",)]
    indexed = rng.sample(plain, rng.randint(0, 2))
    index = [f"create index {name}_{c} on {name} ({c});" for c in indexed] + [f"create index {name}_up on {name} (up);"]
    values = ", ".join(oracle_value(columns[c][0]) for c in "abcd")
    fill = f"insert into {name} select level, {values}, level, level, rpad('x', 700, 'x') from dual connect by level <= {rows};"
    return columns, [f"create table {name} ({', '.join(lines)});"] + index + [f"alter table {name} add constraint {name}_ck check (num > 0) novalidate;"], fill


def oracle_change(name, columns):
    c = rng.choice(list(columns))
    kind = rng.randrange(20)
    if kind < 7:
        new = oracle_type()
        size = re.match(r"(varchar2|nvarchar2|number)\((\d+)\)", columns[c][0])
        if size and rng.random() < 0.5:
            new = f"{size[1]}({max(1, int(size[2]) + rng.choice([-2, 1, 10]))})"
        return f"alter table {name} modify {rng.choice(['%s', '(%s)']) % f'{c} {new}'}"
    default = rng.choice(["number default 1", "number default 0 not null", "varchar2(20) default 'x'", "date default sysdate", "timestamp default systimestamp not null",
                          "varchar2(32) default sys_guid()", "raw(16) default sys_guid() not null", "clob default 'a'", "varchar2(128) default user", "number default sq.nextval",
                          "number default on null 5", "date default date '2025-01-01'", "varchar2(20) default upper('a')", "number default 1 + 1", "clob", "number default null",
                          "varchar2(20) default to_char(sysdate, 'YYYY')", "number default uid", "varchar2(64) default sys_context('userenv', 'sid')", "date default trunc(sysdate)"])
    return rng.choice([
        f"alter table {name} add x {default}", f"alter table {name} add x {default}", f"alter table {name} add (x {default})",
        f"alter table {name} add x {default}", f"alter table {name} add (x {oracle_type()}, y number default 3)",
        f"alter table {name} add x {oracle_type()}{rng.choice(['', '', ' not null'])}",
        f"alter table {name} add x number generated always as (num * 2)", f"alter table {name} add x number generated by default as identity",
        f"alter table {name} add x number unique", f"alter table {name} add x number check (x > 0)", f"alter table {name} add x number default 1 check (x > 0)",
        f"alter table {name} add x number references p (id)", f"alter table {name} add x number default 1 constraint x_{name} references p (id)",
        f"alter table {name} modify {c} not null", f"alter table {name} modify ({c} not null, num not null)", f"alter table {name} modify num not null",
        f"alter table {name} modify {c} not null novalidate", f"alter table {name} modify num constraint x_{name} not null enable novalidate",
        f"alter table {name} modify {c} null", f"alter table {name} modify num default 4", f"alter table {name} modify num number(10) default 4 not null",
        f"alter table {name} modify num check (num > 0)", f"alter table {name} modify {c} invisible",
        f"alter table {name} drop column {c}", f"alter table {name} drop ({c}, num)", f"alter table {name} set unused column {c}", f"alter table {name} set unused ({c}, up) online",
        f"alter table {name} rename column {c} to x", f"alter table {name} drop primary key", f"alter table {name} drop constraint {name}_ck",
        f"alter table {name} drop unused columns",
        f"alter table {name} add constraint x_{name} check (num > 0){rng.choice(['', ' novalidate', ' enable novalidate', ' disable', ' enable'])}",
        f"alter table {name} add check (num is not null)", f"alter table {name} add constraint x_{name} unique ({rng.choice(['num', 'num, id'])}){rng.choice(['', '', ' novalidate', ' disable'])}",
        f"alter table {name} add unique (num)",
        f"alter table {name} add constraint x_{name} foreign key (num) references p (id){rng.choice(['', '', ' on delete cascade', ' novalidate', ' disable'])}",
        f"alter table {name} modify constraint {name}_ck validate", f"alter table {name} enable validate constraint {name}_ck", f"alter table {name} disable constraint {name}_ck",
        f"alter table {name} move", f"alter table {name} move online", f"alter table {name} compress", f"alter table {name} rename to {name}_new", f"rename {name} to {name}_new",
        f"alter table {name} add x number modify num number(11)", f"alter table {name} add y date add constraint x_{name} check (num > 0)",
        f"create index x_{name} on {name} ({rng.choice([c, 'num', 'num, id desc'])})", f"create {rng.choice(['unique ', 'bitmap '])}index x_{name} on {name} (num)",
        f"create index x_{name} on {name} (num) {rng.choice(['online', 'online parallel 2', 'invisible', 'unusable', 'compress'])}",
        f"alter index {name}_up rebuild{rng.choice(['', ' online'])}", f"alter index {name}_up rename to x_{name}", f"alter index {name}_up {rng.choice(['invisible', 'unusable', 'coalesce'])}",
        f"drop index {name}_up{rng.choice(['', ' online'])}", f"comment on column {name}.num is 'x'",
    ])


def sqlplus(text, user="weir_migration/weir"):
    login = ["sys/weir@//localhost/FREEPDB1", "as", "sysdba"] if user == "sys" else [f"{user}@//localhost/FREEPDB1"]
    settings = "set feedback off heading off pagesize 0 linesize 4000 trimspool on define off serveroutput on size unlimited sqlblanklines on\n"
    return docker(["sqlplus", "-s", *login], f"{settings}{text}\nexit\n")[0]


def oracle_truth(tables, changes):
    rights = ["create session", "create table", "create sequence", "create trigger", "create procedure", "select on v_$lock", "select on v_$mystat", "select on v_$statname"]
    sqlplus("\n".join(["drop user weir_migration cascade;", "create user weir_migration identified by weir quota unlimited on users;"]
                      + [f"grant {r} to weir_migration;" for r in rights]), "sys")
    lines = ["create sequence sq cache 1000;", "create table p (id number primary key);", "insert into p select level from dual connect by level <= 9000;"]
    for definition, _ in tables:
        lines += definition
    sqlplus("\n".join(lines))
    dump = sqlplus((ROOT / "scripts/oracle-schema.sql").read_text())
    # The small tables come first, named s1 instead of c1.
    small = lambda text: re.sub(r"\bc(\d+)", r"s\1", re.sub(r"_c(\d+)\b", r"_s\1", text))
    lines = []
    for definition, fill in tables:
        lines += [small(d) for d in definition] + [small(re.sub(r"<= \d+", "<= 9", fill)), fill, "commit;"]
    lines.append("""create or replace function st return varchar2 is r varchar2(200); begin
  select listagg(m.value, ' ') within group (order by n.name) into r from v$mystat m join v$statname n on n.statistic# = m.statistic#
  where n.name in ('session logical reads', 'redo size'); return r; end;
/
create or replace trigger seen after ddl on schema declare r number; begin
  r := 0;
  for l in (select id1, lmode from v$lock where type = 'TM' and sid = sys_context('userenv', 'sid')) loop
    -- Not the journal that an ONLINE change keeps
    for o in (select 1 from user_objects where object_id = l.id1 and object_name not like 'SYS%') loop r := greatest(r, l.lmode); end loop;
  end loop;
  dbms_output.put_line('lock ' || r); end;
/
exec dbms_stats.gather_schema_stats(user)""")
    sqlplus("\n".join(lines))
    # The first statement of each kind reads a lot of the dictionary.
    lines = ["create table warm (id number, a number, b varchar2(9));", "insert into warm values (1, 1, 'a');", "commit;"]
    for n in range(3):
        lines += [f"alter table warm {c};" for c in [
            f"add x{n} number default 1 check (x{n} > 0)", f"add y{n} number default 1 references p (id)", f"add constraint wc{n} check (a > -{n})",
            f"add z{n} raw(16) default sys_guid()", f"add u{n} number unique", f"modify a number({12 + n})", f"modify b varchar2({12 + n}) not null novalidate",
            f"modify a check (a > -{n + 9})", f"drop column x{n}", f"set unused column z{n}", "drop unused columns", "move", f"add i{n} number generated always as identity", f"drop column i{n}"]]
        lines += [f"create index wi{n} on warm (a, {n});", f"alter index wi{n} rebuild;"]
    for i, change in enumerate(changes):
        for kind, text in [("s", small(change)), ("c", change)]:
            if "drop unused" in text:
                lines.append(f"alter table {kind}{i} set unused column pad;")
            lines += [f"select 'from {kind}{i} ' || st from dual;", f"{text};", f"select 'to {kind}{i} ' || st from dual;"]
    out = sqlplus("\n".join(lines))
    work = {}
    for name, a, text, b in re.findall(r"^from (\w+) (\d+ \d+)\n(.*?)^to \1 (\d+ \d+)", out, re.M | re.S):
        (r0, l0), (r1, l1) = map(int, a.split()), map(int, b.split())
        locks = [int(n) for n in re.findall(r"^lock (\d+)", text, re.M)]
        work[name] = (r1 - r0, l1 - l0, max(locks, default=0), re.search(r"ORA-\d+", text))
    found = {}
    for i, change in enumerate(changes):
        if f"s{i}" not in work or f"c{i}" not in work:
            continue
        (redo, reads, _, _), (more, all_reads, lock, error) = work[f"s{i}"], work[f"c{i}"]
        text = f"lock {lock}, redo {redo} -> {more}, reads {reads} -> {all_reads} {error[0] if error else ''}"
        # The first statements of their kind read the dictionary, which hides the rest.
        if reads > 1500:
            continue
        if error:
            # Rows are in the way. Anything else is a mistake of this script.
            if error[0] in ("ORA-01758", "ORA-01439", "ORA-01440", "ORA-30082"):
                found[i] = (FAILS, text)
        else:
            busy = all_reads - reads > 500 or more - redo > 400000
            # An index can answer in place of the table, which is hard to tell from noise.
            if lock >= 4 and not busy and all_reads - reads > 60:
                continue
            found[i] = (READ_ONLY if busy and lock >= 4 else FREE, text)
    return dump, found


# ---- SQL Server ----


def mssql_type():
    return rng.choice([
        "int", "int", "bigint", "smallint", "decimal(10,2)", "decimal(12,2)", "decimal(9,2)", "decimal(18,4)", "numeric(20,2)", "float", "real",
        "varchar(80)", "varchar(120)", "varchar(max)", "nvarchar(80)", "nvarchar(100)", "nvarchar(max)", "char(10)", "char(12)", "nchar(10)",
        "datetime", "datetime2(3)", "datetime2(7)", "datetime2", "date", "datetimeoffset(3)", "bit", "tinyint", "varbinary(50)", "varbinary(60)", "money",
    ])


def mssql_value(kind):
    base = re.match(r"[a-z0-9]+", kind)[0]
    if base in ("varchar", "nvarchar"):
        return "right(replicate('x', 70) + cast(g as varchar(9)), 70)"
    return {"char": "'a'", "nchar": "'a'", "varbinary": "0x01", "bit": "1", "tinyint": "g % 90", "smallint": "g % 90"}.get(base, "getdate()" if "date" in base else "g % 90")


def mssql_table(name, rows):
    columns, lines = {}, [f"id int not null constraint {name}_pk primary key"]
    for c in "abcd":
        columns[c] = (mssql_type(), rng.random() < 0.3)
        lines.append(f"{c} {columns[c][0]}{' not null' if columns[c][1] else ' null'}")
    lines += ["num int null", "up int null", "pad char(200) null"]
    values = ", ".join(mssql_value(columns[c][0]) for c in "abcd")
    text = [f"create table {name} ({', '.join(lines)});", f"create index {name}_up on {name} (up);", f"alter table {name} with nocheck add constraint {name}_ck check (up < 100000000);"]
    return columns, text, f"insert into {name} select g, {values}, g, g, 'x' from (select top {rows} row_number() over (order by (select 1)) g from sys.all_columns a cross join sys.all_columns b) x;"


def mssql_change(name, columns):
    c = rng.choice(list(columns))
    kind, required = columns[c]
    if rng.randrange(20) < 8:
        new = mssql_type()
        size = re.match(r"(varchar|nvarchar|varbinary|decimal|char)\((\d+)(,\d+)?\)", kind)
        if size and rng.random() < 0.5:
            new = f"{size[1]}({int(size[2]) + rng.choice([-1, 0, 1, 10])}{size[3] or ''})"
        null = rng.choice(["", " null", " not null"])
        return f"alter table {name} alter column {c} {new}{null}{' with (online = on)' * (rng.random() < 0.1)}"
    default = rng.choice(["int null default 1", "int not null default 1", "int null default 1 with values", "uniqueidentifier not null default newid()", "uniqueidentifier null default newid()",
                          "datetime2 not null default getdate()", "datetime2 not null default sysutcdatetime()", "nvarchar(max) not null default N''", "nvarchar(max) null", "nvarchar(50) not null default N''",
                          "bit not null default 0", "int not null default next value for sq", "int identity", "rowversion", "xml null", "decimal(10,2) not null default 0.0", "varchar(20) not null default 'a' + 'b'",
                          "int not null constraint df_N default (0)", "date not null default '2025-01-01'", "varchar(100) not null default suser_sname()", "varbinary(max) null"])
    return rng.choice([
        f"alter table {name} add x {default}", f"alter table {name} add x {default}", f"alter table {name} add x {default}", f"alter table {name} add x {default}, y int null",
        f"alter table {name} add x {mssql_type()}{rng.choice([' null', '', ' not null'])}", f"alter table {name} add x as (num * 2){rng.choice(['', ' persisted'])}",
        f"alter table {name} add x int check (x > 0)", f"alter table {name} add x int not null default 1 check (x > 0)", f"alter table {name} add x int references p (id)",
        f"alter table {name} add x int not null default 1 references p (id)", f"alter table {name} with nocheck add x int null check (x > 0)",
        f"alter table {name} drop column {c}", f"alter table {name} drop column {c}, num", f"alter table {name} drop column if exists {c}",
        f"alter table {name} alter column num int not null", f"alter table {name} alter column num int null", f"alter table {name} alter column num bigint",
        f"alter table {name}{rng.choice(['', ' with check', ' with nocheck'])} add constraint x_N check (num > 0)", f"alter table {name} add check (num is not null)",
        f"alter table {name}{rng.choice(['', ' with nocheck'])} add constraint x_N foreign key (num) references p (id)", f"alter table {name} add foreign key (num) references p (id) on delete cascade",
        f"alter table {name} add constraint x_N unique (num){rng.choice(['', ' with (online = on)'])}", f"alter table {name} add unique nonclustered (num, id)", f"alter table {name} add constraint x_N default 5 for num",
        f"alter table {name} drop constraint {name}_pk", f"alter table {name} drop constraint {name}_ck", f"alter table {name} drop constraint {name}_pk, column num",
        f"alter table {name} {rng.choice(['check', 'nocheck', 'with check check'])} constraint {name}_ck", f"alter table {name} rebuild{rng.choice(['', ' with (online = on)'])}",
        f"create {rng.choice(['', 'unique ', 'nonclustered '])}index x_N on {name} (num)", f"create index x_N on {name} (num) include (up) where num > 5", f"create index x_N on {name} (num desc) with (online = on)",
        f"create nonclustered columnstore index x_N on {name} (num)", f"drop index {name}_up on {name}", f"drop index if exists {name}_up on {name}", f"alter index {name}_up on {name} rebuild{rng.choice(['', ' with (online = on)'])}",
        f"alter index all on {name} rebuild", f"alter index {name}_up on {name} disable", f"exec sp_rename '{name}.num', 'z', 'COLUMN'", f"exec sp_rename '{name}', '{name}_new'",
        f"exec(N'create unique index x_N on {name} (num) where num is not null')",
    ])


def sqlcmd(text, database="weir_migration", shape=("-h", "-1", "-W", "-w", "8000")):
    login = ["-C", "-S", "localhost", "-U", "sa", "-P", "Weir_test_1", "-d", database, *shape, "-I"]
    out, errors = docker(["/opt/mssql-tools18/bin/sqlcmd", *login], f"{text}\nGO\n")
    return out + errors


def mssql_truth(tables, changes):
    sqlcmd("alter database weir_migration set single_user with rollback immediate; drop database weir_migration;", "master")
    sqlcmd("create database weir_migration;\nGO\nalter database weir_migration set recovery simple;", "master")
    sqlcmd("create sequence sq as int; create table p (id int not null constraint p_pk primary key);\nGO\ninsert into p select top 10000 row_number() over (order by (select 1)) from sys.all_columns a cross join sys.all_columns b;")
    sqlcmd("\nGO\n".join(line for definition, _ in tables for line in definition))
    dump = sqlcmd((ROOT / "scripts/mssql-schema.sql").read_text(), shape=["-y", "0"])
    small = lambda text: re.sub(r"\bc(\d+)", r"s\1", re.sub(r"_c?(\d+)\b", r"_9\1", text))
    lines = []
    for definition, fill in tables:
        lines += definition + [small(d) for d in definition] + [fill, small(re.sub(r"top \d+", "top 10", fill))]
    sqlcmd("\nGO\n".join(["set nocount on"] + lines))
    lines = ["set nocount on"]
    for i, change in enumerate(changes):
        for name, text in [(f"s{i}", small(change)), (f"c{i}", change)]:
            lines += [f"print 'case {name}'", "begin tran", "set statistics io on", text, "set statistics io off",
                      f"""select 'lock ' + isnull(max(request_mode), '-') from sys.dm_tran_locks where request_session_id = @@spid and resource_type = 'OBJECT' and resource_database_id = db_id()
                        and request_mode = 'Sch-M' and resource_associated_entity_id in (select object_id from sys.tables where name in ('{name}', '{name}_new'))""",
                      f"""select 'shared ' + isnull(max(request_mode), '-') from sys.dm_tran_locks where request_session_id = @@spid and resource_type = 'OBJECT' and resource_database_id = db_id()
                        and request_mode in ('S', 'X', 'SIX') and resource_associated_entity_id in (select object_id from sys.tables where name in ('{name}', '{name}_new'))""",
                      "select 'log ' + cast(isnull(sum(database_transaction_log_bytes_used), 0) as varchar(30)) from sys.dm_tran_database_transactions d join sys.dm_tran_session_transactions s on s.transaction_id = d.transaction_id where session_id = @@spid and database_id = db_id()",
                      "if @@trancount > 0 rollback"]
    out = sqlcmd("\nGO\n".join(lines))
    work = {}
    for part in out.split("case ")[1:]:
        reads = sum(int(n) for n in re.findall(r"Table '(?:[sc]\d+)'.*?logical reads (\d+)", part))
        log = re.search(r"^log (\d+)", part, re.M)
        lock = CLOSED if "lock Sch-M" in part else READ_ONLY if re.search(r"^shared [SX]", part, re.M) else FREE
        error = re.search(r"Msg (\d+), Level 1[1-9]", part)
        work[part.split()[0]] = (reads, int(log[1]) if log else 0, lock, error and error[1])
    found = {}
    for i, change in enumerate(changes):
        if f"s{i}" not in work or f"c{i}" not in work:
            continue
        (reads, log, _, _), (more, all_log, lock, error) = work[f"s{i}"], work[f"c{i}"]
        text = f"lock {lock}, log {log} -> {all_log}, reads {reads} -> {more} {error or ''}"
        if error:
            if error == "4901":
                found[i] = (FAILS, text)
        else:
            # Reading an index takes few pages, and only those of the table are counted.
            busy = more - reads > 8 or all_log - log > 300000
            # The lock of an ONLINE change is held for a moment only.
            found[i] = (lock if busy and "online = on" not in change else FREE, text)
    return dump, found


def batch(count):
    tables, changes, mixed = [], [], set()
    for i in range(count):
        if ORACLE:
            columns, *text = oracle_table(f"c{i}", 9000)
            changes.append(oracle_change(f"c{i}", columns))
        elif SQLSERVER:
            columns, *text = mssql_table(f"c{i}", 9000)
            changes.append(mssql_change(f"c{i}", columns).replace("_N", f"_{i}"))
        elif POSTGRES:
            columns, _, text = postgres_table(f"c{i}")
            changes.append(postgres_change(f"c{i}", columns))
        else:
            columns, indexed, text = mysql_table(f"c{i}")
            change = mysql_change(columns, indexed)
            # A new name hides whether the table was rebuilt.
            if rng.random() < 0.15 and "rename to" not in change:
                more = mysql_change(columns, indexed)
                # MariaDB is less careful with both than with AUTO_INCREMENT alone.
                careless = "order by" in change + more and "auto_increment" in change + more
                if "rename to" not in more and not careless:
                    change += f", {more}"
                    mixed.add(i)
            changes.append(change.replace("_N", f"_{i}"))
        tables.append(text)
    dump, truth = (oracle_truth if ORACLE else mssql_truth if SQLSERVER else postgres_truth if POSTGRES else mysql_truth)(tables, changes)
    whole = [c if POSTGRES or ORACLE or SQLSERVER else f"alter table c{i} {c}" for i, c in enumerate(changes)]
    with tempfile.TemporaryDirectory() as folder:
        folder = pathlib.Path(folder)
        (folder / "schema.sql").write_text(dump)
        (folder / "new.sql").write_text(";\n".join(whole) + ";\n")
        done = subprocess.run([WEIR, "migration", "--database", DATABASE, "--json", "--schema", "schema.sql", "new.sql"],
                              cwd=folder, capture_output=True, text=True)
        assert done.returncode == 0, done.stderr
    said = {f["loc"]["line"] - 1: f["problems"] for f in json.loads(done.stdout)}
    return [(tables[i], whole[i], truth.get(i), said.get(i, []), i in mixed) for i in range(count)]


def main():
    subprocess.run(["cargo", "build", "--quiet"], cwd=ROOT, check=True)
    seen, wrong, unknown = collections.Counter(), 0, 0
    left = args.count
    while left > 0:
        for table, change, truth, said, several in batch(min(left, 60 if ORACLE else 100)):
            if truth is None:
                continue
            level = max([LEVELS.get(p["code"], FREE) for p in said], default=FREE)
            # Whether several changes together rebuild the table is only told roughly.
            if several:
                level, truth = [READ_ONLY * (n >= READ_ONLY) for n in (level, truth[0])], truth
                level, truth = level[0], (level[1], truth[1])
            seen[level] += 1
            unknown += any(p["code"] == "not-understood" for p in said)
            if level != truth[0]:
                wrong += 1
                if wrong <= args.shown:
                    print(f"\n{table}\n{change}\n  server: {truth}\n  weir: {level} {[p['message'] for p in said]}")
        left -= 60 if ORACLE else 100
    print(f"seed {args.seed}: {sum(seen.values())} changes, {dict(sorted(seen.items()))} by level, {unknown} not understood, {wrong} wrong")
    sys.exit(wrong > 0 or unknown > 0)


main()
