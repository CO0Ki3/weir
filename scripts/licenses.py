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



def files(package):
    # A crate can bring a library in C with a license of its own.
    folder = pathlib.Path(package["manifest_path"]).parent
    names = ("LICENSE", "LICENCE", "COPYING", "NOTICE", "UNLICENSE")
    return [(f.relative_to(folder).as_posix(), f) for f in sorted(folder.rglob("*"))
            if f.is_file() and f.name.upper().startswith(names)]


print("Weir contains the following software.")
inside = sorted((packages[i] for i in linked), key=lambda p: p["name"])
for p in inside:
    print(f"\n{'=' * 80}\n{p['name']} {p['version']} ({p['license']})\n{p['repository']}")
    for name, f in files(p):
        print(f"\n--- {name}\n\n{f.read_text(encoding='utf-8').strip()}")
    if not files(p):
        same = [o["name"] for o in inside if p["repository"] and o["repository"] == p["repository"] and files(o)]
        if not same:
            sys.exit(f"{p['name']} has no license file")
        print(f"\nThe license is that of {same[0]}, from the same repository.")

print(f"\n{'=' * 80}\nThe standard library of Rust: see COPYRIGHT-library.html")
