#!/usr/bin/env python3
"""The middle results of one or more files from run.py, as a table.

    python3 bench/table.py bench/results/<file>.json [another.json ...]

With several files, a test and number of clients found in a later one replaces
the earlier: that is how a run of the writes alone is laid over a full run.
"""
import collections
import json
import statistics
import sys

if len(sys.argv) < 2:
    sys.exit(__doc__)
cases = {}
for name in sys.argv[1:]:
    got = collections.OrderedDict()
    for r in json.load(open(name))["runs"]:
        got.setdefault((r["test"], r["threads"]), {}).setdefault(r["engine"], []).append(r["tps"])
    cases.update(got)
mid = {c: {e: statistics.median(v) for e, v in by.items()} for c, by in cases.items()}
others = [e for e in ("postgres", "mysql") if any(e in m for m in mid.values())]
print("| Test | Clients | BeengaDB | " + " | ".join({"postgres": "PostgreSQL", "mysql": "MySQL"}[e] for e in others) + " | " + " | ".join("Against " + {"postgres": "PostgreSQL", "mysql": "MySQL"}[e] for e in others) + " |")
print("|---" * (3 + 2 * len(others)) + "|")
for (test, clients), m in mid.items():
    if "beenga" in m and all(e in m for e in others):
        print(f"| `{test}` | {clients} | {m['beenga']:,.0f} | " + " | ".join(f"{m[e]:,.0f}" for e in others) + " | " + " | ".join(f"{m['beenga'] / m[e]:.2f}" for e in others) + " |")
for e in others:
    r = [m["beenga"] / m[e] for m in mid.values() if "beenga" in m and e in m]
    print(f"\nAgainst {e}: ahead in {sum(x > 1 for x in r)} of {len(r)}, least {min(r):.3f}", file=sys.stderr)
