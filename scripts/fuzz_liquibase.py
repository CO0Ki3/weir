#!/usr/bin/env python3
"""Compares what Weir makes of random changelogs with the SQL that Liquibase writes.

Each changelog comes as XML, YAML or JSON. Weir reads it, and also the SQL of Liquibase
for the same database. Both have to give the same schema, and the same problems for the
change sets that are new.

usage: scripts/fuzz_liquibase.py --classpath 'jars/*' [--count N] [--seed N]

Needs Java and Liquibase with its dependencies, but no database:
  mvn -f examples/apps/hibernate-liquibase dependency:build-classpath -Dmdep.outputFile=/tmp/classpath
"""
import argparse, collections, json, pathlib, random, re, subprocess, sys, tempfile
from xml.sax.saxutils import escape, quoteattr

parser = argparse.ArgumentParser()
parser.add_argument("--classpath", required=True)
parser.add_argument("--count", type=int, default=200)
parser.add_argument("--seed", type=int, default=random.randrange(10**6))
parser.add_argument("--shown", type=int, default=5)
args = parser.parse_args()
ROOT = pathlib.Path(__file__).resolve().parent.parent
WEIR = ROOT / "target/debug/weir"
rng = random.Random(args.seed)
pick = rng.choice
NAMES = {"mysql": "mysql", "mariadb": "mariadb", "postgresql": "postgresql", "oracle": "oracle", "mssql": "sqlserver"}
WHOLE = ["mysql", "mariadb", "postgresql"]

TYPES = ["int", "INT", "integer", "bigint", "BIGINT", "bigint(20)", "smallint", "tinyint(1)", "tinyint", "boolean", "BOOLEAN", "bit", "bit(1)", "varchar(50)", "VARCHAR(80)",
         "varchar2(30)", "nvarchar(40)", "char(10)", "text", "clob", "CLOB", "longtext", "mediumtext", "blob", "longblob", "binary(16)", "varbinary(20)", "decimal(10,2)",
         "decimal(12, 4)", "numeric(10,2)", "number(10)", "number(12,2)", "double", "float", "date", "datetime", "datetime(6)", "timestamp", "timestamp(3)", "time",
         "timestamp with time zone", "uuid", "java.sql.Types.VARCHAR(30)", "java.sql.Types.BIGINT", "int(11)", "currency", "double precision", "character varying(20)", "json",
         "varchar(60) NOT NULL", "varchar(40) COLLATE utf8mb4_bin", "int unsigned", "text NOT NULL", "datetime NOT NULL", "bpchar(3)", "LONGVARCHAR"]
WORDS = ["a", "b", "c", "d", "e", "f", "userName", "order", "group", "created_at"]


class Node:
    def __init__(self, name, attributes=None, children=(), text=None):
        self.name, self.attributes, self.children, self.text = name, attributes or {}, list(children), text


def xml(node, depth=1):
    pad, inside = "  " * depth, ""
    attributes = "".join(f" {k}={quoteattr(str(v))}" for k, v in node.attributes.items())
    if node.children or node.text is not None:
        inside = "".join("\n" + xml(c, depth + 1) for c in node.children)
        text = "" if node.text is None else pick([escape(node.text), f"<![CDATA[{node.text}]]>"])
        return f"{pad}<{node.name}{attributes}>{text}{inside}{chr(10) + pad if inside else ''}</{node.name}>"
    return f"{pad}<{node.name}{attributes}/>"


def value(node):
    """As YAML and JSON have it: columns in a list of their own."""
    out = {k: (v == "true" if v in ("true", "false") and rng.random() < 0.7 else int(v) if re.fullmatch(r"\d+", str(v)) and rng.random() < 0.5 else v)
           for k, v in node.attributes.items()}
    columns = [c for c in node.children if c.name == "column"]
    if columns:
        out["columns"] = [{"column": value(c)} for c in columns]
    for c in node.children:
        if c.name == "where":
            out["where"] = c.text
        elif c.name != "column":
            out[c.name] = value(c)
    if node.text is not None:
        out["selectQuery" if node.name == "createView" else "sql"] = node.text
    return out


