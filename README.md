# Spherical Cow

Copy-on-write (CoW) Git worktree CLI (`cow-wt`) in Rust for **Linux Btrfs**, **macOS APFS**, and **Windows ReFS 3.14+**, with built-in entrypoints for [T3 Code](https://github.com/pingdotgg/t3code)'s `t3.json` `worktreeLayout` (`create` / `remove`).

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

# CoW-clone ignored build caches (node_modules, target, .next, .turbo, etc.)
cow-wt copy-ignored /path/to/main-checkout /path/to/new-worktree

# Linux Btrfs only: deduplicate existing worktrees in-place via kernel FIDEDUPERANGE
cow-wt dedupe /path/to/worktrees

# Prune old seeds and pool slots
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
3. **Ignored cache directory list** (`src/fs_ops.rs`, `DEFAULT_CACHE_DIRS`): defaults to common JS/Rust/Python/Gradle cache directories for `cow-wt copy-ignored`.
4. **T3 Code layout conventions** (`src/engine.rs`, `t3_create` / `t3_remove`): tailored to T3 Code's `T3_WORKTREE_*` contract. Swap or add subcommands if you integrate with another agent harness or worktree manager.

## License

MIT. See [LICENSE](LICENSE).
