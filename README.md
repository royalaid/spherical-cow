# Spherical Cow

Fast, space-sharing Git worktrees for any repository, whatever language it is written in. `cow-wt` creates linked worktrees with the filesystem's copy-on-write (CoW) support on **Linux Btrfs**, **macOS APFS**, and **Windows ReFS 3.14+**, and has built-in entrypoints for [T3 Code](https://github.com/pingdotgg/t3code)'s `t3.json` `worktreeLayout` (`create` / `remove`).

> **Note: this is a one-off personal tool.**
>
> Spherical Cow (`cow-wt`) was built for one specific multi-OS workstation setup (Linux Btrfs, macOS APFS with separate code/worktree volumes, Windows 11 with a dedicated ReFS worktree volume, and T3 Code). Like a spherical cow in a vacuum, it makes simplifying assumptions tailored to that exact environment and is shared as-is as a working reference, not maintained as a general-purpose CLI with backwards-compatibility guarantees, issue triage, or support.
>
> **If you want to use it, please fork this repository and adapt it to your own setup** (your volume layout, cache directory defaults, Git hooks, ignored build cache list, and editor/agent wrapper).

## How it works

Each OS uses the fastest same-volume copy-on-write primitive available so new worktrees share 100% of unmodified data blocks on disk and finish in tens to hundreds of milliseconds instead of several to tens of seconds:

| OS / Filesystem | CoW primitive | Worktree creation path | Index handling |
| --- | --- | --- | --- |
| **Linux Btrfs** | `libbtrfsutil` unprivileged subvolume snapshot | O(1) snapshot from read-only seed + atomic swap | Patch `stat.dev` only via `gix-index` (zero per-file `lstat`) |
| **macOS APFS** | `clonefile(2)` (`CLONE_NOFOLLOW \| CLONE_NOOWNERCOPY`) | Same-volume 2-slot pre-cloned ready pool + O(1) atomic `rename(2)` (on-demand `clonefile` fallback if pool is empty) | Parallel `rayon` + `gix-index` restat once in background when filling the pool |
| **Windows ReFS 3.14+** | `reflink-copy` (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`) | Same-volume 2-slot pre-cloned ready pool + O(1) atomic `MoveFileExW` (parallel `reflink-copy` fallback if pool is empty) | Parallel `rayon` + `gix-index` restat (zeroed `dev`/`ino`, real `ctime`/`mtime`/`size`) once in background |

On macOS and Windows, `cow-wt` also detects when your target worktree directory lives on a **different volume** than your default cache directory (for example, a dedicated APFS code volume or a Windows ReFS Dev Drive / worktree volume mounted under a user folder) and automatically places `.cow-wt-cache` at that target volume's mount point so CoW clones and atomic renames stay strictly same-volume.

If a repository is ineligible (non-CoW filesystem, cross-volume target, LFS/smudge filters, sparse checkout, or an active `post-index-change` hook), `cow-wt add` falls back transparently to stock `git worktree add`.

## Measured results (~32,600-file, ~600 MiB repo)

Single-machine measurements against stock `git worktree add`:

| Platform | Stock `git worktree add` | `cow-wt` hit | Notes |
| --- | ---: | ---: | --- |
| **Linux Btrfs** | 1.12 - 2.07 s (+1.10 s index refresh) | **41 - 62 ms** (+52 - 56 ms refresh) | `0.00 B` exclusive extents (`btrfs filesystem du`) |
| **macOS APFS** | 6.11 s | **68 ms** (`pool_exact_hit`, 60.5 ms internal) | Async background `clonefile(2)` pool refill |
| **Windows ReFS 3.14** | 25.55 s (+1.15 s index refresh) | **353 ms** (+274 ms refresh, `pool_exact_hit`) | Async background `reflink-copy` pool refill on target ReFS volume |

## Building

Requires Rust 1.90+ (`edition = "2024"`).

- **Linux (Btrfs):** requires `libbtrfsutil` development/shared library (`btrfs-progs` on Arch/Fedora, `libbtrfsutil-dev` on Debian/Ubuntu).
- **macOS (APFS):** uses system `libc::clonefile` (no extra native libraries).
- **Windows (ReFS 3.14+):** uses Win32 `GetVolumePathNameW` / `GetVolumeInformationW` and `reflink-copy` (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`).

