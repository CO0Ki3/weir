#!/usr/bin/env python3
"""Prints the licenses of everything that is linked into the program: licenses.py <target>"""

import json
import pathlib
import subprocess
import sys

sys.stdout.reconfigure(encoding="utf-8", newline="\n")
target = sys.argv[1]
meta = json.loads(subprocess.check_output(
    ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", target]))
packages = {p["id"]: p for p in meta["packages"]}
nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}

# What only builds or tests need is not in the program, and neither are macros.
linked, todo = set(), [meta["resolve"]["root"]]
while todo:
    for dep in nodes[todo.pop()]["deps"]:
        normal = any(k["kind"] is None for k in dep["dep_kinds"])
        macro = any("proc-macro" in t["kind"] for t in packages[dep["pkg"]]["targets"])
        if normal and not macro and dep["pkg"] not in linked:
            linked.add(dep["pkg"])
            todo.append(dep["pkg"])

print("Weir contains the following software.")
for p in sorted((packages[i] for i in linked), key=lambda p: p["name"]):
    folder = pathlib.Path(p["manifest_path"]).parent
    files = sorted(f for f in folder.iterdir()
                   if f.is_file() and f.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "UNLICENSE")))
    if not files:
        sys.exit(f"{p['name']} has no license file")
    print(f"\n{'=' * 80}\n{p['name']} {p['version']} ({p['license']})\n{p['repository']}")
    for f in files:
        print(f"\n--- {f.name}\n\n{f.read_text(encoding='utf-8').strip()}")

print(f"\n{'=' * 80}\nThe standard library of Rust: see COPYRIGHT-library.html")
