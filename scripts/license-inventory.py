#!/usr/bin/env python3
"""License inventory of the normal (non-dev, non-build) dependency graph for Linux targets.

Run from a Cargo project directory. Exits 1 if any dependency is GPL/LGPL/AGPL/SSPL or has
no license metadata; prints weak-copyleft (MPL) and non-code licenses (e.g. CDLA) for review.
This is a first-pass check, not a substitute for `cargo deny` before release.
"""
import collections
import json
import subprocess
import sys

m = json.loads(subprocess.check_output(["cargo", "metadata", "--format-version", "1", "-q"]))
nodes = {n["id"]: n for n in m["resolve"]["nodes"]}
pkgs = {p["id"]: p for p in m["packages"]}
members = set(m["workspace_members"])
seen, stack = set(), list(members)
while stack:
    i = stack.pop()
    if i in seen:
        continue
    seen.add(i)
    for d in nodes[i]["deps"]:
        for k in d["dep_kinds"]:
            t = str(k.get("target"))
            if k["kind"] is None and (k.get("target") is None or "linux" in t or "unix" in t):
                stack.append(d["pkg"])
                break
counts, review, bad = collections.Counter(), [], []
for i in seen - members:
    p = pkgs[i]
    lic = p.get("license") or "NONE"
    counts[lic] += 1
    if lic == "NONE" or any(x in lic for x in ("GPL", "SSPL")):
        bad.append(f"{p['name']} {p['version']}: {lic}")
    elif "MPL" in lic or "CDLA" in lic or "OpenSSL" in lic:
        review.append(f"{p['name']} {p['version']}: {lic}")
print(f"dependencies: {len(seen - members)}")
for lic, n in counts.most_common():
    print(f"  {n:4}  {lic}")
print("review:", review or "none")
print("blocked:", bad or "none")
sys.exit(1 if bad else 0)