```sh
cargo build --release
```

Place the resulting `cow-wt` (or `cow-wt.exe`) binary on a directory in your non-login `PATH` (for example `~/.local/bin`, `/opt/homebrew/bin` on macOS, or `%USERPROFILE%\.local\bin` / `%USERPROFILE%\.cargo\bin` on Windows).

## Usage

```sh
# Inspect detected CoW backend, cache directory, seeds, and ready pool slots
cow-wt status

# Pre-warm seeds (and 2 ready pool slots on APFS/ReFS)
cow-wt warm /path/to/repo1 /path/to/repo2

# Create a linked worktree (falls back to stock git if ineligible)
cow-wt add /path/to/repo /path/to/new-worktree --branch feat/example --ref origin/main

# CoW-clone ignored build caches (node_modules, .next, .turbo, etc.)
# Cargo's target is not copied: Cargo can mistake another checkout's binary for an up-to-date one
# Uses single-syscall APFS clonefile(2) on macOS directories and parallel reflink-copy elsewhere
cow-wt copy-ignored /path/to/main-checkout /path/to/new-worktree

# Inspect logical vs deduplicated physical disk usage across worktrees and caches (CoW-aware)
cow-wt du /path/to/wt1 /path/to/wt2

# Linux Btrfs only: deduplicate existing worktrees in-place via kernel FIDEDUPERANGE
# Capped at 50 MiB/s, and pauses while the machine is stalled on disk (see `cow-wt dedupe --help`)
cow-wt dedupe /path/to/worktrees

# Prune old seeds and pool slots (and aged build store entries, if you use the optional store)
cow-wt prune --all
```

### T3 Code `t3.json` `worktreeLayout`

```json
{
  "worktreeLayout": {
    "create": "cow-wt t3-create",
    "remove": "cow-wt t3-remove"
  }
}
```

`cow-wt t3-create` reads `T3_PROJECT_ROOT`, `T3_WORKTREE_ROOT`, `T3_WORKTREE_PROJECT_PATH`, `T3_WORKTREE_BRANCH`, `T3_WORKTREE_BASE`, and `T3_WORKTREE_REPOSITORIES`, laying out the project root first and all selected nested repositories in parallel with `rayon`. `cow-wt t3-remove` cleans them up in reverse depth order.

## Environment variables

| Variable | Default | Purpose |
| --- | --- | --- |
| `GIT_COW_CACHE_DIR` | Auto-detected per OS / target volume | Override cache and pool directory |
| `GIT_COW_POOL_SIZE` | `2` (APFS / ReFS) | Number of pre-cloned ready pool slots per seed (`0` disables pooling) |
| `GIT_COW_MIN_FILES` | `500` | Minimum tracked file count before caching a repo (`warm --force` ignores this) |
| `GIT_COW_IGNORE_INDEX_HOOK` | unset | Set to `1` to bypass the `post-index-change` hook safety skip |
| `GIT_COW_REAL_GIT` | Auto-detected | Explicit path to the real `git` binary |

## Things you will probably want to tweak in your fork

Because this is a one-off tool tailored to one environment, here are the places most likely to differ in your setup:

1. **Default cache placement** (`src/platform.rs`, `cache_root_for_target`): on macOS and Windows, `cow-wt` checks `~/.t3/worktrees` (following symlinks) when choosing a default volume-local `.cow-wt-cache`. If you store worktrees elsewhere, adjust that default or set `GIT_COW_CACHE_DIR`.
2. **Hook router exclusions** (`src/engine.rs`, `has_real_index_hook`): includes a helper for `workspace-hooks` shims that wrap an optional `previous` hooks directory. Replace or remove it to match your own Git hooks setup, or set `GIT_COW_IGNORE_INDEX_HOOK=1`.
3. **Ignored cache directory list** (`src/fs_ops.rs`, `DEFAULT_CACHE_DIRS`): defaults to common JS/Python/Gradle cache directories for `cow-wt copy-ignored`.
4. **T3 Code layout conventions** (`src/engine.rs`, `t3_create` / `t3_remove`): tailored to T3 Code's `T3_WORKTREE_*` contract. Swap or add subcommands if you integrate with another agent harness or worktree manager.

