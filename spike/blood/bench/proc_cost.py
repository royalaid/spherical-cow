"""Median cost of the child processes a hit pays for. Read-only. Usage: proc_cost.py REPO [EXTRA_BIN...]"""
import statistics
import subprocess
import sys
import time

repo = sys.argv[1]
GIT = "/usr/bin/git"
COMMANDS = [
    ["/bin/true"],
    [GIT, "--version"],
    [GIT, "-C", repo, "rev-parse", "HEAD"],
    [GIT, "-C", repo, "var", "GIT_ATTR_SYSTEM"],
    [GIT, "-C", repo, "config", "--null", "--get-regexp", "^core"],
    [GIT, "-C", repo, "show-ref", "--verify", "--quiet", "refs/heads/none"],
    [GIT, "-C", repo, "hook", "run", "--ignore-missing", "post-checkout"],
] + [[b, "--version"] for b in sys.argv[2:]]

for command in COMMANDS:
    samples = []
    for _ in range(40):
        start = time.perf_counter()
        subprocess.run(command, capture_output=True, check=False)
        samples.append((time.perf_counter() - start) * 1000)
    print(f"{statistics.median(samples):6.2f} ms  {' '.join(command).replace(repo, 'REPO')}")
