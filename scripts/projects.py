#!/usr/bin/env python3
"""Reads the whole history of public projects and compares the size of the schema.

The numbers are those of real servers: each history ran on MySQL 8.4 or PostgreSQL 17, and
the tables, columns and indexes were the same as here. Nothing of the projects is kept.

usage: scripts/projects.py [--folder FOLDER] [NAME ...]
"""

import argparse
import json
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor

ROOT = pathlib.Path(__file__).resolve().parent.parent
WEIR = ROOT / "target/debug/weir"

parser = argparse.ArgumentParser()
parser.add_argument("--folder", help="keeps the files here for the next time")
parser.add_argument("names", nargs="*")
args = parser.parse_args()

HEAD = (
    '<databaseChangeLog xmlns="http://www.liquibase.org/xml/ns/dbchangelog">\n{}\n</databaseChangeLog>\n'
)


def openmrs(folder):
    """A schema of its own comes first, and then the updates."""
    start = "org/openmrs/liquibase"
    files = [
        f"{start}/snapshots/schema-only/liquibase-schema-only-2.9.x.xml",
        f"{start}/updates/liquibase-update-to-latest-3.0.x.xml",
    ]
    text = HEAD.format("\n".join(f'<include file="{f}"/>' for f in files))
    (folder / "api/src/main/resources/weir.xml").write_text(text)


def fineract(folder):
    """The application runs the same changelog twice, with another context."""
    log = folder / "fineract-provider/src/main/resources/db/changelog"
    text = (log / "db.changelog-master.xml").read_text()
    (log / "weir.xml").write_text(re.sub(r" AND !?initial_switch", "", text))
    for file in log.glob("tenant*/initial-switch*.xml"):
        file.write_text(file.read_text().replace(' context="initial_switch"', ""))


def kratos(folder):
    """Each version has a file for all databases, or one for each."""
    files = {}
    for file in sorted((folder / "persistence/sql/migrations/sql").glob("*.up.sql")):
        kind = re.search(r"\.(mysql|postgres|cockroach|sqlite3?)(\.autocommit)?\.up\.sql$", file.name)
        files.setdefault(file.name.split("_")[0], {})[kind[1] if kind else ""] = file
    for database in ["mysql", "postgres"]:
        (folder / database).mkdir(exist_ok=True)
        for version in files.values():
            if file := version.get(database, version.get("")):
                shutil.copy(file, folder / database)


