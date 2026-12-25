//! Core copy-on-write worktree engine (Linux Btrfs, macOS APFS pool, Windows ReFS pool)
//! and T3 `worktreeLayout` runner.

use crate::platform::{self, BackendKind};
use crate::{fs_ops, index};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_MIN_FILES: usize = 500;
pub const DEFAULT_POOL_SIZE: usize = 2;
pub const KEEP_PER_REPO: usize = 3;
pub const MAX_DELTA_FILES: usize = 500;
pub const REFRESH_SEED_AFTER_DELTA: usize = 25;
pub const ABANDONED_AGE_SECS: u64 = 600;
pub const NULL_OID: &str = "0000000000000000000000000000000000000000";

const CHECKOUT_CONFIG_REGEX: &str = r"^(core\.(autocrlf|eol|symlinks|safecrlf|checkroundtripencoding|precomposeunicode|ignorecase|filemode|attributesfile|sparsecheckout)|filter\.|lfs\.|extensions\.|submodule\.recurse)";

const CACHE_INDEX_CONFIG: &[&str] = &[
    "index.version=2",
    "index.skipHash=false",
    "core.splitIndex=false",
    "core.untrackedCache=false",
    "core.fsmonitor=false",
    "core.sparseCheckout=false",
    "core.hooksPath=/dev/null",
    "checkout.workers=0",
    "submodule.recurse=false",
];

pub fn real_git_bin() -> String {
    platform::real_git_bin()
}

pub fn cache_root(target_hint: Option<&Path>) -> PathBuf {
    platform::cache_root_for_target(target_hint)
}

pub fn min_files_threshold() -> usize {
    env::var("GIT_COW_MIN_FILES")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_MIN_FILES)
}

pub fn pool_target_size() -> usize {
    env::var("GIT_COW_POOL_SIZE")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_POOL_SIZE)
}

fn git_cmd(cwd: &Path, args: &[&str], keep_trace2: bool) -> Command {
    let mut cmd = Command::new(real_git_bin());
    cmd.current_dir(cwd).args(args);
    cmd.env("GIT_COW_WORKTREE", "0");
    platform::configure_quiet_cmd(&mut cmd);
    if !keep_trace2 {
        for (k, _) in env::vars() {
            if k.starts_with("GIT_TRACE2") {
                cmd.env_remove(k);
            }
        }
    }
    cmd
}

fn run_git(cwd: &Path, args: &[&str]) -> io::Result<Output> {
    git_cmd(cwd, args, false).output()
}

fn run_git_with_env(
    cwd: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    stdin_bytes: Option<&[u8]>,
) -> io::Result<Output> {
    let mut cmd = git_cmd(cwd, args, false);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    // Feed stdin while reading output: `git check-attr --stdin` answers as it reads, so writing
    // everything first deadlocks once both pipes are full.
    let stdin = child.stdin.take();
    std::thread::scope(|scope| {
        if let (Some(mut sin), Some(data)) = (stdin, stdin_bytes) {
            scope.spawn(move || {
                use std::io::Write;
                let _ = sin.write_all(data);
            });
        }
        child.wait_with_output()
    })
}

fn is_hex40(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[derive(Debug, Clone)]
pub struct RepoDesc {
    pub common_dir: PathBuf,
    pub index_hook: PathBuf,
    pub commit: String,
    pub tree: String,
    pub bucket: PathBuf,
}

pub fn describe_repo(cwd: &Path, ref_name: &str, cache_dir: &Path) -> Option<RepoDesc> {
    let commit_spec = format!("{ref_name}^{{commit}}");
    let tree_spec = format!("{ref_name}^{{tree}}");
    let out = run_git(
        cwd,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
            "--show-object-format",
            "--git-path",
            "hooks/post-index-change",
            &commit_spec,
            &tree_spec,
        ],
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    if lines.len() != 5 {
        return None;
    }
    let common_raw = PathBuf::from(lines[0]);
    let obj_format = lines[1];
    let hook_raw = PathBuf::from(lines[2]);
    let commit = lines[3].to_string();
    let tree = lines[4].to_string();
    if obj_format != "sha1" || !is_hex40(&commit) || !is_hex40(&tree) {
        return None;
    }
    let common_dir = platform::clean_canonicalize(&common_raw);
    let repo_key = sha256_hex(common_dir.to_string_lossy().as_bytes())[..16].to_string();
    let index_hook = if hook_raw.is_absolute() {
        hook_raw
    } else {
        cwd.join(hook_raw)
    };
    let bucket = cache_dir.join(&repo_key);
    Some(RepoDesc {
        common_dir,
        index_hook,
        commit,
        tree,
        bucket,
    })
}

/// True for the `post-index-change` shim written by `workspace.py`, in both wordings it has used:
/// `workspace.py hook post-index-change "$@"` and, through `auspex hook-gate`,
/// `workspace.py post-index-change "$@"`.
fn is_workspace_router_shim(body: &str) -> bool {
    let mut commands = body
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'));
    let (Some(command), None) = (commands.next(), commands.next()) else {
        return false;
    };
    let Some(rest) = command.strip_suffix("post-index-change \"$@\"") else {
        return false;
    };
    let rest = rest.trim_end();
    let rest = rest.strip_suffix(" hook").unwrap_or(rest).trim_end();
    // A second command on the same line could be a real hook, so allow no shell operators.
    command.starts_with("exec ")
        && !rest.contains([';', '&', '|', '<', '>', '$', '`'])
        && rest.trim_end_matches(['\'', '"']).ends_with("workspace.py")
}

/// True when a real executable `post-index-change` hook exists (ignoring no-op hook routers).
pub fn has_real_index_hook(hook_path: &Path) -> bool {
    if env::var("GIT_COW_IGNORE_INDEX_HOOK")
        .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"))
        .unwrap_or(false)
    {
        return false;
    }
    if !platform::is_executable_file(hook_path) {
        return false;
    }
    if hook_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        == Some("workspace-hooks")
    {
        let settings_file = hook_path.parent().unwrap().join("settings.json");
        if let (Ok(body), Ok(settings_raw)) = (
            fs::read_to_string(hook_path),
            fs::read_to_string(&settings_file),
        ) {
            if is_workspace_router_shim(&body) {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&settings_raw) {
                    let prev = val.get("previous").and_then(|v| v.as_str()).unwrap_or("");
                    if prev.is_empty() {
                        return false;
                    }
                    let prev_path = Path::new(prev);
                    let prev_hook = if prev_path.is_absolute() {
                        prev_path.join("post-index-change")
                    } else if let Some(primary) = val.get("primary").and_then(|v| v.as_str()) {
                        Path::new(primary).join(prev_path).join("post-index-change")
                    } else {
                        return true;
                    };
                    return platform::is_executable_file(&prev_hook);
                }
            }
        }
    }
    true
}

fn is_git_false(v: &str) -> bool {
    matches!(v.to_ascii_lowercase().as_str(), "false" | "no" | "off" | "0")
}