def yaml(data, depth=0):
    pad = "  " * depth
    if isinstance(data, dict):
        lines = []
        for k, v in data.items():
            if isinstance(v, (dict, list)) and v:
                lines.append(f"{pad}{k}: {json.dumps(v)}" if rng.random() < 0.2 else f"{pad}{k}:\n{yaml(v, depth + 1)}")
            elif isinstance(v, str) and "\n" in v:
                lines.append(f"{pad}{k}: |\n" + "\n".join("  " * (depth + 1) + l for l in v.splitlines()))
            else:
                lines.append(f"{pad}{k}: {scalar(v)}")
        return "\n".join(lines)
    return "\n".join(pad + "- " + yaml(item, depth + 1).lstrip() for item in data)


def scalar(v):
    if isinstance(v, bool):
        return pick(["true", "yes", "on"]) if v else pick(["false", "no", "off"])
    if isinstance(v, int) or not re.fullmatch(r"[A-Za-z][\w ()]*", str(v)) or v in ("null", "true", "false", "yes", "no"):
        return json.dumps(v)
    return pick([str(v), json.dumps(v), f"'{v}'"])


class Schema:
    """What is there, so that most changes make sense."""

    def __init__(self):
        self.tables, self.number, self.flat = {}, 0, False

    def new(self, start):
        self.number += 1
        return f"{start}{self.number}"

    def column(self, table, name, plain=False):
        """A column with its attributes and constraints."""
        kind = pick(TYPES)
        attributes, constraints = {"name": name, "type": kind}, {}
        whole = re.match(r"(?i)(java\.sql\.Types\.)?(big|small|tiny)?int|number\(10\)", kind)
        text = re.match(r"(?i)(java\.sql\.Types\.)?n?(var)?char", kind)
        chance = rng.random()
        if chance < 0.25:
            if whole:
                attributes[pick(["defaultValueNumeric", "defaultValue"])] = str(rng.randrange(9))
            elif text:
                attributes["defaultValue"] = pick(["x", "it's", "NULL", "5"])
            elif kind.lower() == "boolean":
                attributes["defaultValueBoolean"] = pick(["true", "false"])
            elif kind.startswith(("timestamp", "datetime")):
                attributes[pick(["defaultValueComputed", "defaultValueDate"])] = "CURRENT_TIMESTAMP"
            elif kind == "date":
                attributes["defaultValueDate"] = "2020-01-02"
        if rng.random() < 0.3:
            constraints["nullable"] = pick(["false", "false", "true"])
        if not plain and (whole or text) and rng.random() < 0.12:
            constraints["unique"] = "true"
            if rng.random() < 0.6:
                constraints["uniqueConstraintName"] = self.new("uq_")
        if not plain and kind.lower() == "bigint" and rng.random() < 0.3:
            target = pick(["users", "users"])
            if target in self.tables:
                constraints["foreignKeyName"] = self.new("fk_")
                if rng.random() < 0.5:
                    constraints["references"] = f"{target}(id)"
                else:
                    constraints.update(referencedTableName=target, referencedColumnNames="id")
                if rng.random() < 0.3:
                    constraints["deleteCascade"] = "true"
        if rng.random() < 0.1 and not self.flat:
            attributes["remarks"] = "it's a note"
        table["columns"][name] = kind
        return Node("column", attributes, [Node("constraints", constraints)] if constraints else [])

    def create(self, name):
        table = {"columns": {"id": "bigint"}, "indexes": [], "unique": [], "foreign": [], "key": None}
        key = {"primaryKey": "true"}
        if rng.random() < 0.4:
            table["key"] = key["primaryKeyName"] = self.new("pk_")
        if rng.random() < 0.5:
            key["nullable"] = "false"
        columns = [Node("column", {"name": "id", "type": "bigint", **({"autoIncrement": "true"} if rng.random() < 0.6 else {})}, [Node("constraints", key)])]
        columns += [self.column(table, c) for c in rng.sample(WORDS, rng.randint(2, 5))]
        self.tables[name] = table
        return Node("createTable", {"tableName": name, **({"remarks": "x"} if rng.random() < 0.1 and not self.flat else {})}, columns)

    def change(self):
        if len(self.tables) < 2 or rng.random() < 0.08:
            return self.create(self.new("table_") if "users" in self.tables else "users")
        name = pick(list(self.tables))
        table = self.tables[name]
        columns, on = [c for c in table["columns"] if c != "id"], {"tableName": name}
        c = pick(columns) if columns else None
        free = [w for w in WORDS + ["g", "h"] if w not in table["columns"]]
        simple = [x for x in columns if re.match(r"(?i)(java\.sql\.Types\.)?((big|small|tiny)?int|n?(var)?char|date|decimal|numeric|number|timestamp)", table["columns"][x])]
        used = {x for _, cs in table["indexes"] + table["unique"] + table["foreign"] for x in cs}
        kind = pick(["add", "add", "add", "addValue", "drop", "rename", "renameTable", "type", "type", "index", "index", "index", "dropIndex", "unique", "dropUnique", "foreign",
                     "dropForeign", "required", "optional", "default", "dropDefault", "sql", "view", "update", "key", "remarks", "lookup", "merge", "data", "dropTable"])
        if self.flat:
            kind = "index"
        if kind in ("add", "addValue") and free:
            some = rng.sample(free, min(len(free), pick([1, 1, 1, 2])))
            nodes = [self.column(table, x) for x in some]
            if kind == "addValue":
                nodes[0].attributes.pop("remarks", None)
                nodes[0].attributes["value"] = "1"
            return Node("addColumn", on, nodes)
        if kind == "drop" and c and c not in used and len(columns) > 2:
            del table["columns"][c]
            if rng.random() < 0.8:
                return Node("dropColumn", {**on, "columnName": c})
            return Node("dropColumn", on, [Node("column", {"name": c})])
        if kind == "rename" and c and free and c not in used:
            new, old = pick(free), table["columns"].pop(c)
            table["columns"][new] = old
            return Node("renameColumn", {**on, "oldColumnName": c, "newColumnName": new, "columnDataType": old})
        if kind == "renameTable" and name != "users":
            new = self.new("table_")
            self.tables[new] = self.tables.pop(name)
            return Node("renameTable", {"oldTableName": name, "newTableName": new})
        if kind == "type" and c and c not in used:
            table["columns"][c] = pick(TYPES)
            return Node("modifyDataType", {**on, "columnName": c, "newDataType": table["columns"][c]})
        if kind == "index" and simple:
            some, index = rng.sample(simple, min(len(simple), pick([1, 1, 2]))), self.new("idx_")
            table["indexes"].append((index, some))
            nodes = [Node("column", {"name": x, **({"descending": "true"} if rng.random() < 0.2 else {})}) for x in some]
            return Node("createIndex", {**on, "indexName": index, **({"unique": pick(["true", "false"])} if rng.random() < 0.4 else {})}, nodes)
        if kind == "dropIndex" and table["indexes"]:
            index, _ = table["indexes"].pop(rng.randrange(len(table["indexes"])))
            return Node("dropIndex", {**on, "indexName": index})
        if kind == "unique" and simple:
            some, label = rng.sample(simple, min(len(simple), pick([1, 2]))), self.new("uq_")
            table["unique"].append((label, some))
            return Node("addUniqueConstraint", {**on, "columnNames": pick([", ", ","]).join(some), "constraintName": label})
        if kind == "dropUnique" and table["unique"]:
            label, _ = table["unique"].pop()
            return Node("dropUniqueConstraint", {**on, "constraintName": label})
        big = [x for x in columns if table["columns"][x].lower() == "bigint"]
        if kind == "foreign" and big:
            x, label = pick(big), self.new("fk_")
            table["foreign"].append((label, [x]))
            more = {k: v for k, v in {"onDelete": "CASCADE", "onUpdate": "RESTRICT", "validate": "false"}.items() if rng.random() < 0.3}
            return Node("addForeignKeyConstraint", {"baseTableName": name, "baseColumnNames": x, "constraintName": label, "referencedTableName": "users", "referencedColumnNames": "id", **more})
        if kind == "dropForeign" and table["foreign"]:
            label, _ = table["foreign"].pop()
            return Node("dropForeignKeyConstraint", {"baseTableName": name, "constraintName": label})
        if c and kind in ("required", "optional", "default", "dropDefault", "remarks"):
            about = {**on, "columnName": c, "columnDataType": table["columns"][c]}
            if kind == "required":
                return Node("addNotNullConstraint", {**about, **({"defaultNullValue": "0"} if rng.random() < 0.4 else {})})
            if kind == "optional":
                return Node("dropNotNullConstraint", about)
            if kind == "dropDefault":
                return Node("dropDefaultValue", about)
            if kind == "remarks":
                return Node("setColumnRemarks", {**about, "remarks": "x"})
            if re.match(r"(?i)(big|small)?int$", table["columns"][c]):
                return Node("addDefaultValue", {**about, "defaultValueNumeric": "4"})
        if kind == "sql":
            new, plain = self.new("x"), pick([True, False])
            table["columns"][new] = "int"
            more = f";\nalter table {name} add {self.new('y')} int" if plain else ""
            return Node("sql", {}, text=f"alter table {name} add {new} int{more}")
        if kind == "view":
            return Node("createView", {"viewName": self.new("view_"), "replaceIfExists": "true"}, text=f"select id from {name} where id > 5")
        if kind == "update" and c:
            where = [Node("where", text="id = 5")] if rng.random() < 0.5 else []
            return Node(pick(["update"]), on, [Node("column", {"name": c, "value": "1"})] + where)
        if kind == "data":
            return Node("insert", on, [Node("column", {"name": "id", "valueNumeric": "1"})])
        if kind == "key" and table["key"]:
            label, table["key"] = table["key"], None
            return Node("dropPrimaryKey", {**on, "constraintName": label})
        if kind == "dropTable" and name != "users":
            del self.tables[name]
            return Node("dropTable", {**on, **({"cascadeConstraints": "true"} if rng.random() < 0.5 else {})})
        if self.flat:
            return self.create(self.new("table_"))
        return self.change()


