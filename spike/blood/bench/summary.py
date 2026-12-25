"""summary.py RESULTS.jsonl...: median [min-max] per repo, phase and arm; warm-up rounds excluded."""
import collections
import json
import statistics
import sys

groups = collections.defaultdict(list)
for f in sys.argv[1:]:
    for line in open(f):
        row = json.loads(line)
        if not row["warmup"]:
            groups[row["repo"], row["phase"], row["arm"]].append(row)


def show(rows, key):
    v = [r[key] for r in rows]
    return f"{statistics.median(v):8.1f} [{min(v):.1f}-{max(v):.1f}]"


for key, rows in groups.items():
    load = [r["load1"] for r in rows]
    print(f"{' '.join(key):34} n={len(rows)} create {show(rows, 'create_ms'):28} status {show(rows, 'status_ms'):24}"
          f" total {show(rows, 'total_ms'):28} load {min(load)}-{max(load)}")
