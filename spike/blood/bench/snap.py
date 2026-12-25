"""Times only the kernel snapshot of each given seed, interleaved, from one neutral process.

snap.py ROUNDS SEED_FILES_DIR... ; snapshots go in ROOT/snap and are removed afterwards.
"""
import ctypes
import pathlib
import os
import shutil
import statistics
import sys
import time

lib = ctypes.CDLL("libbtrfsutil.so.1")
out = pathlib.Path("/home/royal/.cache/cow-blood-spike/snap")
out.mkdir(exist_ok=True)
seeds = sys.argv[2:]
times = {s: [] for s in seeds}
made = []
for r in range(int(sys.argv[1])):
    for i, s in enumerate(seeds if r % 2 else seeds[::-1]):
        dest = out / f"{os.getpid()}-{r}-{i}"
        os.sync()
        start = time.perf_counter()
        rc = lib.btrfs_util_subvolume_snapshot(s.encode(), str(dest).encode(), 0, None, None)
        times[s].append((time.perf_counter() - start) * 1000)
        assert rc == 0, rc
        made.append(dest)
for s, v in times.items():
    print(f"{statistics.median(v):6.1f} ms [{min(v):.1f}-{max(v):.1f}] n={len(v)} {s[36:80]}")
for d in made:
    shutil.rmtree(d)