def changelog(sets, kind):
    if kind == "xml":
        space = "http://www.liquibase.org/xml/ns/dbchangelog"
        body = "\n".join(xml(s) for s in sets)
        return (f'<?xml version="1.0" encoding="UTF-8"?>\n<databaseChangeLog xmlns="{space}" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"\n'
                f'    xsi:schemaLocation="{space} {space}/dbchangelog-latest.xsd">\n{body}\n</databaseChangeLog>\n')
    data = []
    for s in sets:
        if s.name == "property":
            data.append({"property": s.attributes})
            continue
        data.append({"changeSet": {**s.attributes, "changes": [{c.name: value(c)} for c in s.children]}})
    whole = {"databaseChangeLog": data}
    return json.dumps(whole, indent=pick([None, 2])) if kind == "json" else yaml(whole) + "\n"


def weir(*command):
    done = subprocess.run([WEIR, *map(str, command)], capture_output=True, text=True)
    return json.loads(done.stdout) if done.returncode == 0 else done.stderr.strip()


def plain(value):
    if isinstance(value, dict):
        return {k: plain(v) for k, v in value.items()}
    if isinstance(value, list):
        items = [plain(v) for v in value]
        if items and isinstance(items[0], dict) and "nullable" not in items[0]:
            items.sort(key=lambda v: json.dumps(v, sort_keys=True))
        return items
    return value