pub fn compute_fingerprint(cwd: &Path, common_dir: &Path) -> Option<String> {
    let out = run_git(
        cwd,
        &["config", "--null", "--get-regexp", CHECKOUT_CONFIG_REGEX],
    )
    .ok()?;
    let code = out.status.code().unwrap_or(2);
    if code != 0 && code != 1 {
        return None;
    }
    let config = if code == 0 {
        String::from_utf8_lossy(&out.stdout).into_owned()
    } else {
        String::new()
    };

    let mut pairs: Vec<(&str, &str)> = Vec::new();
    for item in config.split('\0').filter(|s| !s.is_empty()) {
        if let Some((k, v)) = item.split_once('\n') {
            pairs.push((k, v));
        } else {
            pairs.push((item, ""));
        }
    }
    let last_val = |key: &str| -> Option<&str> {
        pairs.iter().rev().find(|(k, _)| *k == key).map(|(_, v)| *v)
    };

    if let Some(v) = last_val("core.sparsecheckout") {
        if !is_git_false(v) {
            return None;
        }
    }
    if let Some(v) = last_val("submodule.recurse") {
        if !is_git_false(v) {
            return None;
        }
    }

    let home = platform::user_home_dir();
    let attr_file = match last_val("core.attributesfile") {
        Some(raw) => {
            let expanded = if let Some(rest) = raw.strip_prefix("~/") {
                home.join(rest)
            } else {
                PathBuf::from(raw)
            };
            if !expanded.is_absolute() {
                return None;
            }
            Some(expanded)
        }
        None => None,
    };

    let sys_attr = run_git(cwd, &["var", "GIT_ATTR_SYSTEM"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let xdg = env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));

    let mut attr_paths = Vec::new();
    if let Some(p) = sys_attr {
        attr_paths.push(p);
    }
    attr_paths.push(common_dir.join("info").join("attributes"));
    attr_paths.push(attr_file.unwrap_or_else(|| xdg.join("git").join("attributes")));

    let mut hasher = Sha256::new();
    hasher.update(config.as_bytes());
    for p in attr_paths {
        hasher.update([0u8]);
        if let Ok(bytes) = fs::read(p) {
            hasher.update(bytes);
        }
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Some(hex)
}

fn names_filter(attr_stdout: &[u8]) -> bool {
    let mut idx = 0usize;
    for field in attr_stdout.split(|&b| b == 0) {
        if idx % 3 == 1 && field == b"filter" {
            return true;
        }
        idx += 1;
    }
    false
}

fn tree_uses_filter(cwd: &Path, bucket: &Path, tree: &str) -> bool {
    let tmp_index = bucket.join(format!(
        ".attr-idx-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..10]
    ));
    let idx_str = tmp_index.to_string_lossy().into_owned();
    let res = (|| -> bool {
        let mut args: Vec<&str> = Vec::new();
        for s in CACHE_INDEX_CONFIG {
            args.push("-c");
            args.push(s);
        }
        args.push("read-tree");
        args.push(tree);
        let Ok(r1) = run_git_with_env(cwd, &args, &[("GIT_INDEX_FILE", &idx_str)], None) else {
            return true;
        };
        if !r1.status.success() {
            return true;
        }
        let Ok(r2) = run_git_with_env(cwd, &["ls-files", "-z"], &[("GIT_INDEX_FILE", &idx_str)], None)
        else {
            return true;
        };
        if !r2.status.success() {
            return true;
        }
        if r2.stdout.is_empty() {
            return false;
        }
        let Ok(r3) = run_git_with_env(
            cwd,
            &["check-attr", "--cached", "--all", "-z", "--stdin"],
            &[("GIT_INDEX_FILE", &idx_str)],
            Some(&r2.stdout),
        ) else {
            return true;
        };
        !r3.status.success() || names_filter(&r3.stdout)
    })();
    let _ = fs::remove_file(&tmp_index);
    res
}

fn files_use_filter(worktree: &Path, files: &[String]) -> bool {
    if files.is_empty() {
        return false;
    }
    let mut stdin = Vec::new();
    for f in files {
        stdin.extend_from_slice(f.as_bytes());
        stdin.push(0);
    }
    match run_git_with_env(
        worktree,
        &["check-attr", "--all", "-z", "--stdin"],
        &[],
        Some(&stdin),
    ) {
        Ok(out) => !out.status.success() || names_filter(&out.stdout),
        Err(_) => true,
    }
}

fn tree_file_count(cwd: &Path, tree: &str) -> Option<usize> {
    let out = run_git(cwd, &["ls-tree", "-r", "--name-only", "-z", tree]).ok()?;
    if !out.status.success() {
        return None;
    }
    Some(out.stdout.iter().filter(|&&b| b == 0).count())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeedMeta {
    pub tree: String,
    pub commit: String,
    pub fingerprint: String,
    pub file_count: usize,
    pub built_sec: u64,
    pub common_dir: String,
    pub created_at: f64,
    pub build_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolSlotMeta {
    pub tree: String,
    pub fingerprint: String,
    pub built_sec: u64,
    pub created_at: f64,
    pub build_ms: f64,
}

#[derive(Debug, Clone)]
pub struct CacheEntry {
    pub path: PathBuf,
    pub tree: String,
    pub fingerprint: String,
    pub mtime: SystemTime,
    pub meta: SeedMeta,
}

pub fn list_cache_entries(bucket: &Path) -> Vec<CacheEntry> {
    let Ok(rd) = fs::read_dir(bucket) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some((tree, fp)) = name_str.split_once('-') else {
            continue;
        };
        if !is_hex40(tree) || fp.len() != 16 {
            continue;
        }
        let dir = entry.path();
        if !dir.join("files").is_dir() || !dir.join("index").is_file() {
            continue;
        }
        let Ok(meta_raw) = fs::read_to_string(dir.join("meta.json")) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<SeedMeta>(&meta_raw) else {
            continue;
        };
        let mtime = fs::metadata(&dir)
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        out.push(CacheEntry {
            path: dir,
            tree: tree.to_string(),
            fingerprint: fp.to_string(),
            mtime,
            meta,
        });
    }
    out.sort_by(|a, b| b.mtime.cmp(&a.mtime));
    out
}

fn pool_dir_for(bucket: &Path, tree: &str, fp: &str) -> PathBuf {
    bucket.join("pool").join(format!("{tree}-{fp}"))
}

pub fn count_ready_pool_slots(bucket: &Path, tree: &str, fp: &str) -> usize {
    let dir = pool_dir_for(bucket, tree, fp);
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    rd.flatten()
        .filter(|e| {
            let name = e.file_name();
            let s = name.to_string_lossy();
            s.starts_with("ready-")
                && e.path().join("files").is_dir()
                && e.path().join("index").is_file()
        })
        .count()
}

fn wait_past_second(built_sec: u64) {
    let now_f = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let wait = (built_sec as f64 + 1.05) - now_f;
    if wait > 0.0 && wait < 2.0 {
        std::thread::sleep(Duration::from_secs_f64(wait));
    }
}

fn pool_lock_path(bucket: &Path) -> PathBuf {
    bucket.join(".pool.lock")
}

/// Shared/exclusive lifecycle lock coordinating `claim_pool_slot` (shared, sub-ms) against
/// `prune_bucket` discarding pool directories (nonblocking exclusive), without blocking foreground
/// claims behind background `fill_pool_for_seed` clones.
fn pool_lifecycle_lock_path(bucket: &Path) -> PathBuf {
    bucket.join(".pool-lifecycle.lock")
}

fn claim_lock_path(pdir: &Path, slot_id: &str) -> PathBuf {
    pdir.join(format!(".claim-{slot_id}.lock"))
}

fn has_active_pool_claim(pdir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(pdir) else {
        return false;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let sname = name.to_string_lossy();
        if let Some(slot_id) = sname.strip_prefix(".claimed-") {
            let lpath = claim_lock_path(pdir, slot_id);
            match platform::FileLock::lock(&lpath, true) {
                Ok(Some(_)) => {}
                // Held by a live checkout (or uncheckable): treat as active.
                Ok(None) | Err(_) => return true,
            }
        }
    }
    false
}

fn reap_orphaned_pool_slots(pdir: &Path) {
    let now = SystemTime::now();
    let Ok(rd) = fs::read_dir(pdir) else {
        return;
    };
    let mut stray_locks: Vec<(String, PathBuf)> = Vec::new();
    for slot in rd.flatten() {
        let name = slot.file_name();
        let sname = name.to_string_lossy();
        if sname.starts_with(".building-") || sname.contains(".trash-") {
            platform::remove_subvol_or_tree(&slot.path());
        } else if let Some(slot_id) = sname.strip_prefix(".claimed-") {
            let lpath = claim_lock_path(pdir, slot_id);
            if lpath.exists() {
                // New-style claim protected by sibling `.claim-<slot_id>.lock`: if we can acquire
                // it nonblockingly, no live checkout owns this slot and it can be reaped safely.
                if let Ok(Some(guard)) = platform::FileLock::lock(&lpath, true) {
                    platform::remove_subvol_or_tree(&slot.path());
                    drop(guard);
                    let _ = fs::remove_file(&lpath);
                }
            } else if let Ok(m) = slot.metadata().and_then(|m| m.modified()) {
                // Legacy pre-v0.3.2 `.claimed-*` without a sibling lock file: reap only after age.
                if now.duration_since(m).unwrap_or_default().as_secs() > ABANDONED_AGE_SECS {
                    platform::remove_subvol_or_tree(&slot.path());
                }
            }
        } else if let Some(rest) = sname.strip_prefix(".claim-") {
            if let Some(slot_id) = rest.strip_suffix(".lock") {
                stray_locks.push((slot_id.to_string(), slot.path()));
            }
        }
    }
    for (slot_id, lpath) in stray_locks {
        if !pdir.join(format!("ready-{slot_id}")).exists()
            && !pdir.join(format!(".claimed-{slot_id}")).exists()
        {
            if let Ok(Some(guard)) = platform::FileLock::lock(&lpath, true) {
                drop(guard);
                let _ = fs::remove_file(&lpath);
            }
        }
    }
}

/// Refill pre-cloned ready pool slots for a given seed (`<bucket>/<tree>-<fp>`).
/// Used on macOS APFS (`clonefile`) and Windows ReFS (`reflink-copy`) so foreground
/// worktree creation is an O(1) atomic same-volume `rename`.
pub fn fill_pool_for_seed(
    cache_dir: &Path,
    bucket: &Path,
    tree: &str,
    fp: &str,
    nonblocking: bool,
) -> io::Result<usize> {
    let kind = platform::backend_kind(cache_dir);
    let target = pool_target_size();
    if !kind.uses_pool() || target == 0 {
        return Ok(0);
    }

    let seed_dir = bucket.join(format!("{tree}-{fp}"));
    let seed_files = seed_dir.join("files");
    let seed_index = seed_dir.join("index");
    if !seed_files.is_dir() || !seed_index.is_file() {
        return Ok(0);
    }

    let pdir = pool_dir_for(bucket, tree, fp);
    fs::create_dir_all(&pdir)?;
    let lock_path = pool_lock_path(bucket);
    let _guard = match platform::FileLock::lock(&lock_path, nonblocking)? {
        Some(g) => g,
        None => return Ok(count_ready_pool_slots(bucket, tree, fp)),
    };

    // Holding the bucket-level exclusive `.pool.lock` proves no other builder or prune owns a
    // `.building-*` slot in this pool directory, so any leftover `.building-*` or `.trash-*`
    // entries are orphaned from a killed refill and can be reaped immediately.
    reap_orphaned_pool_slots(&pdir);

    let mut ready = count_ready_pool_slots(bucket, tree, fp);
    while ready < target {
        let t0 = Instant::now();
        let uid = &uuid::Uuid::new_v4().simple().to_string()[..10];
        let building = pdir.join(format!(".building-{uid}"));
        let building_files = building.join("files");
        let building_index = building.join("index");

        let slot_res = (|| -> io::Result<()> {
            fs::create_dir_all(&building)?;
            platform::clone_tree_cow(&seed_files, &building_files, kind)?;
            let built_sec = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();

            if !index::restat_index_to_file(&seed_index, &building_files, &building_index)? {
                return Err(io::Error::other(
                    "restat_index_to_file failed for pool slot",
                ));
            }

            wait_past_second(built_sec);

            let meta = PoolSlotMeta {
                tree: tree.to_string(),
                fingerprint: fp.to_string(),
                built_sec,
                created_at: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs_f64(),
                build_ms: (t0.elapsed().as_secs_f64() * 10000.0).round() / 10.0,
            };
            fs::write(
                building.join("meta.json"),
                serde_json::to_string_pretty(&meta)? + "\n",
            )?;

            let ready_dir = pdir.join(format!("ready-{uid}"));
            rename_with_retry(&building, &ready_dir)?;
            Ok(())
        })();

        match slot_res {
            Ok(()) => {
                ready += 1;
            }
            Err(err) => {
                platform::remove_subvol_or_tree(&building);
                return Err(err);
            }
        }
    }

    Ok(ready)
}

struct PoolClaim {
    dir: PathBuf,
    meta: PoolSlotMeta,
    lock_path: PathBuf,
    guard: Option<platform::FileLock>,
}

impl PoolClaim {
    fn release_and_cleanup(mut self) {
        platform::remove_subvol_or_tree(&self.dir);
        self.guard.take();
        let _ = fs::remove_file(&self.lock_path);
    }
}

/// Atomically claim a ready pool slot via a sibling `.claim-<slot_id>.lock` acquired *before*
/// renaming `ready-<slot_id>` to `.claimed-<slot_id>`. Because the lock file lives outside the
/// slot directory, renaming works on Windows as well as Unix and leaves zero race window against
/// concurrent refill/prune reaping.
fn claim_pool_slot(bucket: &Path, tree: &str, fp: &str) -> Option<PoolClaim> {
    let _lifecycle = platform::FileLock::lock_shared(&pool_lifecycle_lock_path(bucket)).ok()?;
    let pdir = pool_dir_for(bucket, tree, fp);
    let rd = fs::read_dir(&pdir).ok()?;
    let mut candidates: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let s = name.to_str()?;
            let slot_id = s.strip_prefix("ready-")?;
            Some((slot_id.to_string(), e.path()))
        })
        .collect();
    candidates.sort_by(|a, b| a.0.cmp(&b.0));

    for (slot_id, cand) in candidates {
        let lock_path = claim_lock_path(&pdir, &slot_id);
        let Ok(Some(guard)) = platform::FileLock::lock(&lock_path, true) else {
            continue;
        };
        let claimed = pdir.join(format!(".claimed-{slot_id}"));
        if fs::rename(&cand, &claimed).is_ok() {
            if claimed.join("files").is_dir() && claimed.join("index").is_file() {
                if let Ok(raw) = fs::read_to_string(claimed.join("meta.json")) {
                    if let Ok(meta) = serde_json::from_str::<PoolSlotMeta>(&raw) {
                        return Some(PoolClaim {
                            dir: claimed,
                            meta,
                            lock_path,
                            guard: Some(guard),
                        });
                    }
                }
            }
            platform::remove_subvol_or_tree(&claimed);
        }
        drop(guard);
        let _ = fs::remove_file(&lock_path);
    }
    None
}

fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        for attempt in 0..10 {
            match fs::rename(from, to) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied && attempt < 9 => {
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(e) => return Err(e),
            }
        }
        fs::rename(from, to)
    }
    #[cfg(not(windows))]
    {
        fs::rename(from, to)
    }
}

fn remove_dir_with_retry(dir: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        for attempt in 0..10 {
            match fs::remove_dir(dir) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied && attempt < 9 => {
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(e) => return Err(e),
            }
        }
        fs::remove_dir(dir)
    }
    #[cfg(not(windows))]
    {
        fs::remove_dir(dir)
    }
}

#[derive(Debug)]
struct DeltaInfo {
    count: usize,
    attributes: bool,
    written: Vec<String>,
}

fn changed_paths_between(cwd: &Path, from_tree: &str, to_tree: &str) -> Option<DeltaInfo> {
    let out = run_git(
        cwd,
        &[
            "diff-tree",
            "-r",
            "-z",
            "--name-status",
            "--no-renames",
            from_tree,
            to_tree,
        ],
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let fields: Vec<&[u8]> = out.stdout.split(|&b| b == 0).collect();
    let mut count = 0usize;
    let mut attributes = false;
    let mut written = Vec::new();
    let mut i = 0;
    while i + 1 < fields.len() {
        let status = fields[i];
        let path_bytes = fields[i + 1];
        i += 2;
        if status.is_empty() {
            continue;
        }
        count += 1;
        let p = String::from_utf8_lossy(path_bytes);
        if p == ".gitattributes" || p.ends_with("/.gitattributes") {
            attributes = true;
        }
        if status != b"D" {
            written.push(p.into_owned());
        }
    }
    Some(DeltaInfo {
        count,
        attributes,
        written,
    })
}

pub fn prune_bucket(bucket: &Path) {
    let now = SystemTime::now();
    if let Ok(rd) = fs::read_dir(bucket) {
        for entry in rd.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with(".staging-")
                || name_str.starts_with(".attr-idx-")
                || name_str.contains(".trash-")
            {
                if let Ok(m) = entry.metadata().and_then(|m| m.modified()) {
                    if now.duration_since(m).unwrap_or_default().as_secs() > ABANDONED_AGE_SECS {
                        platform::remove_subvol_or_tree(&entry.path());
                    }
                }
            }
        }
    }

    let entries = list_cache_entries(bucket);
    let mut keep_keys: HashSet<String> = HashSet::new();
    for kept in entries.iter().take(KEEP_PER_REPO) {
        keep_keys.insert(format!("{}-{}", kept.tree, kept.fingerprint));
    }
    let stale_entries: Vec<CacheEntry> = entries.into_iter().skip(KEEP_PER_REPO).collect();
    // Acquire `.pool.lock` (vs `fill_pool_for_seed`) nonblockingly. Hold `.pool-lifecycle.lock`
    // (vs `claim_pool_slot`) ONLY across the fast `has_active_pool_claim` check and atomic
    // `rename_to_trash` so foreground checkouts never stall behind recursive directory deletion.
    let pool_guard = platform::FileLock::lock(&pool_lock_path(bucket), true)
        .ok()
        .flatten();
    let mut trashed_pools: Vec<PathBuf> = Vec::new();
    let mut kept_pools: Vec<PathBuf> = Vec::new();
    if pool_guard.is_some() {
        if let Some(lifecycle_guard) = platform::FileLock::lock(&pool_lifecycle_lock_path(bucket), true)
            .ok()
            .flatten()
        {
            let pool_root = bucket.join("pool");
            if let Ok(rd) = fs::read_dir(&pool_root) {
                for seed_pool in rd.flatten() {
                    let sp_path = seed_pool.path();
                    if !sp_path.is_dir() {
                        continue;
                    }
                    let key = seed_pool.file_name().to_string_lossy().into_owned();
                    if key.contains(".trash-") {
                        trashed_pools.push(sp_path);
                        continue;
                    }
                    if !keep_keys.contains(&key) {
                        if !has_active_pool_claim(&sp_path) {
                            if let Some(t) = platform::rename_to_trash(&sp_path) {
                                trashed_pools.push(t);
                            }
                        }
                        continue;
                    }
                    kept_pools.push(sp_path);
                }
            }
            drop(lifecycle_guard);
        }
    }

    // Perform all recursive deletions strictly AFTER releasing `.pool-lifecycle.lock`.
    for trashed in trashed_pools {
        platform::remove_subvol_or_tree(&trashed);
    }
    for sp_path in kept_pools {
        reap_orphaned_pool_slots(&sp_path);
    }
    drop(pool_guard);

    for stale in stale_entries {
        platform::discard_atomic(&stale.path);
    }
}

