"""Like-for-like worktree creation benchmark. Works only on disposable clones under ROOT.

bench.py REPO_NAME hit  ROUNDS OUT.jsonl
bench.py REPO_NAME cold ROUNDS OUT.jsonl

Boundary (a): exec of the tool to its exit. Boundary (b): (a) plus the first `git status --porcelain`.
Every round shuffles the arms (fixed seed), and the volume is synced untimed before each sample: a
Btrfs snapshot commits the open transaction, so without that the arm after stock Git's checkout would
pay to flush its files. The first round is a discarded warm-up.
"""
import json
import os
import pathlib
import random
import subprocess
import sys
import time

ROOT = pathlib.Path("/home/royal/.cache/cow-blood-spike")
GIT = "/usr/bin/git"
RUST = "/home/royal/.local/bin/cow-wt"
RUST_COPY = str(ROOT / "rust-target/release/cow-wt")
BLOOD = str(ROOT / "cow-blood")

name, phase, rounds, out_path = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4]
repo = ROOT / "repos" / name
wt_root = ROOT / "wt"
head = subprocess.check_output([GIT, "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()


def rust(binary):
    return lambda d, b: [binary, "add", str(repo), d, "--branch", b, "--ref", "HEAD"]


def blood(d, b):
    return [BLOOD, "add", str(repo), d, "--branch", b, "--ref", "HEAD"]


# Both tools share one cache: see share_seeds.py.
ARMS = {
    "stock": (lambda d, b: [GIT, "-C", str(repo), "worktree", "add", "--quiet", "-b", b, d, "HEAD"], None, {}),
    "rust": (rust(RUST), "cache-rust", {}),
    "rust-copy-index": (rust(RUST_COPY), "cache-rust", {}),
    "blood": (blood, "cache-rust", {}),
    "blood-copy-index": (blood, "cache-rust", {"COW_BLOOD_COPY_INDEX": "1"}),
}
if phase == "cold":
    ARMS = {k: ARMS[k] for k in ("stock", "rust", "blood")}


def cpu_busy():
    fields = [int(x) for x in open("/proc/stat").readline().split()[1:]]
    return sum(fields) - fields[3] - fields[4], sum(fields)


def wait_idle(cache):
    """Let a background warm finish so it never overlaps the next sample."""
    while subprocess.run(["pgrep", "-f", f"(warm-one|cow-blood warm).*{ROOT}"], capture_output=True).returncode == 0:
        time.sleep(0.05)


def one(arm, tag):
    build, cache, extra = ARMS[arm]
    dest, branch = str(wt_root / f"{name}-{arm}-{tag}-s{len(ARMS)}"), f"bench/{arm}-{tag}-s{len(ARMS)}"
    env = dict(os.environ, **extra)
    if cache:
        env["GIT_COW_CACHE_DIR"] = str(ROOT / (cache if phase == "hit" else f"cold-{name}-{arm}-{tag}"))
    os.sync()
    load = os.getloadavg()[0]
    b0, t0 = cpu_busy()
    start = time.perf_counter()
    done = subprocess.run(build(dest, branch), capture_output=True, text=True, env=env, stdin=subprocess.DEVNULL)
    created = time.perf_counter()
    status = subprocess.run([GIT, "-C", dest, "status", "--porcelain"], capture_output=True, text=True)
    end = time.perf_counter()
    b1, t1 = cpu_busy()
    if done.returncode or status.returncode or status.stdout:
        sys.exit(f"{arm} {tag} failed: {done.stderr} {status.stdout[:300]} {status.stderr}")
    mode = json.loads(done.stdout[done.stdout.index("{"):])["mode"] if cache else "stock"
    want = {"hit": "exact_hit", "cold": "plain_cache_miss"}[phase]
    if cache and mode != want:
        sys.exit(f"{arm} {tag}: expected {want}, tool said {mode}")
    got = subprocess.check_output([GIT, "-C", dest, "rev-parse", "HEAD"], text=True).strip()
    if got != head:
        sys.exit(f"{arm} {tag}: HEAD {got}")
    if phase == "cold" and cache:
        wait_idle(cache)
    return {
        "repo": name, "phase": phase, "arm": arm, "round": tag, "mode": mode, "worktree": dest,
        "create_ms": round((created - start) * 1000, 2), "status_ms": round((end - created) * 1000, 2),
        "total_ms": round((end - start) * 1000, 2), "load1": round(load, 2),
        "host_busy_pct": round(100 * (b1 - b0) / max(1, t1 - t0)),
    }


order = list(ARMS)
rng = random.Random(20261224)
with open(out_path, "a") as out:
    for r in range(rounds + 1):
        rng.shuffle(order)
        for arm in order:
            row = one(arm, f"{phase}{r}")
            row["warmup"] = r == 0
            out.write(json.dumps(row) + "\n")
            out.flush()
print("done", name, phase)