def differences(a, b, path=""):
    if isinstance(a, dict) and isinstance(b, dict):
        for k in sorted(set(a) | set(b)):
            yield from differences(a.get(k), b.get(k), f"{path}/{k}")
    elif isinstance(a, list) and isinstance(b, list) and len(a) == len(b):
        for i, (x, y) in enumerate(zip(a, b)):
            yield from differences(x, y, f"{path}/{i}")
    elif a != b:
        yield f"{path}: liquibase {json.dumps(a)[:300]}\n      weir {json.dumps(b)[:300]}"


def make(folder):
    """A changelog, of which the first half has run before."""
    schema, sets = Schema(), []
    size = rng.randint(8, 16)
    # A dump of Oracle and SQL Server is only made of definitions, so half of the
    # changelogs start with nothing else.
    flat = rng.random() < 0.5
    for i in range(size):
        schema.flat = flat and i < size // 2
        attributes = {"id": str(i), "author": "fuzz"}
        if rng.random() < 0.08 and not schema.flat:
            # Nothing else may need what depends on a context.
            attributes[pick(["context", "contextFilter"])] = pick(["test", "!test", "test and prod", "test or prod"])
            changes = [Schema().create(schema.new("only_"))]
        else:
            changes = [schema.change() for _ in range(pick([1, 1, 2]))]
        sets.append(Node("changeSet", attributes, changes))
    kind = pick(["xml", "yaml", "json"])
    half = len(sets) // 2
    (folder / "old").mkdir(parents=True)
    # A change refers to columns of all sets before, so both halves start the same.
    state = rng.getstate()
    (folder / f"log.{kind}").write_text(changelog(sets, kind))
    rng.setstate(state)
    (folder / "old" / f"log.{kind}").write_text(changelog(sets[:half], kind))
    return kind, half


