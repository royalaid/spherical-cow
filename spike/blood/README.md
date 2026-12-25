# Blood spike of cow-wt (Linux Btrfs)

A decision aid, not a tool to install. It answers whether porting `cow-wt` to Blood would make worktree
creation faster. Result: do not port for speed. The gain it shows on large repos comes from doing less index
work, and a small change to the Rust tool gets the same gain.

## Commands

    cow-blood warm <repo> [--ref <ref>]
    cow-blood add <repo> <dest> (--branch <new> [--ref <ref>] | --existing-branch <name>)
    cow-blood remove <repo> <dest> [--force]

Build with Blood 0.0.21, LLVM 20 or later and libbtrfsutil: `blood build cowblood.main --release -o cow-blood`.
`COW_BLOOD_COPY_INDEX=1` copies the seed's index instead of patching it. `COW_BLOOD_NO_WARM=1` stops a miss
from building a seed in the background.

## Files

- `btrfs.blood`: libbtrfsutil and ioctl through FFI
- `index.blood`: patches `st_dev` in a v2 index and re-hashes it
- `engine.blood`: seed, hit, fallback, remove
- `bench/bench.py`, `summary.py`, `verify.py`, `snap.py`, `proc_cost.py`, `share_seeds.py`: the measurements
- `bench/rust-copy-index.patch`: the Rust experiment, against b1a5b8d. Not production-ready: it skips the
  index validation on a hit that the current code does.
- `bench/results/`: raw samples. `confounded-separate-seeds/` is the first run, kept for the record only.

## Measurement notes

- Snapshot time differs up to 3x between seeds with identical content, whichever tool built them. Every hit
  arm therefore snapshots the same seed (`share_seeds.py`).
- A Btrfs snapshot commits the open transaction, so the volume is synced, untimed, before each sample.
- Stock Git compares `st_dev` only when built with `USE_STDEV`, so on Linux an unpatched copy of the seed's
  index is already clean. Checked with `diff-files` on Git 2.56.0. libgit2 and gitoxide were not checked.

## Not covered

Delta hits from a nearby seed, seed pruning, event log, `t3-create` / `t3-remove`, detached or forced or locked
adds, `copy-ignored`, the no-op hook router exception, relative paths, macOS and Windows.

## Versions measured

The installed `cow-wt` moved from 0.3.2 to 0.3.3 at 17:16 PST on 24 Dec 2026, before every reported run. The hit
path (`engine.rs`, `index.rs`, `platform.rs`) is the same in both. The traces and the confounded run began on
0.3.2. The Rust experiment was built from b1a5b8d (0.3.2).
