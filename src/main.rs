mod engine;
mod fs_ops;
mod index;
mod platform;

use clap::{Parser, Subcommand};
use engine::{AddOptions, BranchMode};
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "cow-wt",
    version,
    about = "Cross-platform copy-on-write Git worktree manager (Linux Btrfs, macOS APFS pool, Windows ReFS pool, T3 worktreeLayout)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Create a linked Git worktree using a CoW seed or pre-cloned pool (or stock Git fallback)
    Add {
        /// Path to source Git repository
        repo: PathBuf,
        /// Target worktree path
        dest: PathBuf,
        /// Create a new branch (-b)
        #[arg(short = 'b', long = "branch", conflicts_with_all = ["force_branch", "detach", "existing_branch"])]
        branch: Option<String>,
        /// Create or reset a branch (-B)
        #[arg(short = 'B', long = "force-branch", conflicts_with_all = ["branch", "detach", "existing_branch"])]
        force_branch: Option<String>,
        /// Check out an existing branch
        #[arg(long = "existing-branch", conflicts_with_all = ["branch", "force_branch", "detach"])]
        existing_branch: Option<String>,
        /// Create a detached HEAD worktree
        #[arg(short = 'd', long = "detach")]
        detach: bool,
        /// Base commit/ref (default: HEAD)
        #[arg(long = "ref", default_value = "HEAD")]
        ref_name: String,
        /// Lock the worktree after creation
        #[arg(long)]
        lock: bool,
        /// Lock reason
        #[arg(long)]
        reason: Option<String>,
        /// Suppress Git progress output
        #[arg(short, long)]
        quiet: bool,
        /// Also CoW-clone ignored build cache dirs (node_modules, target, etc.) via reflink-copy
        #[arg(long)]
        copy_ignored: bool,
        /// Override ignored cache dir names for --copy-ignored
        #[arg(long = "dir")]
        dirs: Vec<String>,
    },
    /// T3 Code t3.json worktreeLayout.create entrypoint (reads T3_WORKTREE_* env vars)
    T3Create {
        /// Also CoW-clone ignored build caches into nested repos
        #[arg(long)]
        copy_ignored: bool,
    },
    /// T3 Code t3.json worktreeLayout.remove entrypoint (reads T3_WORKTREE_* env vars)
    T3Remove,
    /// Pre-warm CoW checkout seeds (and ready pool slots on APFS/ReFS) for one or more repositories
    Warm {
        /// Repository paths to warm
        #[arg(required = true)]
        repos: Vec<PathBuf>,
        /// Ref to warm (default: HEAD; also warms origin/main when different)
        #[arg(long = "ref", default_value = "HEAD")]
        ref_name: String,
        /// Optional target worktree directory/volume hint (e.g. %USERPROFILE%\.t3\worktrees on Windows)
        #[arg(long = "target-dir")]
        target_dir: Option<PathBuf>,
        /// Ignore GIT_COW_MIN_FILES threshold
        #[arg(long)]
        force: bool,
    },
    /// Internal single-repo non-blocking background warmer
    #[command(hide = true)]
    WarmOne {
        repo: PathBuf,
        #[arg(long = "ref", default_value = "HEAD")]
        ref_name: String,
        #[arg(long = "cache-dir")]
        cache_dir: Option<PathBuf>,
    },
    /// Internal non-blocking background pool refiller (macOS APFS / Windows ReFS)
    #[command(hide = true)]
    RefillPool {
        #[arg(long = "cache-dir")]
        cache_dir: PathBuf,
        #[arg(long = "bucket")]
        bucket: PathBuf,
        #[arg(long = "tree")]
        tree: String,
        #[arg(long = "fp")]
        fp: String,
    },
    /// CoW-clone ignored build caches (node_modules, target, .next, etc.) via reflink-copy
    CopyIgnored {
        src: PathBuf,
        dst: PathBuf,
        #[arg(long = "dir")]
        dirs: Vec<String>,
    },
    /// Deduplicate existing files in-place on Linux Btrfs via kernel FIDEDUPERANGE
    Dedupe {
        #[arg(required = true)]
        roots: Vec<PathBuf>,
        /// Minimum file size in bytes (default: 16384)
        #[arg(long, default_value_t = 16384)]
        min_size: u64,
        /// Report what would be deduplicated without calling FIDEDUPERANGE
        #[arg(long)]
        dry_run: bool,
    },
    /// Show filesystem CoW backend readiness, cached seeds, pool slots, and shim state
    Status {
        /// Optional target worktree directory/volume hint
        #[arg(long = "target-dir")]
        target_dir: Option<PathBuf>,
    },
    /// Prune stale or abandoned cache seeds and pool slots
    Prune {
        #[arg(long)]
        all: bool,
        /// Optional target worktree directory/volume hint
        #[arg(long = "target-dir")]
        target_dir: Option<PathBuf>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let res: Result<(), String> = match cli.command {
        Commands::Add {
            repo,
            dest,
            branch,
            force_branch,
            existing_branch,
            detach,
            ref_name,
            lock,
            reason,
            quiet,
            copy_ignored,
            dirs,
        } => {
            let branch_mode = if let Some(b) = existing_branch {
                BranchMode::Existing(b)
            } else if let Some(b) = branch {
                BranchMode::Create {
                    branch: b,
                    start_ref: ref_name,
                    force: false,
                }
            } else if let Some(b) = force_branch {
                BranchMode::Create {
                    branch: b,
                    start_ref: ref_name,
                    force: true,
                }
            } else if detach {
                BranchMode::Detach(ref_name)
            } else {
                BranchMode::Detach(ref_name)
            };
            let opts = AddOptions {
                branch_mode,
                lock,
                lock_reason: reason,
                quiet,
                copy_ignored,
                copy_ignored_dirs: dirs,
            };
            engine::add_worktree(&repo, &dest, &opts)
                .map(|r| println!("{}", serde_json::to_string_pretty(&r).unwrap()))
                .map_err(|e| e.to_string())
        }
        Commands::T3Create { copy_ignored } => engine::t3_create(copy_ignored)
            .map(|reports| {
                eprintln!(
                    "cow-wt t3-create: laid out {} checkout(s)",
                    reports.len()
                );
            })
            .map_err(|e| e.to_string()),
        Commands::T3Remove => engine::t3_remove().map_err(|e| e.to_string()),
        Commands::Warm {
            repos,
            ref_name,
            target_dir,
            force,
        } => {
            let cache_dir = engine::cache_root(target_dir.as_deref());
            let mut results = Vec::new();
            for repo in repos {
                let canon = platform::clean_canonicalize(&repo);
                let mut refs = vec![ref_name.clone()];
                if ref_name == "HEAD" {
                    let mut c1 = std::process::Command::new(engine::real_git_bin());
                    c1.current_dir(&canon).args(["rev-parse", "HEAD^{tree}"]);
                    platform::configure_quiet_cmd(&mut c1);
                    let h = c1.output().ok();

                    let mut c2 = std::process::Command::new(engine::real_git_bin());
                    c2.current_dir(&canon)
                        .args(["rev-parse", "origin/main^{tree}"]);
                    platform::configure_quiet_cmd(&mut c2);
                    let om = c2.output().ok();

                    if let (Some(ho), Some(omo)) = (h, om) {
                        if ho.status.success() && omo.status.success() && ho.stdout != omo.stdout {
                            refs.push("origin/main".to_string());
                        }
                    }
                }
                for r in refs {
                    results.push(engine::build_seed(&canon, &r, &cache_dir, force, false));
                }
            }
            println!("{}", serde_json::to_string_pretty(&results).unwrap());
            Ok(())
        }
        Commands::WarmOne {
            repo,
            ref_name,
            cache_dir,
        } => {
            let canon = platform::clean_canonicalize(&repo);
            let cdir = cache_dir.unwrap_or_else(|| engine::cache_root(None));
            let _ = engine::build_seed(&canon, &ref_name, &cdir, false, true);
            Ok(())
        }
        Commands::RefillPool {
            cache_dir,
            bucket,
            tree,
            fp,
        } => {
            let _ = engine::fill_pool_for_seed(&cache_dir, &bucket, &tree, &fp, true);
            Ok(())
        }
        Commands::CopyIgnored { src, dst, dirs } => fs_ops::copy_ignored_caches(&src, &dst, &dirs)
            .map(|r| println!("{}", serde_json::to_string_pretty(&r).unwrap()))
            .map_err(|e| e.to_string()),
        Commands::Dedupe {
            roots,
            min_size,
            dry_run,
        } => fs_ops::dedupe_trees(&roots, min_size, dry_run)
            .map(|r| println!("{}", serde_json::to_string_pretty(&r).unwrap()))
            .map_err(|e| e.to_string()),
        Commands::Status { target_dir } => {
            let root = engine::cache_root(target_dir.as_deref());
            let kind = platform::backend_kind(&root);
            let shim_path = platform::user_home_dir().join(".local").join("bin").join("git");
            let legacy_shim = fs::read(&shim_path)
                .map(|b| {
                    b.windows(b"GIT_COW_WORKTREE_SHIM_V1".len())
                        .any(|w| w == b"GIT_COW_WORKTREE_SHIM_V1")
                })
                .unwrap_or(false);
            let mut buckets = Vec::new();
            if let Ok(rd) = fs::read_dir(&root) {
                let mut children: Vec<_> = rd.flatten().filter(|e| e.path().is_dir()).collect();
                children.sort_by_key(|e| e.file_name());
                for child in children {
                    let entries = engine::list_cache_entries(&child.path());
                    if entries.is_empty() {
                        continue;
                    }
                    buckets.push(serde_json::json!({
                        "key": child.file_name().to_string_lossy(),
                        "common_dir": entries[0].meta.common_dir,
                        "entries": entries.iter().map(|e| {
                            let mut row = serde_json::json!({
                                "tree": &e.tree[..12],
                                "fingerprint": e.fingerprint,
                                "file_count": e.meta.file_count,
                                "build_ms": e.meta.build_ms,
                            });
                            if kind.uses_pool() {
                                row["pool_ready"] = serde_json::json!(
                                    engine::count_ready_pool_slots(&child.path(), &e.tree, &e.fingerprint)
                                );
                            }
                            row
                        }).collect::<Vec<_>>(),
                    }));
                }
            }
            let out = serde_json::json!({
                "binary": std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned()),
                "cache_dir": root.to_string_lossy(),
                "backend": kind.as_str(),
                "btrfs": kind == platform::BackendKind::Btrfs,
                "pool_enabled": kind.uses_pool(),
                "pool_target_size": if kind.uses_pool() { engine::pool_target_size() } else { 0 },
                "min_files": engine::min_files_threshold(),
                "legacy_git_shim_installed": legacy_shim,
                "buckets": buckets,
            });
            println!("{}", serde_json::to_string_pretty(&out).unwrap());
            Ok(())
        }
        Commands::Prune { all, target_dir } => {
            let root = engine::cache_root(target_dir.as_deref());
            let mut removed = Vec::new();
            if let Ok(rd) = fs::read_dir(&root) {
                for child in rd.flatten() {
                    let p = child.path();
                    if !p.is_dir() {
                        continue;
                    }
                    if all {
                        if let Ok(inner) = fs::read_dir(&p) {
                            for item in inner.flatten() {
                                platform::remove_subvol_or_tree(&item.path());
                            }
                        }
                        platform::remove_subvol_or_tree(&p);
                        removed.push(p.to_string_lossy().into_owned());
                    } else {
                        engine::prune_bucket(&p);
                    }
                }
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({ "pruned": true, "removed": removed }))
                    .unwrap()
            );
            Ok(())
        }
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("cow-wt: {msg}");
            ExitCode::FAILURE
        }
    }
}