## Optional: Cargo and C/C++ build store (frozen)

`cow-wt` also carries a compiler cache for Rust, C and C++ builds. It is separate from the worktree features, off unless you opt in, and frozen: it gets fixes, not new features. `cow-wt cargo` turns on the Rust cache and, on Unix, the C/C++ object cache; setting `RUSTC_WRAPPER=cow-wt` yourself turns on the Rust cache only.

```sh
# Run stock Cargo (LLVM rustc) with cow-wt's CoW content-addressed build store + C/C++ object cache
cow-wt cargo build --release
cow-wt cargo check
cow-wt cargo test

# Or opt in directly through Cargo's RUSTC_WRAPPER
RUSTC_WRAPPER=cow-wt cargo build

# Inspect, verify/quarantine, or LRU garbage-collect the build store
cow-wt store status
cow-wt store verify [--dry-run]
cow-wt store gc --max-age-days 30 --max-size 4G
```

Inspired by [Forge](https://github.com/0xtlt/forge)'s build store, `cow-wt` wraps stock `rustc` / `clippy-driver` (keeping LLVM codegen, `rust-toolchain.toml`, and Windows MSVC support intact) and shares compiled units across git worktrees through a same-volume content-addressed store under `<cache-root>/build-store/v1`:

- **True CoW on all 3 filesystems:** blobs are cloned in and out via APFS `clonefile(2)`, Linux Btrfs/XFS `FICLONE`, or Windows ReFS `FSCTL_DUPLICATE_EXTENTS_TO_FILE`, placed automatically on the target worktree's volume.
- **Workspace & `OUT_DIR` path relocation:** normalizes workspace roots to `/cow-workspace` via `--remap-path-prefix`, rewrites `.d` dep-info and Cargo JSON diagnostics on hit, and skips cross-checkout sharing if a crate reads `env!("CARGO_MANIFEST_DIR")` or embeds the checkout path in its output.
- **First-build dev caching:** strips `-C incremental` only on the first build into a fresh `target/` directory so new worktrees hit/populate the store immediately while subsequent edits keep normal Cargo incremental builds.
- **`check` / `clippy` caching:** caches metadata-only `.rmeta` units and replays compiler warnings verbatim on hit.
- **Built-in C/C++ object cache (Unix):** intercepts `cc`/`c++`/`clang`/`clang++`/`gcc`/`g++` single-TU compiles in build scripts (deferring to `ccache` when installed), keyed by compiler identity + flags + `-E -P` preprocessed source.
- **Hardening & maintenance:** `0700`/`0600` permissions, `O_NOFOLLOW` reads, SHA-256 verification before restore, `cow-wt store verify` (quarantines corrupt/stray files and exits 1), and `cow-wt store gc` (age + `--max-size` LRU eviction).

| Variable | Default | Purpose |
| --- | --- | --- |
| `COW_WT_STORE_DIR` | `<cache-root>/build-store/v1` | Override the CoW build store directory |
| `COW_WT_STORE` | `1` | Set to `0` to bypass the `RUSTC_WRAPPER` store |
| `COW_WT_RELOCATE_WORKSPACE` | `1` | Set to `0` to disable `--remap-path-prefix` workspace relocation |
| `COW_WT_NATIVE_CACHE` | auto | `0` disables the C/C++ object cache; `1` forces built-in cache over `ccache` |
| `COW_WT_STORE_VERIFY` | unset | Set to `1` to quarantine corrupt blobs immediately on restore |
| `COW_WT_VERBOSE` | unset | Set to `1` for store skip diagnostics on stderr |

## License

MIT. See [LICENSE](LICENSE).
