#!/usr/bin/env python3
"""Check the agent-flow snapshot: one JSON line per ticket id.

Usage: scripts/check-tickets-jsonl.py [path]   (default: .agent-flow/tickets.jsonl)

Exits 0 when every line is a JSON object with an "id" and no id repeats. Exits 1 and names the
problem lines otherwise. A local merge of main with git's union driver keeps both sides' lines,
so a repeated id usually means "run agent-flow import, then agent-flow export" (CONTRIBUTING.md).
"""
import collections
import json
import sys

path = sys.argv[1] if len(sys.argv) > 1 else ".agent-flow/tickets.jsonl"
try:
    with open(path, encoding="utf-8") as f:
        lines = f.read().splitlines()
except OSError as e:
    print(f"{path}: {e}", file=sys.stderr)
    sys.exit(2)

problems = []
seen = collections.defaultdict(list)
for n, line in enumerate(lines, 1):
    if not line.strip():
        continue
    try:
        ticket = json.loads(line)
    except json.JSONDecodeError as e:
        problems.append(f"line {n}: not JSON ({e.msg})")
        continue
    if not isinstance(ticket, dict) or "id" not in ticket:
        problems.append(f"line {n}: no ticket id")
        continue
    seen[ticket["id"]].append(n)

for tid, at in sorted(seen.items()):
    if len(at) > 1:
        problems.append(f"{tid}: {len(at)} lines ({', '.join(map(str, at))})")

if problems:
    print(f"{path}: {len(problems)} problem(s)", file=sys.stderr)
    for p in problems:
        print(f"  {p}", file=sys.stderr)
    print(
        "Fix: agent-flow import .agent-flow/tickets.jsonl && agent-flow export",
        file=sys.stderr,
    )
    sys.exit(1)
print(f"{path}: {len(seen)} tickets, one line each")
