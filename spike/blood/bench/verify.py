"""Checks every benchmarked worktree against a stock one. verify.py REPO_NAME RESULTS.jsonl...

Per worktree: clean status, clean `git fsck --connectivity-only`, expected HEAD, and a digest over every
path, type, mode and content equal to a stock worktree's. The commit-graph is ignored: the source clone's own
graph file names commits its object store no longer has, in stock worktrees too.
"""
import concurrent.futures
import hashlib
import json
import os
import pathlib
import subprocess
import sys

ROOT = pathlib.Path("/home/royal/.cache/cow-blood-spike")
GIT = "/usr/bin/git"


def digest(top):
    total = hashlib.sha256()
    files = 0
    for folder, dirs, names in os.walk(top):
        dirs.sort()
        links = [d for d in dirs if os.path.islink(os.path.join(folder, d))]
        for name in sorted(names + links):
            path = os.path.join(folder, name)
            rel = os.path.relpath(path, top)
            if rel == ".git":
                continue
            st = os.lstat(path)
            body = os.readlink(path).encode() if os.path.islink(path) else open(path, "rb").read()
            total.update(f"{rel}\0{st.st_mode:o}\0{hashlib.sha256(body).hexdigest()}\n".encode())
            files += 1
    return files, total.hexdigest()


def check(args):
    path, head = args

    def run(*a):
        return subprocess.run([GIT, "-C", path, *a], capture_output=True, text=True)

    status, fsck, got = run("status", "--porcelain"), run("-c", "core.commitGraph=false", "fsck", "--connectivity-only"), run("rev-parse", "HEAD")
    problems = []
    if status.returncode or status.stdout:
        problems.append("status")
    if fsck.returncode or [x for x in fsck.stderr.splitlines() + fsck.stdout.splitlines() if not x.startswith("dangling ")]:
        problems.append("fsck: " + (fsck.stderr + fsck.stdout)[:200])
    if got.stdout.strip() != head:
        problems.append("HEAD")
    return path, digest(path), problems


if __name__ == "__main__":
    name = sys.argv[1]
    rows = [json.loads(x) for f in sys.argv[2:] for x in open(f)]
    rows = [r for r in rows if r["repo"] == name]
    head = subprocess.check_output([GIT, "-C", str(ROOT / "repos" / name), "rev-parse", "HEAD"], text=True).strip()
    with concurrent.futures.ProcessPoolExecutor(4) as pool:
        results = list(pool.map(check, [(r["worktree"], head) for r in rows]))
    reference = next(d for (p, d, _), r in zip(results, rows) if r["arm"] == "stock")
    bad = [(p, pr, d == reference) for p, d, pr in results if pr or d != reference]
    print(json.dumps({"repo": name, "worktrees": len(rows), "files_each": reference[0], "bad": bad}))
    sys.exit(bool(bad))