def halves(text, half):
    """The SQL of the change sets before `half` and of the others."""
    old, new, now = [], [], None
    for line in text.splitlines():
        if m := re.match(r"-- +Changeset log\.\w+::(\d+)::", line):
            now = old if int(m[1]) < half else new
        elif not line.startswith("--") and now is not None:
            now.append(line)
    return "\n".join(old), "\n".join(new)


def problems(found):
    if isinstance(found, str):
        return re.sub(r"^error: .*?(line \d+: )?", "", found)[:80] and "error"
    return sorted((d["code"], d["message"]) for f in found for d in f["problems"])


def main():
    subprocess.run(["cargo", "build", "--quiet"], cwd=ROOT, check=True)
    count, wrong = collections.Counter(), 0
    with tempfile.TemporaryDirectory() as top:
        top = pathlib.Path(top)
        made = [(top / str(i), *make(top / str(i))) for i in range(args.count)]
        for kind in ("xml", "yaml", "json"):
            folders = [str(f) for f, k, _ in made if k == kind]
            for start in range(0, len(folders), 100):
                command = ["java", "-cp", args.classpath, str(ROOT / "scripts/LiquibaseSql.java"), ",".join(folders[start:start + 100]), f"log.{kind}", "test", *NAMES]
                subprocess.run(command, check=True, stderr=subprocess.DEVNULL)
        for folder, kind, half in made:
            log = folder / f"log.{kind}"
            for database, name in NAMES.items():
                sql = (folder / f"{database}.out.sql").read_text()
                if sql.startswith("-- ERROR"):
                    count["refused"] += 1
                    count[sql[9:150]] += 1
                    continue
                old, new = halves(sql, half)
                (folder / database).mkdir()
                (folder / database / "V1__old.sql").write_text(old)
                found = []
                base = ["--database", name, "--contexts", "test"]
                if database in WHOLE:
                    (folder / database / "V2__new.sql").write_text(new)
                    a = plain(weir("map", "--database", name, "--schema", folder / database))
                    b = plain(weir("map", *base, "--schema", log))
                    count["schemas"] += 1
                    if isinstance(a, str):
                        count["schemas not understood"] += 1
                    if isinstance(a, str) != isinstance(b, str):
                        found.append(f"liquibase {str(a)[:300]}\n      weir {str(b)[:300]}")
                    elif not isinstance(a, str):
                        found += differences(a, b)
                    (folder / database / "V2__new.sql").unlink()
                # The same problems for what is new
                (folder / f"{database}.new.sql").write_text(new)
                dump = folder / database
                if database not in WHOLE:
                    dump = folder / f"{database}.old.sql"
                    dump.write_text("\n".join(l.replace(" NONCLUSTERED", "") for l in old.splitlines() if l != "GO"))
                a = weir("migration", "--json", "--database", name, "--schema", dump, folder / f"{database}.new.sql")
                b = weir("migration", "--json", *base, "--schema", dump, "--known", folder / "old" / log.name, log)
                if not isinstance(a, str):
                    count["migrations"] += 1
                    count["problems"] += len(problems(a))
                else:
                    # Too much for a dump, which has only definitions.
                    count[f"{database} not compared: " + re.sub(r"^.*?line \d+: ", "", a)[:70]] += 1
                if problems(a) != problems(b):
                    found.append(f"liquibase {a if isinstance(a, str) else problems(a)}\n      weir {b if isinstance(b, str) else problems(b)}")
                if found:
                    wrong += 1
                    if wrong <= args.shown:
                        print(f"\n{log.read_text()}\n{database}:\n" + "\n".join(l for l in sql.splitlines() if l and not l.startswith("--")) + "\n  -> " + "\n  -> ".join(found[:4]))
    print(f"seed {args.seed}: {dict(count)}, {wrong} wrong")
    sys.exit(wrong > 0)


main()
