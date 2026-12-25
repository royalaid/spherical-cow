# Spherical Cow (`cow-wt`)

Cross-platform copy-on-write Git worktree manager for any repository, on Linux Btrfs, macOS APFS, and Windows ReFS. The Cargo and C/C++ build store is optional and frozen: fix bugs there, add no features.

## Development & Verification

- Single crate, Rust 1.90+, `edition = "2024"`.
- Run tests: `cargo test` (on Btrfs / APFS / ReFS this exercises real CoW snapshots/clones, `cow-wt du` extent accounting, `cow-wt cargo` cross-worktree build store + `check` replay + `CARGO_MANIFEST_DIR` guard + `store verify/gc`, and Unix C/C++ native object caching).
- Run lints: `cargo clippy --all-targets`.

## Rollout

1. **PR & review.** Open a PR against `royalaid/spherical-cow` `main`, run cross-family `sol-loop` on the PR head, and record the review with `python3 ~/git/harbor/tools/reviewed_head.py -R royalaid/spherical-cow record <PR> --head <sha> --round <N> --verdict approve --reviewer <model>`.
2. **Merge.** Verify `reviewed_head.py -R royalaid/spherical-cow check <PR> --checkout /home/royal/git/spherical-cow` exits 0, then squash-merge with `--match-head-commit <checked-head> --delete-branch`.
3. **Release.** Tag `v<version>` matching `Cargo.toml` on the merged `main` commit and publish a GitHub Release (`gh release create v<version> -R royalaid/spherical-cow`).
4. **Install on every fleet host.** Discover hosts from Harbor's registry (`python3 ~/.harbor/current/tools/rollout_state.py hosts`), pull `main`, run `cargo test` and `cargo build --release`, and install the binary into `~/.local/bin/cow-wt` (Unix) or `%USERPROFILE%\.local\bin\cow-wt.exe` (Windows, plus `%USERPROFILE%\.cargo\bin\cow-wt.exe` if present).
5. **Verify.** Confirm `cow-wt --version` prints `<version>` and `cow-wt status` reports the host's native CoW backend (`btrfs` / `apfs` / `refs`) and `build_store` stats on every awake host.