JPA = "model/jpa/src/main/resources/META-INF"
PROJECTS = {
    "keycloak": {
        "from": "keycloak/keycloak",
        "commit": "779aa76f87210b4a1fbc30b42415066987f65cfe",
        "paths": [f"/{JPA}/**"],
        "schemas": [
            ("mysql", f"{JPA}/jpa-changelog-master.xml", (99, 606, 158)),
            ("postgresql", f"{JPA}/jpa-changelog-master.xml", (99, 606, 153)),
        ],
    },
    "metabase": {
        "from": "metabase/metabase",
        "commit": "41eccbda056b1d150663eaa0386d140d23aac4fb",
        "paths": ["/resources/migrations/**", "/resources/liquibase*"],
        "schemas": [
            ("mysql", "resources/liquibase.yaml", (201, 2046, 672)),
            ("postgresql", "resources/liquibase.yaml", (202, 2088, 684)),
        ],
    },
    "fineract": {
        "from": "apache/fineract",
        "commit": "76399103ed3769a3b4fc6aa89b1268260938663a",
        "paths": ["/*/src/main/resources/db/**"],
        "prepare": fineract,
        "schemas": [
            ("mysql", "fineract-provider/src/main/resources/db/changelog/weir.xml", (287, 3082, 745), "--contexts", "tenant_db,mysql"),
            ("postgresql", "fineract-provider/src/main/resources/db/changelog/weir.xml", (284, 3076, 583), "--contexts", "tenant_db,postgresql"),
        ],
    },
    "openmrs": {
        "from": "openmrs/openmrs-core",
        "commit": "29ee09c12267235598a3673779b7a0a7dae23fbd",
        "paths": ["/api/src/main/resources/**"],
        "prepare": openmrs,
        "schemas": [
            ("mysql", "api/src/main/resources/weir.xml", (120, 1551, 592)),
            ("postgresql", "api/src/main/resources/weir.xml", (120, 1551, 590)),
        ],
    },
    "mattermost": {
        "from": "mattermost/mattermost",
        "commit": "9822009f4e66348d0fb9dfeee116f7a8a854ce2e",
        "paths": ["/server/channels/db/migrations/**"],
        "schemas": [
            ("postgresql", "server/channels/db/migrations/postgres", (96, 801, 200)),
        ],
    },
    "calcom": {
        "from": "calcom/cal.com",
        "commit": "f54cedca20f59de526c432f06d26e26ecd71b9ee",
        "paths": ["/packages/prisma/migrations/**"],
        "schemas": [
            ("postgresql", "packages/prisma/migrations", (102, 1092, 295)),
        ],
    },
    "lemmy": {
        "from": "LemmyNet/lemmy",
        "commit": "367901fb922ecde0a38dfafa8b8e3655feed2506",
        "paths": ["/migrations/**"],
        "schemas": [
            ("postgresql", "migrations", (58, 598, 233)),
        ],
    },
    "conductor": {
        "from": "conductor-oss/conductor",
        "commit": "86ffb37d05f4bcc6763c62956ba04a0cbd5a3fa4",
        "paths": ["/*-persistence/src/main/resources/db/**"],
        "schemas": [
            ("mysql", "mysql-persistence/src/main/resources/db/migration", (20, 109, 12)),
            ("postgresql", "postgres-persistence/src/main/resources/db/migration_postgres", (24, 134, 30)),
        ],
    },
    "kratos": {
        "from": "ory/kratos",
        "commit": "b86338da04a040247a07f46100a86dcfb3875909",
        "paths": ["/persistence/sql/migrations/sql/**"],
        "prepare": kratos,
        "schemas": [
            ("mysql", "mysql", (26, 289, 74)),
            ("postgresql", "postgres", (26, 288, 68)),
        ],
    },
}


def fetch(name, project):
    folder = pathlib.Path(args.folder or tempfile.mkdtemp()) / name
    if not folder.exists():
        folder.mkdir(parents=True)
        git = ["git", "-C", str(folder), "-c", "core.hooksPath=/dev/null"]
        for command in [
            ["init", "--quiet"],
            ["remote", "add", "origin", f"https://github.com/{project['from']}"],
            ["sparse-checkout", "set", "--no-cone", *project["paths"]],
            ["fetch", "--quiet", "--depth", "1", "--filter=blob:none", "origin", project["commit"]],
            ["checkout", "--quiet", "FETCH_HEAD"],
        ]:
            subprocess.run(git + command, check=True, timeout=300)
        project.get("prepare", lambda _: None)(folder)
    return folder


def check(name):
    project = PROJECTS[name]
    folder = fetch(name, project)
    found = []
    for database, path, wanted, *more in project["schemas"]:
        command = [WEIR, "map", "--database", database, "--schema", path, *more]
        done = subprocess.run(command, cwd=folder, capture_output=True, text=True, timeout=120)
        if done.returncode:
            found.append((name, database, wanted, done.stderr.strip()[-600:]))
            continue
        tables = json.loads(done.stdout)["tables"].values()
        size = tuple(sum(len(t[k]) for t in tables) for k in ["columns", "indexes"])
        found.append((name, database, wanted, (len(tables), *size)))
    return found


wrong = 0
with ThreadPoolExecutor(3) as pool:
    for found in pool.map(check, args.names or PROJECTS):
        for name, database, wanted, size in found:
            wrong += wanted != size
            print(f"{'same ' if wanted == size else 'WRONG'} {name} on {database}: {size}, wanted {wanted}")
sys.exit(1 if wrong else 0)