fn log_event(cache_dir: &Path, val: serde_json::Value) {
    if fs::create_dir_all(cache_dir).is_err() {
        return;
    }
    let log_path = cache_dir.join("events.jsonl");
    let mut obj = match val {
        serde_json::Value::Object(map) => map,
        _ => return,
    };
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    obj.insert(
        "ts".to_string(),
        serde_json::json!((ts * 1000.0).round() / 1000.0),
    );
    obj.insert("engine".to_string(), serde_json::json!("cow-wt-rs"));
    if let Ok(line) = serde_json::to_string(&serde_json::Value::Object(obj)) {
        use std::io::Write;
        if let Ok(mut fh) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            let _ = writeln!(fh, "{line}");
        }
    }
}

#[derive(Debug, Serialize)]
pub struct WarmResult {
    pub repo: String,
    pub r#ref: String,
    pub backend: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool_ready: Option<usize>,
}

pub fn build_seed(
    repo_path: &Path,
    ref_name: &str,
    cache_dir: &Path,
    force_min_files: bool,
    nonblocking: bool,
) -> WarmResult {
    let repo_str = repo_path.to_string_lossy().into_owned();
    let kind = if fs::create_dir_all(cache_dir).is_ok() {
        platform::backend_kind(cache_dir)
    } else {
        BackendKind::Unsupported
    };
    let backend_str = kind.as_str().to_string();

    let skipped = |reason: &str| WarmResult {
        repo: repo_str.clone(),
        r#ref: ref_name.to_string(),
        backend: backend_str.clone(),
        status: "skipped".to_string(),
        reason: Some(reason.to_string()),
        entry: None,
        tree: None,
        file_count: None,
        build_ms: None,
        pool_ready: None,
    };

    if kind == BackendKind::Unsupported {
        return skipped("cache_not_cow_fs");
    }
    let Some(desc) = describe_repo(repo_path, ref_name, cache_dir) else {
        return skipped("describe_failed");
    };
    if has_real_index_hook(&desc.index_hook) {
        return skipped("post_index_change_hook");
    }
    let Some(fp) = compute_fingerprint(repo_path, &desc.common_dir) else {
        return skipped("unsupported_config");
    };
    if fs::create_dir_all(&desc.bucket).is_err() {
        return skipped("bucket_mkdir_failed");
    }
    let entry_dir = desc.bucket.join(format!("{}-{fp}", desc.tree));
    if entry_dir.join("files").is_dir() && entry_dir.join("index").is_file() {
        let pool_ready = if kind.uses_pool() {
            fill_pool_for_seed(cache_dir, &desc.bucket, &desc.tree, &fp, nonblocking).ok()
        } else {
            None
        };
        return WarmResult {
            repo: repo_str,
            r#ref: ref_name.to_string(),
            backend: backend_str,
            status: "exists".to_string(),
            reason: None,
            entry: Some(entry_dir.to_string_lossy().into_owned()),
            tree: Some(desc.tree),
            file_count: None,
            build_ms: None,
            pool_ready,
        };
    }

    let Some(count) = tree_file_count(repo_path, &desc.tree) else {
        return skipped("ls_tree_failed");
    };
    let threshold = if force_min_files {
        0
    } else {
        min_files_threshold()
    };
    if count < threshold {
        return WarmResult {
            repo: repo_str,
            r#ref: ref_name.to_string(),
            backend: backend_str,
            status: "skipped".to_string(),
            reason: Some("below_min_files".to_string()),
            entry: None,
            tree: Some(desc.tree),
            file_count: Some(count),
            build_ms: None,
            pool_ready: None,
        };
    }

    let lock_path = desc.bucket.join(".build.lock");
    let _guard = match platform::FileLock::lock(&lock_path, nonblocking) {
        Ok(Some(g)) => g,
        Ok(None) => return skipped("build_in_progress"),
        Err(_) => return skipped("lock_failed"),
    };

    if entry_dir.join("files").is_dir() && entry_dir.join("index").is_file() {
        let pool_ready = if kind.uses_pool() {
            fill_pool_for_seed(cache_dir, &desc.bucket, &desc.tree, &fp, nonblocking).ok()
        } else {
            None
        };
        return WarmResult {
            repo: repo_str,
            r#ref: ref_name.to_string(),
            backend: backend_str,
            status: "exists".to_string(),
            reason: None,
            entry: Some(entry_dir.to_string_lossy().into_owned()),
            tree: Some(desc.tree),
            file_count: Some(count),
            build_ms: None,
            pool_ready,
        };
    }

    if tree_uses_filter(repo_path, &desc.bucket, &desc.tree) {
        return skipped("uses_filter");
    }

    let t0 = Instant::now();
    let staging = desc.bucket.join(format!(
        ".staging-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    ));
    let staging_files = staging.join("files");
    let staging_index = staging.join("index");

    let build_res = (|| -> io::Result<()> {
        fs::create_dir_all(&staging)?;
        let compatible: Vec<CacheEntry> = list_cache_entries(&desc.bucket)
            .into_iter()
            .filter(|e| e.fingerprint == fp)
            .collect();

        let mut built = false;
        let idx_str = staging_index.to_string_lossy().into_owned();
        let wt_arg = format!("--work-tree={}", staging_files.to_string_lossy());

        for base in &compatible {
            let Some(diff) = changed_paths_between(repo_path, &base.tree, &desc.tree) else {
                continue;
            };
            if diff.attributes || diff.count >= MAX_DELTA_FILES {
                continue;
            }
            if platform::clone_tree_cow(&base.path.join("files"), &staging_files, kind).is_err() {
                platform::remove_subvol_or_tree(&staging_files);
                continue;
            }
            let idx_ok = if kind.uses_dev_only_patch() {
                let new_dev = platform::stat_dev(&staging_files)?;
                index::patch_index_dev_to_file(&base.path.join("index"), &staging_index, new_dev)?
            } else {
                index::restat_index_to_file(
                    &base.path.join("index"),
                    &staging_files,
                    &staging_index,
                )?
            };
            if idx_ok {
                let mut args: Vec<&str> = Vec::new();
                for s in CACHE_INDEX_CONFIG {
                    args.push("-c");
                    args.push(s);
                }
                args.push(&wt_arg);
                args.push("read-tree");
                args.push("-m");
                args.push("-u");
                args.push(&base.tree);
                args.push(&desc.tree);
                if run_git_with_env(repo_path, &args, &[("GIT_INDEX_FILE", &idx_str)], None)?
                    .status
                    .success()
                {
                    built = true;
                    break;
                }
            }
            platform::remove_subvol_or_tree(&staging_files);
            let _ = fs::remove_file(&staging_index);
        }

        if !built {
            platform::prepare_seed_dir(&staging_files, kind)?;
            let mut args: Vec<&str> = Vec::new();
            for s in CACHE_INDEX_CONFIG {
                args.push("-c");
                args.push(s);
            }
            args.push(&wt_arg);
            args.push("read-tree");
            args.push("--reset");
            args.push("-u");
            args.push(&desc.tree);
            let out = run_git_with_env(repo_path, &args, &[("GIT_INDEX_FILE", &idx_str)], None)?;
            if !out.status.success() {
                return Err(io::Error::other(format!(
                    "git read-tree failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
        }

        if !index::validate_index(&staging_index) {
            return Err(io::Error::other(
                "generated index failed gix-index validation",
            ));
        }

        let built_sec = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        wait_past_second(built_sec);

        platform::finalize_seed_dir(&staging_files, kind)?;

        let meta = SeedMeta {
            tree: desc.tree.clone(),
            commit: desc.commit.clone(),
            fingerprint: fp.clone(),
            file_count: count,
            built_sec,
            common_dir: desc.common_dir.to_string_lossy().into_owned(),
            created_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64(),
            build_ms: (t0.elapsed().as_secs_f64() * 10000.0).round() / 10.0,
        };
        fs::write(
            staging.join("meta.json"),
            serde_json::to_string_pretty(&meta)? + "\n",
        )?;
        if rename_with_retry(&staging, &entry_dir).is_err() {
            platform::remove_subvol_or_tree(&staging);
        }
        Ok(())
    })();

    if let Err(err) = build_res {
        platform::remove_subvol_or_tree(&staging);
        return WarmResult {
            repo: repo_str,
            r#ref: ref_name.to_string(),
            backend: backend_str,
            status: "error".to_string(),
            reason: Some(err.to_string()),
            entry: None,
            tree: Some(desc.tree),
            file_count: Some(count),
            build_ms: None,
            pool_ready: None,
        };
    }

    prune_bucket(&desc.bucket);

    let pool_ready = if kind.uses_pool() {
        fill_pool_for_seed(cache_dir, &desc.bucket, &desc.tree, &fp, nonblocking).ok()
    } else {
        None
    };

    WarmResult {
        repo: repo_str,
        r#ref: ref_name.to_string(),
        backend: backend_str,
        status: "built".to_string(),
        reason: None,
        entry: Some(entry_dir.to_string_lossy().into_owned()),
        tree: Some(desc.tree),
        file_count: Some(count),
        build_ms: Some((t0.elapsed().as_secs_f64() * 10000.0).round() / 10.0),
        pool_ready,
    }
}

fn spawn_background_warm(repo: &Path, ref_name: &str, cache_dir: &Path) {
    let Ok(exe) = env::current_exe() else { return };
    let mut cmd = Command::new(exe);
    cmd.args(["warm-one", "--ref", ref_name, "--cache-dir"])
        .arg(cache_dir)
        .arg(repo)
        .env("GIT_COW_WORKTREE", "0");
    platform::configure_background_cmd(&mut cmd);
    let _ = cmd.spawn();
}

fn spawn_background_refill(cache_dir: &Path, bucket: &Path, tree: &str, fp: &str) {
    let Ok(exe) = env::current_exe() else { return };
    let mut cmd = Command::new(exe);
    cmd.args(["refill-pool", "--cache-dir"])
        .arg(cache_dir)
        .arg("--bucket")
        .arg(bucket)
        .args(["--tree", tree, "--fp", fp])
        .env("GIT_COW_WORKTREE", "0");
    platform::configure_background_cmd(&mut cmd);
    let _ = cmd.spawn();
}

#[derive(Debug, Clone)]
pub enum BranchMode {
    /// Check out an existing branch name (`git worktree add <dest> <branch>`).
    Existing(String),
    /// Create a new branch (`-b <branch> <start_ref>`).
    Create {
        branch: String,
        start_ref: String,
        force: bool,
    },
    /// Detached HEAD (`--detach <start_ref>`).
    Detach(String),
}

#[derive(Debug, Clone)]
pub struct AddOptions {
    pub branch_mode: BranchMode,
    pub lock: bool,
    pub lock_reason: Option<String>,
    pub quiet: bool,
    pub copy_ignored: bool,
    pub copy_ignored_dirs: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct AddReport {
    pub repo: String,
    pub worktree: String,
    pub backend: String,
    pub mode: String,
    pub delta_files: usize,
    pub ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copied_ignored: Option<fs_ops::CopyIgnoredReport>,
}

fn branch_exists(repo: &Path, branch: &str) -> bool {
    let spec = format!("refs/heads/{branch}");
    run_git(repo, &["show-ref", "--verify", "--quiet", &spec])
        .is_ok_and(|o| o.status.success())
}

fn worktree_gitdir(wt: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(wt.join(".git")).ok()?;
    let trimmed = text.trim();
    let raw = trimmed.strip_prefix("gitdir: ")?;
    let p = PathBuf::from(raw);
    Some(if p.is_absolute() { p } else { wt.join(p) })
}

fn target_is_nonempty(path: &Path) -> bool {
    if !path.exists() {
        return false;
    }
    if !path.is_dir() {
        return true;
    }
    fs::read_dir(path)
        .map(|mut rd| rd.next().is_some())
        .unwrap_or(true)
}

fn plain_worktree_add(repo: &Path, dest: &Path, opts: &AddOptions) -> io::Result<()> {
    let mut args: Vec<String> = vec![
        "-c".into(),
        "checkout.workers=0".into(),
        "worktree".into(),
        "add".into(),
    ];
    if opts.quiet {
        args.push("--quiet".into());
    }
    if opts.lock {
        args.push("--lock".into());
        if let Some(reason) = &opts.lock_reason {
            args.push("--reason".into());
            args.push(reason.clone());
        }
    }
    match &opts.branch_mode {
        BranchMode::Existing(b) => {
            args.push("--".into());
            args.push(dest.to_string_lossy().into_owned());
            args.push(b.clone());
        }
        BranchMode::Create {
            branch,
            start_ref,
            force,
        } => {
            args.push(if *force { "-B" } else { "-b" }.into());
            args.push(branch.clone());
            args.push("--".into());
            args.push(dest.to_string_lossy().into_owned());
            args.push(start_ref.clone());
        }
        BranchMode::Detach(start_ref) => {
            args.push("--detach".into());
            args.push("--".into());
            args.push(dest.to_string_lossy().into_owned());
            args.push(start_ref.clone());
        }
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    // Our stdout carries the JSON report, so git's "HEAD is now at" goes to stderr.
    let status = git_cmd(repo, &arg_refs, true)
        .stdout(io::stderr())
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "git worktree add failed for {} -> {}",
            repo.display(),
            dest.display()
        )));
    }
    Ok(())
}

/// Create a linked Git worktree using the CoW seed / pre-cloned pool when eligible,
/// falling back transparently to stock `git worktree add` otherwise.
pub fn add_worktree(repo: &Path, dest: &Path, opts: &AddOptions) -> io::Result<AddReport> {
    let t0 = Instant::now();
    let repo_abs = platform::clean_canonicalize(repo);
    let dest_abs = if dest.is_absolute() {
        dest.to_path_buf()
    } else {
        env::current_dir()?.join(dest)
    };

    let target_ref = match &opts.branch_mode {
        BranchMode::Existing(b) => b.as_str(),
        BranchMode::Create { start_ref, .. } => start_ref.as_str(),
        BranchMode::Detach(r) => r.as_str(),
    };

    let fallback = |mode: &str, kind: BackendKind| -> io::Result<AddReport> {
        plain_worktree_add(&repo_abs, &dest_abs, opts)?;
        // These repos never get a seed, which looks healthy from outside, so leave a trace of why.
        if matches!(
            mode,
            "plain_describe_failed" | "plain_index_hook" | "plain_unsupported_config"
        ) {
            log_event(
                &cache_root(Some(&dest_abs)),
                serde_json::json!({
                    "event": mode,
                    "backend": kind.as_str(),
                    "repo": repo_abs.join(".git").to_string_lossy(),
                    "worktree": dest_abs.to_string_lossy(),
                    "ms": (t0.elapsed().as_secs_f64() * 10000.0).round() / 10.0,
                }),
            );
        }
        let copied = if opts.copy_ignored {
            Some(fs_ops::copy_ignored_caches(
                &repo_abs,
                &dest_abs,
                &opts.copy_ignored_dirs,
            )?)
        } else {
            None
        };
        Ok(AddReport {
            repo: repo_abs.to_string_lossy().into_owned(),
            worktree: dest_abs.to_string_lossy().into_owned(),
            backend: kind.as_str().to_string(),
            mode: mode.to_string(),
            delta_files: 0,
            ms: (t0.elapsed().as_secs_f64() * 10000.0).round() / 10.0,
            copied_ignored: copied,
        })
    };

    if target_is_nonempty(&dest_abs) {
        return fallback("plain_nonempty", BackendKind::Unsupported);
    }

    let root = cache_root(Some(&dest_abs));
    if fs::create_dir_all(&root).is_err() {
        return fallback("plain_no_cache", BackendKind::Unsupported);
    }
    let probe = platform::nearest_existing_ancestor(&dest_abs);
    let Some(kind) = platform::same_cow_volume(&root, &probe) else {
        return fallback("plain_non_cow_fs", BackendKind::Unsupported);
    };

    let Some(desc) = describe_repo(&repo_abs, target_ref, &root) else {
        return fallback("plain_describe_failed", kind);
    };
    if has_real_index_hook(&desc.index_hook) {
        return fallback("plain_index_hook", kind);
    }
    let Some(fp) = compute_fingerprint(&repo_abs, &desc.common_dir) else {
        return fallback("plain_unsupported_config", kind);
    };

    let compatible: Vec<CacheEntry> = list_cache_entries(&desc.bucket)
        .into_iter()
        .filter(|e| e.fingerprint == fp)
        .collect();

    let mut chosen: Option<(CacheEntry, Option<DeltaInfo>)> = None;
    for entry in &compatible {
        if entry.tree == desc.tree {
            chosen = Some((entry.clone(), None));
            break;
        }
    }
    if chosen.is_none() {
        // On pool backends, prefer a nearby seed that already has a ready pool slot.
        let mut fallback_nearby: Option<(CacheEntry, DeltaInfo)> = None;
        for entry in &compatible {
            if let Some(diff) = changed_paths_between(&repo_abs, &entry.tree, &desc.tree) {
                if !diff.attributes && diff.count < MAX_DELTA_FILES {
                    if !kind.uses_pool() || count_ready_pool_slots(&desc.bucket, &entry.tree, &fp) > 0
                    {
                        chosen = Some((entry.clone(), Some(diff)));
                        break;
                    }
                    if fallback_nearby.is_none() {
                        fallback_nearby = Some((entry.clone(), diff));
                    }
                }
            }
        }
        if chosen.is_none() {
            if let Some((e, d)) = fallback_nearby {
                chosen = Some((e, Some(d)));
            }
        }
    }

    let Some((base, delta)) = chosen else {
        if let Some(count) = tree_file_count(&repo_abs, &desc.tree) {
            if count >= min_files_threshold() {
                spawn_background_warm(&repo_abs, &desc.commit, &root);
                log_event(
                    &root,
                    serde_json::json!({
                        "event": "miss_warm_scheduled",
                        "backend": kind.as_str(),
                        "repo": desc.common_dir.to_string_lossy(),
                        "worktree": dest_abs.to_string_lossy(),
                        "tree": &desc.tree[..12],
                        "file_count": count,
                    }),
                );
            }
        }
        return fallback("plain_cache_miss", kind);
    };

    let created_new_branch = match &opts.branch_mode {
        BranchMode::Create {
            branch,
            force: false,
            ..
        } => !branch_exists(&repo_abs, branch),
        _ => false,
    };

    // Step 1: Register linked worktree with `--no-checkout`.
    let mut reg_args: Vec<String> = vec!["worktree".into(), "add".into(), "--no-checkout".into()];
    if opts.quiet {
        reg_args.push("--quiet".into());
    }
    if opts.lock {
        reg_args.push("--lock".into());
        if let Some(reason) = &opts.lock_reason {
            reg_args.push("--reason".into());
            reg_args.push(reason.clone());
        }
    }
    match &opts.branch_mode {
        BranchMode::Existing(b) => {
            reg_args.push("--".into());
            reg_args.push(dest_abs.to_string_lossy().into_owned());
            reg_args.push(b.clone());
        }
        BranchMode::Create {
            branch,
            start_ref,
            force,
        } => {
            reg_args.push(if *force { "-B" } else { "-b" }.into());
            reg_args.push(branch.clone());
            reg_args.push("--".into());
            reg_args.push(dest_abs.to_string_lossy().into_owned());
            reg_args.push(start_ref.clone());
        }
        BranchMode::Detach(start_ref) => {
            reg_args.push("--detach".into());
            reg_args.push("--".into());
            reg_args.push(dest_abs.to_string_lossy().into_owned());
            reg_args.push(start_ref.clone());
        }
    }
    let reg_refs: Vec<&str> = reg_args.iter().map(String::as_str).collect();
    let reg = run_git(&repo_abs, &reg_refs)?;
    if !reg.status.success() {
        return Err(io::Error::other(format!(
            "git worktree add --no-checkout failed: {}",
            String::from_utf8_lossy(&reg.stderr).trim()
        )));
    }

    let actual_target = platform::clean_canonicalize(&dest_abs);
    let stage_name = format!(
        ".{}.cow-stage-{}-{}",
        actual_target
            .file_name()
            .unwrap_or_default()
            .to_string_lossy(),
        std::process::id(),
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let staging = actual_target.with_file_name(stage_name);

    let mut used_pool = false;
    let mut need_pool_refill = false;

    let populate_res = (|| -> io::Result<()> {
        let dotgit_bytes = fs::read(actual_target.join(".git"))?;

        if kind.uses_dev_only_patch() {
            // Linux Btrfs O(1) subvolume snapshot + st_dev-only index patch.
            platform::clone_tree_cow(&base.path.join("files"), &staging, kind)?;
            fs::write(staging.join(".git"), &dotgit_bytes)?;
            fs::remove_file(actual_target.join(".git"))?;
            remove_dir_with_retry(&actual_target)?;
            rename_with_retry(&staging, &actual_target)?;

            let wt_gitdir = worktree_gitdir(&actual_target)
                .ok_or_else(|| io::Error::other("missing worktree gitdir"))?;
            let new_dev = platform::stat_dev(&actual_target)?;
            let target_index = wt_gitdir.join("index");
            if !index::patch_index_dev_to_file(&base.path.join("index"), &target_index, new_dev)? {
                platform::discard_atomic(&base.path);
                return Err(io::Error::other("cached index failed gix-index patch"));
            }

            let idx_mtime = fs::metadata(&target_index)?
                .modified()?
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            if idx_mtime <= base.meta.built_sec {
                wait_past_second(base.meta.built_sec);
                platform::touch_mtime_now(&target_index);
            }
        } else if let Some(claim) = claim_pool_slot(&desc.bucket, &base.tree, &fp) {
            // macOS APFS / Windows ReFS O(1) pre-cloned pool checkout!
            let claimed_files = claim.dir.join("files");
            let claimed_index = claim.dir.join("index");
            let slot_built_sec = claim.meta.built_sec;
            let swap_res = (|| -> io::Result<()> {
                fs::write(claimed_files.join(".git"), &dotgit_bytes)?;
                fs::remove_file(actual_target.join(".git"))?;
                remove_dir_with_retry(&actual_target)?;
                rename_with_retry(&claimed_files, &actual_target)?;

                let wt_gitdir = worktree_gitdir(&actual_target)
                    .ok_or_else(|| io::Error::other("missing worktree gitdir"))?;
                let target_index = wt_gitdir.join("index");
                fs::copy(&claimed_index, &target_index)?;

                let idx_mtime = fs::metadata(&target_index)?
                    .modified()?
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                if idx_mtime <= slot_built_sec {
                    wait_past_second(slot_built_sec);
                    platform::touch_mtime_now(&target_index);
                }
                Ok(())
            })();
            claim.release_and_cleanup();
            swap_res?;
            used_pool = true;
            need_pool_refill = true;
        } else {
            // macOS APFS / Windows ReFS pool miss -> on-demand CoW clone from seed + parallel restat.
            platform::clone_tree_cow(&base.path.join("files"), &staging, kind)?;
            let clone_done_sec = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            fs::write(staging.join(".git"), &dotgit_bytes)?;
            fs::remove_file(actual_target.join(".git"))?;
            remove_dir_with_retry(&actual_target)?;
            rename_with_retry(&staging, &actual_target)?;

            let wt_gitdir = worktree_gitdir(&actual_target)
                .ok_or_else(|| io::Error::other("missing worktree gitdir"))?;
            let target_index = wt_gitdir.join("index");
            if !index::restat_index_to_file(&base.path.join("index"), &actual_target, &target_index)?
            {
                return Err(io::Error::other(
                    "restat_index_to_file failed during on-demand clone",
                ));
            }
            let idx_mtime = fs::metadata(&target_index)?
                .modified()?
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            if idx_mtime <= clone_done_sec {
                wait_past_second(clone_done_sec);
                platform::touch_mtime_now(&target_index);
            }
            need_pool_refill = true;
        }

        // Apply delta if nearby tree.
        if let Some(ref d) = delta {
            if files_use_filter(&actual_target, &d.written) {
                return Err(io::Error::other("delta touches filtered files"));
            }
            let upd = run_git(
                &actual_target,
                &[
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "submodule.recurse=false",
                    "-c",
                    "checkout.workers=0",
                    "read-tree",
                    "-m",
                    "-u",
                    &base.tree,
                    &desc.tree,
                ],
            )?;
            if !upd.status.success() {
                return Err(io::Error::other(format!(
                    "delta read-tree failed: {}",
                    String::from_utf8_lossy(&upd.stderr).trim()
                )));
            }
            if d.count >= REFRESH_SEED_AFTER_DELTA {
                spawn_background_warm(&repo_abs, &desc.commit, &root);
            }
        }
        Ok(())
    })();

    if let Err(err) = populate_res {
        platform::remove_subvol_or_tree(&staging);
        if opts.lock {
            let _ = run_git(
                &repo_abs,
                &["worktree", "unlock", "--", &actual_target.to_string_lossy()],
            );
        }
        let _ = run_git(
            &repo_abs,
            &[
                "worktree",
                "remove",
                "--force",
                "--",
                &actual_target.to_string_lossy(),
            ],
        );
        if actual_target.exists() {
            platform::remove_subvol_or_tree(&actual_target);
        }
        if created_new_branch {
            if let BranchMode::Create { branch, .. } = &opts.branch_mode {
                let _ = run_git(&repo_abs, &["branch", "-D", "--", branch]);
            }
        }
        log_event(
            &root,
            serde_json::json!({
                "event": "fallback_after_error",
                "backend": kind.as_str(),
                "repo": desc.common_dir.to_string_lossy(),
                "worktree": actual_target.to_string_lossy(),
                "error": err.to_string(),
            }),
        );
        return fallback("plain_after_error", kind);
    }

    // Trigger asynchronous pool refill after foreground checkout succeeds.
    if need_pool_refill && pool_target_size() > 0 {
        spawn_background_refill(&root, &desc.bucket, &base.tree, &fp);
    }

    // Run `post-checkout` hook with the caller's full environment (including any GIT_TRACE2).
    let hook_status = git_cmd(
        &actual_target,
        &[
            "hook",
            "run",
            "--ignore-missing",
            "post-checkout",
            "--",
            NULL_OID,
            &desc.commit,
            "1",
        ],
        true,
    )
    .status()?;

    if !hook_status.success() {
        return Err(io::Error::other("post-checkout hook failed"));
    }

    let copied = if opts.copy_ignored {
        Some(fs_ops::copy_ignored_caches(
            &repo_abs,
            &actual_target,
            &opts.copy_ignored_dirs,
        )?)
    } else {
        None
    };

    let delta_files = delta.as_ref().map_or(0, |d| d.count);
    let mode = if kind.uses_dev_only_patch() {
        if delta.is_some() {
            "delta_hit"
        } else {
            "exact_hit"
        }
    } else if used_pool {
        if delta.is_some() {
            "pool_delta_hit"
        } else {
            "pool_exact_hit"
        }
    } else if delta.is_some() {
        "clone_delta_hit"
    } else {
        "clone_exact_hit"
    };
    let ms = (t0.elapsed().as_secs_f64() * 10000.0).round() / 10.0;
    log_event(
        &root,
        serde_json::json!({
            "event": mode,
            "backend": kind.as_str(),
            "repo": desc.common_dir.to_string_lossy(),
            "worktree": actual_target.to_string_lossy(),
            "tree": &desc.tree[..12],
            "delta_files": delta_files,
            "ms": ms,
        }),
    );

    Ok(AddReport {
        repo: repo_abs.to_string_lossy().into_owned(),
        worktree: actual_target.to_string_lossy().into_owned(),
        backend: kind.as_str().to_string(),
        mode: mode.to_string(),
        delta_files,
        ms,
        copied_ignored: copied,
    })
}

fn resolve_t3_start_ref(repo: &Path, base_hint: &str) -> String {
    let trimmed = base_hint
        .trim()
        .trim_start_matches("refs/heads/")
        .trim_start_matches("origin/");
    if !trimmed.is_empty() && trimmed != "HEAD" {
        for candidate in [
            format!("refs/remotes/origin/{trimmed}"),
            format!("refs/heads/{trimmed}"),
            base_hint.trim().to_string(),
        ] {
            let check = format!("{candidate}^{{commit}}");
            if run_git(repo, &["rev-parse", "--verify", "--quiet", &check])
                .is_ok_and(|o| o.status.success())
            {
                return candidate;
            }
        }
    }
    if let Ok(out) = run_git(
        repo,
        &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    ) {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    for candidate in ["refs/remotes/origin/main", "refs/heads/main", "HEAD"] {
        let check = format!("{candidate}^{{commit}}");
        if run_git(repo, &["rev-parse", "--verify", "--quiet", &check])
            .is_ok_and(|o| o.status.success())
        {
            return candidate.to_string();
        }
    }
    "HEAD".to_string()
}

fn compute_anchor(
    project_root: &Path,
    worktree_root: &Path,
    worktree_project_path: &Path,
) -> PathBuf {
    let rel = worktree_project_path
        .strip_prefix(worktree_root)
        .unwrap_or_else(|_| Path::new(""));
    let depth = rel.components().count();
    let mut anchor = project_root.to_path_buf();
    for _ in 0..depth {
        if let Some(p) = anchor.parent() {
            anchor = p.to_path_buf();
        }
    }
    anchor
}

/// Implementation of T3 Code's `t3.json` `worktreeLayout.create` contract.
/// Materializes `T3_WORKTREE_PROJECT_PATH` first (if it's a Git repo), then all repositories
/// listed in `T3_WORKTREE_REPOSITORIES` in parallel via `rayon`.
pub fn t3_create(copy_ignored: bool) -> io::Result<Vec<AddReport>> {
    let project_root = PathBuf::from(
        env::var("T3_PROJECT_ROOT").map_err(|_| io::Error::other("T3_PROJECT_ROOT unset"))?,
    );
    let wt_root = PathBuf::from(
        env::var("T3_WORKTREE_ROOT").map_err(|_| io::Error::other("T3_WORKTREE_ROOT unset"))?,
    );
    let wt_project_path = PathBuf::from(
        env::var("T3_WORKTREE_PROJECT_PATH")
            .map_err(|_| io::Error::other("T3_WORKTREE_PROJECT_PATH unset"))?,
    );
    let branch = env::var("T3_WORKTREE_BRANCH")
        .map_err(|_| io::Error::other("T3_WORKTREE_BRANCH unset"))?;
    let base_hint = env::var("T3_WORKTREE_BASE").unwrap_or_default();
    let repos_raw = env::var("T3_WORKTREE_REPOSITORIES").unwrap_or_default();

    let project_root_canon = platform::clean_canonicalize(&project_root);
    let anchor = compute_anchor(&project_root_canon, &wt_root, &wt_project_path);

    let mut reports = Vec::new();

    if project_root_canon.join(".git").exists() {
        let mode = if branch_exists(&project_root_canon, &branch) {
            BranchMode::Existing(branch.clone())
        } else {
            BranchMode::Create {
                branch: branch.clone(),
                start_ref: resolve_t3_start_ref(&project_root_canon, &base_hint),
                force: false,
            }
        };
        let opts = AddOptions {
            branch_mode: mode,
            lock: false,
            lock_reason: None,
            quiet: true,
            copy_ignored,
            copy_ignored_dirs: Vec::new(),
        };
        reports.push(add_worktree(&project_root_canon, &wt_project_path, &opts)?);
    } else {
        fs::create_dir_all(&wt_project_path)?;
    }

    let mut nested: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    seen.insert(project_root_canon.clone());
    for line in repos_raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let src = platform::clean_canonicalize(Path::new(line));
        if !seen.insert(src.clone()) || !src.join(".git").exists() {
            continue;
        }
        let rel = src.strip_prefix(&anchor).map_err(|_| {
            io::Error::other(format!(
                "repository {} is not under anchor {}",
                src.display(),
                anchor.display()
            ))
        })?;
        let dst = wt_root.join(rel);
        nested.push((src, dst));
    }

    for (_, dst) in &nested {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
    }

    let nested_results: Vec<io::Result<AddReport>> = nested
        .par_iter()
        .map(|(src, dst)| {
            let mode = if branch_exists(src, &branch) {
                BranchMode::Existing(branch.clone())
            } else {
                BranchMode::Create {
                    branch: branch.clone(),
                    start_ref: resolve_t3_start_ref(src, &base_hint),
                    force: false,
                }
            };
            let opts = AddOptions {
                branch_mode: mode,
                lock: false,
                lock_reason: None,
                quiet: true,
                copy_ignored,
                copy_ignored_dirs: Vec::new(),
            };
            add_worktree(src, dst, &opts)
        })
        .collect();

    for res in nested_results {
        reports.push(res?);
    }
    Ok(reports)
}

/// Implementation of T3 Code's `t3.json` `worktreeLayout.remove` contract.
/// Tolerates partially missing folders and cleans up Btrfs read-only flags / Windows read-only attrs.
pub fn t3_remove() -> io::Result<()> {
    let project_root = env::var("T3_PROJECT_ROOT").ok().map(PathBuf::from);
    let wt_root = env::var("T3_WORKTREE_ROOT").ok().map(PathBuf::from);
    let wt_project_path = env::var("T3_WORKTREE_PROJECT_PATH").ok().map(PathBuf::from);
    let repos_raw = env::var("T3_WORKTREE_REPOSITORIES").unwrap_or_default();

    if let (Some(proj), Some(root), Some(wt_proj)) = (project_root, wt_root, wt_project_path) {
        let proj_canon = platform::clean_canonicalize(&proj);
        let anchor = compute_anchor(&proj_canon, &root, &wt_proj);

        let mut nested: Vec<(PathBuf, PathBuf)> = Vec::new();
        for line in repos_raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let src = platform::clean_canonicalize(Path::new(line));
            if let Ok(rel) = src.strip_prefix(&anchor) {
                let dst = root.join(rel);
                nested.push((src, dst));
            }
        }
        nested.sort_by_key(|(_, dst)| std::cmp::Reverse(dst.components().count()));
        for (src, dst) in nested {
            if dst.exists() {
                let _ = run_git(
                    &src,
                    &[
                        "worktree",
                        "remove",
                        "--force",
                        "--",
                        &dst.to_string_lossy(),
                    ],
                );
                if dst.exists() {
                    platform::remove_subvol_or_tree(&dst);
                    let _ = run_git(&src, &["worktree", "prune"]);
                }
            }
        }
        if wt_proj.exists() && proj_canon.join(".git").exists() {
            let _ = run_git(
                &proj_canon,
                &[
                    "worktree",
                    "remove",
                    "--force",
                    "--",
                    &wt_proj.to_string_lossy(),
                ],
            );
            if wt_proj.exists() {
                platform::remove_subvol_or_tree(&wt_proj);
                let _ = run_git(&proj_canon, &["worktree", "prune"]);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reap_orphaned_pool_slots_protects_live_claims_and_reaps_abandoned() {
        let td = tempfile::tempdir().unwrap();
        let pdir = td.path();
        let building = pdir.join(".building-deadbeef01");
        let trash = pdir.join("ready-abc.trash-0123456789");
        let ready = pdir.join("ready-keepme0001");
        let live_claimed = pdir.join(".claimed-live000001");
        let dead_claimed = pdir.join(".claimed-dead000002");

        fs::create_dir_all(building.join("files")).unwrap();
        fs::write(building.join("files").join("a.txt"), "x").unwrap();
        fs::create_dir_all(&trash).unwrap();
        fs::create_dir_all(ready.join("files")).unwrap();
        fs::create_dir_all(live_claimed.join("files")).unwrap();
        fs::create_dir_all(dead_claimed.join("files")).unwrap();

        // Hold an active claim lock on `live000001`, and leave an unlocked lock on `dead000002`.
        let live_lock = claim_lock_path(pdir, "live000001");
        let dead_lock = claim_lock_path(pdir, "dead000002");
        let live_guard = platform::FileLock::lock(&live_lock, true)
            .unwrap()
            .expect("acquire live claim lock");
        let dead_guard = platform::FileLock::lock(&dead_lock, true)
            .unwrap()
            .expect("acquire dead claim lock");
        drop(dead_guard);

        assert!(has_active_pool_claim(pdir));
        reap_orphaned_pool_slots(pdir);

        assert!(!building.exists(), "orphaned .building-* must be removed");
        assert!(!trash.exists(), "orphaned .trash-* must be removed");
        assert!(ready.exists(), "ready-* slot must be preserved");
        assert!(
            live_claimed.exists(),
            "actively locked .claimed-* slot must never be reaped"
        );
        assert!(
            !dead_claimed.exists(),
            "unlocked .claimed-* slot with sibling lock must be reaped"
        );
        assert!(!dead_lock.exists(), "reaped claim lock file must be removed");

        // Once the live claim releases its lock, a subsequent reap cleans it up too.
        drop(live_guard);
        assert!(!has_active_pool_claim(pdir));
        reap_orphaned_pool_slots(pdir);
        assert!(!live_claimed.exists());
        assert!(!live_lock.exists());
    }
}
