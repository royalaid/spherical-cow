//! CoW-backed Cargo `RUSTC_WRAPPER` and `cow-wt cargo` frontend using stock LLVM `rustc`.
//!
//! Incorporates Forge's build-store techniques on top of `cow-wt`'s 3-OS CoW primitives
//! (Linux Btrfs, macOS APFS, Windows ReFS) and same-volume cache placement:
//! - Content-addressed SHA-256 unit store with CoW-cloned artifact restore
//! - Workspace & `OUT_DIR` path relocation (`--remap-path-prefix` + `.d` dep-info rewriting)
//! - Soundness guards: skip cross-checkout sharing if `env!("CARGO_MANIFEST_DIR")` is read or
//!   if output bytes still embed the checkout path
//! - First-build `-C incremental` stripping into fresh `target/` directories so dev & test
//!   builds hit/populate the store on worktree creation and stay incremental on subsequent edits
//! - Metadata-only (`cargo check` / `cargo clippy`) `.rmeta` + warning caching & replay
//! - Built-in C/C++ object cache hook (`native_cache`) for `cow-wt cargo`

use crate::build_store::{
    BuildStore, DepSetRecord, RustUnitManifest, StoredOutput, now_unix_secs, sha256_bytes,
    sha256_file_nofollow,
};
use crate::{native_cache, platform};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

pub const MODE_ENV: &str = "COW_WT_MODE";
pub const MODE_RUSTC_WRAPPER: &str = "rustc-wrapper";
pub const WORKSPACE_ROOT_ENV: &str = "COW_WT_WORKSPACE_ROOT";

const WS_PLACEHOLDER: &str = "/cow-workspace";
const TARGET_ROOT_PLACEHOLDER: &str = "/cow-target-root";
const TARGET_OUT_PLACEHOLDER: &str = "/cow-target-out";
const OUT_DIR_PLACEHOLDER_PREFIX: &str = "/cow-out-dir/";

/// Detect whether `cow-wt` was invoked as Cargo's `RUSTC_WRAPPER` (either via `cow-wt cargo` or
/// directly via `RUSTC_WRAPPER=cow-wt`).
pub fn maybe_dispatch_rustc_wrapper(args: &[OsString]) -> Option<ExitCode> {
    if args.is_empty() {
        return None;
    }
    let mode_set = env::var(MODE_ENV).as_deref() == Ok(MODE_RUSTC_WRAPPER);
    let first_name = Path::new(&args[0])
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let looks_like_rustc = matches!(
        first_name,
        "rustc" | "rustc.exe" | "clippy-driver" | "clippy-driver.exe"
    );
    if !mode_set && !looks_like_rustc {
        return None;
    }
    Some(run_wrapper(&args[0], &args[1..]))
}

/// `cow-wt cargo <args...>`: run stock `cargo` with `cow-wt` configured as `RUSTC_WRAPPER` and
/// with the CoW C/C++ object cache enabled.
pub fn run_cargo_subcommand(cargo_args: &[OsString]) -> Result<ExitCode, String> {
    let self_exe = env::current_exe().map_err(|e| format!("cannot locate cow-wt binary: {e}"))?;
    let cwd = env::current_dir().map_err(|e| format!("cannot read cwd: {e}"))?;
    let manifest_hint = extract_manifest_path_arg(cargo_args).map(|p| {
        if p.is_absolute() {
            p
        } else {
            cwd.join(p)
        }
    });
    let start_dir = manifest_hint.as_deref().unwrap_or(&cwd);
    let ws_root = find_workspace_root(start_dir).unwrap_or_else(|| cwd.clone());
    let target_hint = extract_target_dir_arg(cargo_args)
        .or_else(|| env::var_os("CARGO_TARGET_DIR").map(PathBuf::from))
        .unwrap_or_else(|| ws_root.join("target"));
    let store = BuildStore::open(Some(&target_hint));
    let _ = store.ensure_layout();

    let cargo_bin = env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let mut cmd = Command::new(&cargo_bin);
    cmd.args(cargo_args);
    cmd.env("RUSTC_WRAPPER", &self_exe);
    cmd.env(MODE_ENV, MODE_RUSTC_WRAPPER);
    cmd.env(WORKSPACE_ROOT_ENV, &ws_root);
    cmd.env("COW_WT_STORE_DIR", store.root());
    // Pre-capture `rustc -vV` once for the active toolchain (respecting rust-toolchain.toml)
    // so every wrapped rustc call avoids spawning a separate version probe.
    let rustc_bin = env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    if let Ok(vv) = Command::new(&rustc_bin)
        .current_dir(&ws_root)
        .arg("-vV")
        .output()
    {
        if vv.status.success() {
            let text = String::from_utf8_lossy(&vv.stdout).into_owned();
            if !text.trim().is_empty() {
                cmd.env("__COW_WT_RUSTC_VV", text);
            }
        }
    }
    native_cache::configure_cargo_env(&mut cmd, &store);

    let status = cmd
        .status()
        .map_err(|e| format!("failed to run `{cargo_bin}`: {e}"))?;
    Ok(ExitCode::from(status.code().unwrap_or(1) as u8))
}

fn extract_manifest_path_arg(args: &[OsString]) -> Option<PathBuf> {
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].to_str().unwrap_or("");
        if a == "--" {
            break;
        }
        if a == "--manifest-path" {
            return args.get(i + 1).map(PathBuf::from);
        }
        if let Some(rest) = a.strip_prefix("--manifest-path=") {
            return Some(PathBuf::from(rest));
        }
        i += 1;
    }
    None
}

fn extract_target_dir_arg(args: &[OsString]) -> Option<PathBuf> {
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].to_str().unwrap_or("");
        if a == "--" {
            break;
        }
        if a == "--target-dir" {
            return args.get(i + 1).map(PathBuf::from);
        }
        if let Some(rest) = a.strip_prefix("--target-dir=") {
            return Some(PathBuf::from(rest));
        }
        i += 1;
    }
    None
}

/// Infer the enclosing Cargo target root from `--out-dir` (handles both classic `target/<profile>/deps`
/// and Cargo 1.100+ `target/<profile>/build/<crate>/<hash>/out`).
fn infer_target_root(out_dir: &Path) -> Option<PathBuf> {
    if let Ok(v) = env::var("CARGO_TARGET_DIR") {
        if !v.trim().is_empty() {
            let td = PathBuf::from(v);
            if out_dir.starts_with(&td) {
                return Some(td);
            }
        }
    }
    for anc in out_dir.ancestors() {
        if let Some(name) = anc.file_name().and_then(|n| n.to_str()) {
            if matches!(name, "debug" | "release") {
                if let Some(parent) = anc.parent() {
                    return Some(parent.to_path_buf());
                }
            }
        }
    }
    out_dir.parent().map(Path::to_path_buf)
}

/// Walk upward from `start` to find the outermost Cargo workspace root (or nearest Cargo.toml).
pub fn find_workspace_root(start: &Path) -> Option<PathBuf> {
    let canon = platform::clean_canonicalize(start);
    let mut cur = if canon.is_file() {
        canon.parent()?.to_path_buf()
    } else {
        canon
    };
    let mut nearest_pkg: Option<PathBuf> = None;
    let mut workspace_root: Option<PathBuf> = None;
    loop {
        let manifest = cur.join("Cargo.toml");
        if manifest.is_file() {
            if nearest_pkg.is_none() {
                nearest_pkg = Some(cur.clone());
            }
            if let Ok(body) = fs::read_to_string(&manifest) {
                if body.lines().any(|l| l.trim().starts_with("[workspace]")) {
                    workspace_root = Some(cur.clone());
                }
            }
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent == cur {
            break;
        }
        cur = parent.to_path_buf();
    }
    workspace_root.or(nearest_pkg)
}

#[derive(Debug)]
struct ParsedRustc {
    is_clippy: bool,
    crate_name: String,
    extra_filename: String,
    out_dir: PathBuf,
    metadata_only: bool,
    has_dep_info: bool,
    has_incremental: bool,
    incremental_arg_indices: Vec<usize>,
    externs: Vec<(String, PathBuf)>,
    has_remap_path_prefix: bool,
    unsupported: bool,
}

fn parse_rustc_args(compiler: &OsStr, args: &[OsString]) -> Option<ParsedRustc> {
    let comp_name = Path::new(compiler)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let is_clippy = matches!(comp_name, "clippy-driver" | "clippy-driver.exe");

    let mut crate_name: Option<String> = None;
    let mut extra_filename = String::new();
    let mut out_dir: Option<PathBuf> = None;
    let mut emits: Vec<String> = Vec::new();
    let mut incremental_arg_indices: Vec<usize> = Vec::new();
    let mut externs: Vec<(String, PathBuf)> = Vec::new();
    let mut has_remap_path_prefix = false;
    let mut unsupported = false;

    let mut i = 0usize;
    // Cargo invokes `clippy-driver rustc <args...>`: skip the leading `rustc` token.
    if is_clippy && args.first().and_then(|a| a.to_str()) == Some("rustc") {
        i = 1;
    }

    while i < args.len() {
        let a = args[i].to_str()?;
        if matches!(a, "-vV" | "--version" | "-V" | "-h" | "--help" | "-") {
            return None;
        }
        if a == "--print" || a.starts_with("--print=") {
            return None;
        }
        if a.starts_with('@') {
            unsupported = true;
        }
        if a.contains("clippy::cargo") {
            unsupported = true;
        }
        if a == "--remap-path-prefix" {
            has_remap_path_prefix = true;
            i += 2;
            continue;
        }
        if a.starts_with("--remap-path-prefix=") {
            has_remap_path_prefix = true;
            i += 1;
            continue;
        }
        if a == "--crate-name" {
            crate_name = args.get(i + 1).and_then(|v| v.to_str()).map(str::to_string);
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("--crate-name=") {
            crate_name = Some(rest.to_string());
            i += 1;
            continue;
        }
        if a == "--out-dir" {
            out_dir = args.get(i + 1).map(PathBuf::from);
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("--out-dir=") {
            out_dir = Some(PathBuf::from(rest));
            i += 1;
            continue;
        }
        if a == "--emit" {
            if let Some(val) = args.get(i + 1).and_then(|v| v.to_str()) {
                for part in val.split(',') {
                    let kind = part.split('=').next().unwrap_or(part).trim();
                    if !kind.is_empty() {
                        emits.push(kind.to_string());
                    }
                }
            }
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--emit=") {
            for part in val.split(',') {
                let kind = part.split('=').next().unwrap_or(part).trim();
                if !kind.is_empty() {
                    emits.push(kind.to_string());
                }
            }
            i += 1;
            continue;
        }
        if a == "-C" {
            if let Some(val) = args.get(i + 1).and_then(|v| v.to_str()) {
                if let Some(ef) = val.strip_prefix("extra-filename=") {
                    extra_filename = ef.to_string();
                } else if val.starts_with("incremental=") {
                    incremental_arg_indices.push(i);
                    incremental_arg_indices.push(i + 1);
                } else if val.starts_with("instrument-coverage")
                    || val.starts_with("profile-generate")
                    || val.starts_with("profile-use")
                {
                    unsupported = true;
                }
            }
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("-C") {
            if let Some(ef) = val.strip_prefix("extra-filename=") {
                extra_filename = ef.to_string();
            } else if val.starts_with("incremental=") {
                incremental_arg_indices.push(i);
            } else if val.starts_with("instrument-coverage")
                || val.starts_with("profile-generate")
                || val.starts_with("profile-use")
            {
                unsupported = true;
            }
            i += 1;
            continue;
        }
        if a == "--extern" {
            if let Some(val) = args.get(i + 1).and_then(|v| v.to_str()) {
                if let Some((name, path)) = parse_extern_spec(val) {
                    externs.push((name, path));
                }
            }
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--extern=") {
            if let Some((name, path)) = parse_extern_spec(val) {
                externs.push((name, path));
            }
            i += 1;
            continue;
        }
        i += 1;
    }

    let crate_name = crate_name?;
    let out_dir = out_dir?;
    let has_dep_info = emits.iter().any(|e| e == "dep-info");
    let metadata_only = !emits.is_empty()
        && emits.iter().any(|e| e == "metadata")
        && emits.iter().all(|e| e == "metadata" || e == "dep-info");
    let has_incremental = !incremental_arg_indices.is_empty();

    Some(ParsedRustc {
        is_clippy,
        crate_name,
        extra_filename,
        out_dir,
        metadata_only,
        has_dep_info,
        has_incremental,
        incremental_arg_indices,
        externs,
        has_remap_path_prefix,
        unsupported,
    })
}

fn parse_extern_spec(spec: &str) -> Option<(String, PathBuf)> {
    // Handles `foo=/path/to/libfoo.rlib` and `noprelude:foo=/path/...`.
    let (lhs, rhs) = spec.split_once('=')?;
    if rhs.is_empty() {
        return None;
    }
    Some((lhs.to_string(), PathBuf::from(rhs)))
}

fn passthrough_rustc(compiler: &OsStr, args: &[OsString]) -> ExitCode {
    let status = Command::new(compiler).args(args).status();
    match status {
        Ok(s) => ExitCode::from(s.code().unwrap_or(1) as u8),
        Err(e) => {
            eprintln!("cow-wt rustc-wrap: failed to run {}: {e}", compiler.to_string_lossy());
            ExitCode::FAILURE
        }
    }
}

/// Check whether `out_dir` already holds a compiled artifact for this crate + extra_filename.
fn existing_artifact_in_out_dir(out_dir: &Path, crate_name: &str, extra_filename: &str) -> bool {
    let Ok(rd) = fs::read_dir(out_dir) else {
        return false;
    };
    let lib_prefix = format!("lib{crate_name}");
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(s) = name.to_str() else {
            continue;
        };
        if s.ends_with(".d") || s.starts_with('.') {
            continue;
        }
        if !extra_filename.is_empty() {
            let stem = s.split('.').next().unwrap_or(s);
            if stem == format!("{lib_prefix}{extra_filename}")
                || stem == format!("{crate_name}{extra_filename}")
            {
                return true;
            }
        } else if s == crate_name
            || s == format!("{crate_name}.exe")
            || s == format!("{lib_prefix}.rlib")
            || s == format!("{lib_prefix}.rmeta")
        {
            return true;
        }
    }
    false
}

/// Identify the active `rustc` / `clippy-driver` version without breaking rustup proxies
/// (invokes `compiler` directly, never its canonicalized `rustup` target).
fn rustc_version_identity(_store: &BuildStore, compiler: &OsStr, is_clippy: bool) -> Option<String> {
    if !is_clippy {
        if let Ok(pre) = env::var("__COW_WT_RUSTC_VV") {
            if !pre.trim().is_empty() {
                return Some(pre);
            }
        }
    }
    let mut cmd = Command::new(compiler);
    if is_clippy {
        cmd.arg("--version");
    } else {
        cmd.arg("-vV");
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

fn hex_digest(bytes: impl AsRef<[u8]>) -> String {
    let mut s = String::with_capacity(bytes.as_ref().len() * 2);
    for b in bytes.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

/// Fast sidecar ID lookup for `--extern` artifacts stored in `<out_dir>/.cow-ids/<filename>.id`.
fn sidecar_id_path(artifact: &Path) -> Option<PathBuf> {
    let parent = artifact.parent()?;
    let name = artifact.file_name()?.to_str()?;
    Some(parent.join(".cow-ids").join(format!("{name}.id")))
}

fn write_sidecar_id(artifact: &Path, unit_key: &str, file_sha: &str) {
    let Some(sidecar) = sidecar_id_path(artifact) else {
        return;
    };
    let Ok(meta) = fs::metadata(artifact) else {
        return;
    };
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    if let Some(p) = sidecar.parent() {
        let _ = fs::create_dir_all(p);
    }
    let body = format!("{}:{}:{unit_key}:{file_sha}\n", meta.len(), mtime_ns);
    let _ = fs::write(&sidecar, body);
}

fn extern_identity(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    if let Some(sidecar) = sidecar_id_path(path) {
        if let Ok(text) = fs::read_to_string(&sidecar) {
            let parts: Vec<&str> = text.trim().splitn(4, ':').collect();
            if parts.len() == 4
                && parts[0].parse::<u64>().ok() == Some(meta.len())
                && parts[1].parse::<u128>().ok() == Some(mtime_ns)
            {
                // Return the exact same `sha:{size}:{file_sha}` format as the fallback path so
                // keys are 100% identical whether or not a sidecar was present.
                return Some(format!("sha:{}:{}", meta.len(), parts[3]));
            }
        }
    }
    let (sha, sz) = sha256_file_nofollow(path).ok()?;
    Some(format!("sha:{sz}:{sha}"))
}

fn normalize_output_stream(
    raw: &[u8],
    ws_roots: &[String],
    target_root: Option<&str>,
    out_dir_str: &str,
    build_out_dir: Option<&str>,
    crate_name: &str,
) -> Vec<u8> {
    let mut cur = String::from_utf8_lossy(raw).into_owned();
    let out_ph = format!("{OUT_DIR_PLACEHOLDER_PREFIX}{crate_name}");
    for (needle, repl) in build_path_replacements(ws_roots, target_root, out_dir_str, build_out_dir, &out_ph) {
        if !needle.is_empty() {
            let escaped = needle.replace('\\', "\\\\");
            if escaped != needle && cur.contains(&escaped) {
                cur = cur.replace(&escaped, &repl);
            }
            if cur.contains(&needle) {
                cur = cur.replace(&needle, &repl);
            }
        }
    }
    cur.into_bytes()
}

fn expand_output_stream(
    raw: &[u8],
    ws_root: Option<&str>,
    target_root: Option<&str>,
    out_dir_str: &str,
    build_out_dir: Option<&str>,
    crate_name: &str,
    json_mode: bool,
) -> Vec<u8> {
    let mut cur = String::from_utf8_lossy(raw).into_owned();
    let out_ph = format!("{OUT_DIR_PLACEHOLDER_PREFIX}{crate_name}");
    let fmt = |p: &str| -> String {
        if json_mode && cfg!(windows) {
            p.replace('\\', "\\\\")
        } else {
            p.to_string()
        }
    };
    if let Some(bo) = build_out_dir {
        if cur.contains(&out_ph) {
            cur = cur.replace(&out_ph, &fmt(bo));
        }
    }
    if cur.contains(TARGET_OUT_PLACEHOLDER) {
        cur = cur.replace(TARGET_OUT_PLACEHOLDER, &fmt(out_dir_str));
    }
    if let Some(tr) = target_root {
        if cur.contains(TARGET_ROOT_PLACEHOLDER) {
            cur = cur.replace(TARGET_ROOT_PLACEHOLDER, &fmt(tr));
        }
    }
    if let Some(ws) = ws_root {
        if cur.contains(WS_PLACEHOLDER) {
            cur = cur.replace(WS_PLACEHOLDER, &fmt(ws));
        }
    }
    cur.into_bytes()
}

fn build_path_replacements(
    ws_roots: &[String],
    target_root: Option<&str>,
    out_dir_str: &str,
    build_out_dir: Option<&str>,
    out_ph: &str,
) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    if let Some(bo) = build_out_dir {
        if !bo.is_empty() {
            pairs.push((bo.to_string(), out_ph.to_string()));
        }
    }
    if !out_dir_str.is_empty() {
        pairs.push((out_dir_str.to_string(), TARGET_OUT_PLACEHOLDER.to_string()));
    }
    if let Some(tr) = target_root {
        if !tr.is_empty() {
            pairs.push((tr.to_string(), TARGET_ROOT_PLACEHOLDER.to_string()));
        }
    }
    for ws in ws_roots {
        if !ws.is_empty() {
            pairs.push((ws.clone(), WS_PLACEHOLDER.to_string()));
        }
    }
    // Longest paths first so nested out_dir / target_root match before workspace_root.
    pairs.sort_by_key(|p| std::cmp::Reverse(p.0.len()));
    pairs
}

fn normalize_str_path(
    s: &str,
    ws_roots: &[String],
    target_root: Option<&str>,
    out_dir_str: &str,
    build_out_dir: Option<&str>,
    crate_name: &str,
) -> String {
    let mut cur = s.to_string();
    let out_ph = format!("{OUT_DIR_PLACEHOLDER_PREFIX}{crate_name}");
    for (needle, repl) in build_path_replacements(ws_roots, target_root, out_dir_str, build_out_dir, &out_ph) {
        if cur.contains(&needle) {
            cur = cur.replace(&needle, &repl);
        }
    }
    cur
}

fn expand_str_path(
    s: &str,
    ws_root: Option<&str>,
    target_root: Option<&str>,
    out_dir_str: &str,
    build_out_dir: Option<&str>,
    crate_name: &str,
) -> String {
    let mut cur = s.to_string();
    let out_ph = format!("{OUT_DIR_PLACEHOLDER_PREFIX}{crate_name}");
    if let Some(bo) = build_out_dir {
        if cur.contains(&out_ph) {
            cur = cur.replace(&out_ph, bo);
        }
    }
    if cur.contains(TARGET_OUT_PLACEHOLDER) {
        cur = cur.replace(TARGET_OUT_PLACEHOLDER, out_dir_str);
    }
    if let Some(tr) = target_root {
        if cur.contains(TARGET_ROOT_PLACEHOLDER) {
            cur = cur.replace(TARGET_ROOT_PLACEHOLDER, tr);
        }
    }
    if let Some(ws) = ws_root {
        if cur.contains(WS_PLACEHOLDER) {
            cur = cur.replace(WS_PLACEHOLDER, ws);
        }
    }
    cur
}

/// Hash the contents of a build script's `OUT_DIR` (if present and reasonably sized).
fn hash_build_out_dir(dir: &Path) -> Option<String> {
    if !dir.is_dir() {
        return Some(String::new());
    }
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    let mut total_bytes = 0u64;
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else {
            return None;
        };
        for item in rd.flatten() {
            let p = item.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                return None;
            };
            if meta.file_type().is_symlink() {
                return None;
            }
            if meta.is_dir() {
                stack.push(p);
            } else if meta.is_file() {
                total_bytes = total_bytes.saturating_add(meta.len());
                if entries.len() >= 2048 || total_bytes > 256 * 1024 * 1024 {
                    return None;
                }
                let rel = p.strip_prefix(dir).ok()?.to_string_lossy().replace('\\', "/");
                entries.push((rel, p));
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut h = Sha256::new();
    h.update(b"cow-wt-out-dir-v1\0");
    for (rel, p) in entries {
        let (sha, sz) = sha256_file_nofollow(&p).ok()?;
        h.update(rel.as_bytes());
        h.update(b"=");
        h.update(sz.to_le_bytes());
        h.update(sha.as_bytes());
        h.update(b"\0");
    }
    Some(hex_digest(h.finalize()))
}

struct ParsedDepInfo {
    outputs: Vec<PathBuf>,
    dep_files: Vec<String>,
    env_vars: Vec<String>,
}

/// Parse a rustc `.d` dep-info file into output paths, input file paths, and `# env-dep:` names.
fn parse_dep_info(text: &str) -> ParsedDepInfo {
    let mut outputs = Vec::new();
    let mut dep_files = Vec::new();
    let mut env_vars = Vec::new();

    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("# env-dep:") {
            let name = rest.split('=').next().unwrap_or(rest).trim();
            if !name.is_empty() && !env_vars.iter().any(|e| e == name) {
                env_vars.push(name.to_string());
            }
            continue;
        }
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        // Split on the first unescaped `: ` (careful on Windows drive letters `C:\...`!).
        let Some(colon_pos) = find_dep_colon(line) else {
            continue;
        };
        let lhs = &line[..colon_pos];
        let rhs = &line[colon_pos + 1..];
        for tok in split_dep_tokens(lhs) {
            if !tok.is_empty() {
                outputs.push(PathBuf::from(tok));
            }
        }
        for tok in split_dep_tokens(rhs) {
            if !tok.is_empty() && !dep_files.iter().any(|f| f == &tok) {
                dep_files.push(tok);
            }
        }
    }

    dep_files.sort();
    env_vars.sort();
    ParsedDepInfo {
        outputs,
        dep_files,
        env_vars,
    }
}

fn find_dep_colon(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b':' {
            let next = bytes.get(i + 1).copied();
            // On Windows `C:\` has `\` right after `:`, whereas make rules have `: ` or EOL.
            if matches!(next, None | Some(b' ') | Some(b'\t')) {
                return Some(i);
            }
        }
    }
    None
}

fn split_dep_tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&' ') {
            cur.push(' ');
            chars.next();
        } else if c.is_ascii_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn compute_input_hash(
    dep_set: &DepSetRecord,
    ws_spellings: &[String],
    ws_root_str: Option<&str>,
    target_root_str: Option<&str>,
    out_dir_str: &str,
    build_out_dir: Option<&str>,
    crate_name: &str,
    cwd: &Path,
) -> Option<String> {
    let mut h = Sha256::new();
    h.update(b"cow-wt-inputs-v1\0");
    for norm_file in &dep_set.files {
        let expanded = expand_str_path(
            norm_file,
            ws_root_str,
            target_root_str,
            out_dir_str,
            build_out_dir,
            crate_name,
        );
        let p = PathBuf::from(&expanded);
        let full = if p.is_absolute() { p } else { cwd.join(p) };
        let (sha, sz) = sha256_file_nofollow(&full).ok()?;
        h.update(norm_file.as_bytes());
        h.update(b"=");
        h.update(sz.to_le_bytes());
        h.update(sha.as_bytes());
        h.update(b"\0");
    }
    for var in &dep_set.env_vars {
        h.update(b"env:");
        h.update(var.as_bytes());
        h.update(b"=");
        match env::var_os(var) {
            Some(v) => {
                h.update(b"1:");
                // Normalize OUT_DIR / target / workspace paths so crates doing
                // `include!(concat!(env!("OUT_DIR"), "/..."))` match across worktrees
                // (OUT_DIR contents are already hashed in base_key's OUT_DIR_HASH).
                let norm = normalize_str_path(
                    &v.to_string_lossy(),
                    ws_spellings,
                    target_root_str,
                    out_dir_str,
                    build_out_dir,
                    crate_name,
                );
                h.update(norm.as_bytes());
            }
            None => {
                h.update(b"0");
            }
        }
        h.update(b"\0");
    }
    Some(hex_digest(h.finalize()))
}

fn file_contains_bytes(path: &Path, needle: &[u8]) -> bool {
    if needle.is_empty() {
        return false;
    }
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    bytes.windows(needle.len()).any(|w| w == needle)
}

fn find_clippy_toml(start: &Path) -> Option<PathBuf> {
    if let Ok(dir) = env::var("CLIPPY_CONF_DIR") {
        let p = PathBuf::from(dir);
        for name in ["clippy.toml", ".clippy.toml"] {
            let cand = p.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
        return None;
    }
    let mut cur = start.to_path_buf();
    loop {
        for name in ["clippy.toml", ".clippy.toml"] {
            let cand = cur.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
        let Some(p) = cur.parent() else {
            break;
        };
        if p == cur {
            break;
        }
        cur = p.to_path_buf();
    }
    None
}

fn verbose_log(msg: &str) {
    if env::var("COW_WT_VERBOSE").as_deref() == Ok("1") {
        eprintln!("cow-wt: {msg}");
    }
}

fn run_wrapper(compiler: &OsStr, args: &[OsString]) -> ExitCode {
    if env::var("COW_WT_STORE").as_deref() == Ok("0") {
        return passthrough_rustc(compiler, args);
    }

    let Some(parsed) = parse_rustc_args(compiler, args) else {
        return passthrough_rustc(compiler, args);
    };
    if parsed.unsupported || !parsed.has_dep_info {
        return passthrough_rustc(compiler, args);
    }

    // Decide whether to strip `-C incremental` (Forge's first-build dev-cache trick):
    // - Metadata-only (`check` / `clippy`): always cacheable; strip `-C incremental` so store works.
    // - Codegen builds (`build` / `test`): if `-C incremental` is set, only strip it when
    //   `CARGO_INCREMENTAL` is unset AND `out_dir` does not already hold an artifact for this
    //   crate (fresh worktree!). Once an artifact exists (subsequent edits), stay incremental.
    let mut strip_incremental = false;
    if parsed.has_incremental {
        if parsed.metadata_only
            || (env::var_os("CARGO_INCREMENTAL").is_none()
                && !existing_artifact_in_out_dir(
                    &parsed.out_dir,
                    &parsed.crate_name,
                    &parsed.extra_filename,
                ))
        {
            strip_incremental = true;
        } else {
            return passthrough_rustc(compiler, args);
        }
    }

    let store = BuildStore::open(Some(&parsed.out_dir));
    let Some(comp_id) = rustc_version_identity(&store, compiler, parsed.is_clippy) else {
        return passthrough_rustc(compiler, args);
    };
    let Ok(cwd) = env::current_dir() else {
        return passthrough_rustc(compiler, args);
    };

    // Determine workspace root for cross-worktree relocation.
    let raw_ws_root = env::var_os(WORKSPACE_ROOT_ENV)
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("CARGO_MANIFEST_DIR")
                .map(PathBuf::from)
                .and_then(|p| find_workspace_root(&p))
        })
        .or_else(|| find_workspace_root(&cwd));

    let relocate_ws = env::var("COW_WT_RELOCATE_WORKSPACE").as_deref() != Ok("0")
        && !parsed.is_clippy
        && !parsed.has_remap_path_prefix
        && raw_ws_root.is_some();

    let mut ws_spellings: Vec<String> = Vec::new();
    let ws_primary_str: Option<String> = if relocate_ws {
        if let Some(ws) = &raw_ws_root {
            let s1 = ws.to_string_lossy().into_owned();
            ws_spellings.push(s1.clone());
            let canon = platform::clean_canonicalize(ws);
            let s2 = canon.to_string_lossy().into_owned();
            if s2 != s1 {
                ws_spellings.push(s2);
            }
            Some(s1)
        } else {
            None
        }
    } else {
        None
    };

    let out_dir_str = parsed.out_dir.to_string_lossy().into_owned();
    let target_root_str = infer_target_root(&parsed.out_dir)
        .map(|p| p.to_string_lossy().into_owned());
    let build_out_dir = env::var("OUT_DIR").ok().filter(|s| !s.is_empty());

    // Hash build-script OUT_DIR contents if present.
    let out_dir_content_hash = if let Some(bo) = &build_out_dir {
        match hash_build_out_dir(Path::new(bo)) {
            Some(h) => h,
            None => return passthrough_rustc(compiler, args),
        }
    } else {
        String::new()
    };

    // Resolve --extern identities.
    let mut extern_ids: Vec<(String, String)> = Vec::with_capacity(parsed.externs.len());
    for (name, p) in &parsed.externs {
        let Some(eid) = extern_identity(p) else {
            return passthrough_rustc(compiler, args);
        };
        extern_ids.push((name.clone(), eid));
    }
    extern_ids.sort();

    // Build effective rustc command arguments (dropping `-C incremental` if stripping, and adding
    // `--remap-path-prefix` when relocating workspace / OUT_DIR).
    let mut exec_args: Vec<OsString> = Vec::with_capacity(args.len() + 6);
    for (idx, a) in args.iter().enumerate() {
        if strip_incremental && parsed.incremental_arg_indices.contains(&idx) {
            continue;
        }
        exec_args.push(a.clone());
    }
    if relocate_ws {
        for sp in &ws_spellings {
            exec_args.push(OsString::from(format!(
                "--remap-path-prefix={sp}={WS_PLACEHOLDER}"
            )));
        }
        if let Some(bo) = &build_out_dir {
            exec_args.push(OsString::from(format!(
                "--remap-path-prefix={bo}={OUT_DIR_PLACEHOLDER_PREFIX}{}",
                parsed.crate_name
            )));
        }
    }

    // Compute deterministic base_key.
    let dump_key = env::var("COW_WT_DUMP_KEY").ok().as_deref() == Some(parsed.crate_name.as_str());
    let mut key_debug = if dump_key { Some(String::new()) } else { None };
    let mut key_h = Sha256::new();
    let mut feed = |bytes: &[u8]| {
        key_h.update(bytes);
        if let Some(buf) = &mut key_debug {
            buf.push_str(&String::from_utf8_lossy(bytes).replace('\0', "|"));
        }
    };
    feed(b"cow-wt-rustc-unit-v1\0");
    feed(if parsed.is_clippy {
        b"clippy\0".as_slice()
    } else {
        b"rustc\0".as_slice()
    });
    feed(if relocate_ws { b"reloc1\0" } else { b"reloc0\0" });
    feed(comp_id.as_bytes());
    feed(b"\0");

    // Working directory (relocated when relocate_ws).
    let cwd_norm = normalize_str_path(
        &cwd.to_string_lossy(),
        &ws_spellings,
        target_root_str.as_deref(),
        &out_dir_str,
        build_out_dir.as_deref(),
        &parsed.crate_name,
    );
    feed(b"cwd=");
    feed(cwd_norm.as_bytes());
    feed(b"\0");

    // Normalized rustc arguments (normalizing target_root so Cargo 1.100+ per-crate build dirs match).
    let mut i = 0usize;
    while i < exec_args.len() {
        let a = exec_args[i].to_string_lossy();
        if a == "--remap-path-prefix" || a.starts_with("--remap-path-prefix=") {
            // Our own remaps are covered by `reloc1`; don't embed worktree path in key!
            if a == "--remap-path-prefix" {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if a == "-L" {
            if let Some(next) = exec_args.get(i + 1) {
                let ns = next.to_string_lossy();
                let norm = normalize_str_path(
                    &ns,
                    &ws_spellings,
                    target_root_str.as_deref(),
                    &out_dir_str,
                    build_out_dir.as_deref(),
                    &parsed.crate_name,
                );
                feed(b"-L\0");
                feed(norm.as_bytes());
                feed(b"\0");
            }
            i += 2;
            continue;
        }
        if a == "--extern" {
            // Covered by content-hashed extern_ids below.
            i += 2;
            continue;
        }
        if a.starts_with("--extern=") {
            i += 1;
            continue;
        }
        let norm = normalize_str_path(
            &a,
            &ws_spellings,
            target_root_str.as_deref(),
            &out_dir_str,
            build_out_dir.as_deref(),
            &parsed.crate_name,
        );
        feed(norm.as_bytes());
        feed(b"\0");
        i += 1;
    }

    // Externs by identity.
    feed(b"EXTERNS\0");
    for (name, eid) in &extern_ids {
        feed(name.as_bytes());
        feed(b"=");
        feed(eid.as_bytes());
        feed(b"\0");
    }

    // Build-script OUT_DIR contents.
    feed(b"OUT_DIR_HASH=");
    feed(out_dir_content_hash.as_bytes());
    feed(b"\0");

    // Sorted relevant environment variables.
    let mut env_map: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in env::vars() {
        let relevant = k.starts_with("CARGO_PKG_")
            || k.starts_with("CARGO_CFG_")
            || k.starts_with("CARGO_FEATURE_")
            || matches!(
                k.as_str(),
                "CARGO_CRATE_NAME"
                    | "CARGO_BIN_NAME"
                    | "CARGO_PRIMARY_PACKAGE"
                    | "CARGO_MANIFEST_DIR"
                    | "CARGO_MANIFEST_PATH"
                    | "OPT_LEVEL"
                    | "DEBUG"
                    | "PROFILE"
                    | "TARGET"
                    | "HOST"
                    | "RUSTC_BOOTSTRAP"
                    | "SDKROOT"
                    | "DEVELOPER_DIR"
                    | "MACOSX_DEPLOYMENT_TARGET"
            )
            || (parsed.is_clippy
                && matches!(
                    k.as_str(),
                    "CLIPPY_ARGS" | "CLIPPY_CONF_DIR" | "CLIPPY_DISABLE_DOCS_LINKS" | "SYSROOT"
                ));
        if relevant {
            let norm = normalize_str_path(
                &v,
                &ws_spellings,
                target_root_str.as_deref(),
                &out_dir_str,
                build_out_dir.as_deref(),
                &parsed.crate_name,
            );
            env_map.insert(k, norm);
        }
    }
    for (k, v) in &env_map {
        feed(k.as_bytes());
        feed(b"=");
        feed(v.as_bytes());
        feed(b"\0");
    }

    if parsed.is_clippy {
        let start = env::var_os("CARGO_MANIFEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| cwd.clone());
        if let Some(ct) = find_clippy_toml(&start) {
            if let Ok((sha, _)) = sha256_file_nofollow(&ct) {
                feed(b"clippy_toml=");
                feed(sha.as_bytes());
                feed(b"\0");
            }
        }
        let manifest_toml = start.join("Cargo.toml");
        if let Ok((sha, _)) = sha256_file_nofollow(&manifest_toml) {
            feed(b"pkg_toml=");
            feed(sha.as_bytes());
            feed(b"\0");
        }
    }

    let base_key = hex_digest(key_h.finalize());
    if let Some(buf) = key_debug {
        eprintln!("COW_WT_KEY[{}]={base_key}\n{buf}", parsed.crate_name);
    }

    // 1. Two-stage lookup in store.
    if let Some(deps_idx) = store.load_deps_index(&base_key) {
        for dep_set in &deps_idx.dep_sets {
            let Some(input_hash) = compute_input_hash(
                dep_set,
                &ws_spellings,
                ws_primary_str.as_deref(),
                target_root_str.as_deref(),
                &out_dir_str,
                build_out_dir.as_deref(),
                &parsed.crate_name,
                &cwd,
            ) else {
                continue;
            };
            let Some(manifest) = store.load_unit_manifest(&base_key, &input_hash) else {
                continue;
            };
            if restore_unit_outputs(
                &store,
                &manifest,
                &parsed.out_dir,
                ws_primary_str.as_deref(),
                target_root_str.as_deref(),
                &out_dir_str,
                build_out_dir.as_deref(),
                &parsed.crate_name,
            ) {
                let json_mode = args
                    .iter()
                    .any(|a| a.to_string_lossy().contains("error-format=json") || a.to_string_lossy() == "json");
                if !manifest.stdout.is_empty() {
                    let expanded = expand_output_stream(
                        &manifest.stdout,
                        ws_primary_str.as_deref(),
                        target_root_str.as_deref(),
                        &out_dir_str,
                        build_out_dir.as_deref(),
                        &parsed.crate_name,
                        json_mode,
                    );
                    let _ = io::stdout().write_all(&expanded);
                }
                if !manifest.stderr.is_empty() {
                    let expanded = expand_output_stream(
                        &manifest.stderr,
                        ws_primary_str.as_deref(),
                        target_root_str.as_deref(),
                        &out_dir_str,
                        build_out_dir.as_deref(),
                        &parsed.crate_name,
                        json_mode,
                    );
                    let _ = io::stderr().write_all(&expanded);
                }
                return ExitCode::SUCCESS;
            }
        }
    }

    // 2. Cache miss: execute real compiler.
    let out = Command::new(compiler).args(&exec_args).output();
    let Ok(out) = out else {
        return passthrough_rustc(compiler, args);
    };
    if !out.status.success() {
        if !out.stdout.is_empty() {
            let _ = io::stdout().write_all(&out.stdout);
        }
        if !out.stderr.is_empty() {
            let _ = io::stderr().write_all(&out.stderr);
        }
        return ExitCode::from(out.status.code().unwrap_or(1) as u8);
    }

    // 3. Parse emitted `.d` dep-info and store outputs BEFORE forwarding Cargo JSON artifact
    // notifications on stderr, so downstream pipelined crates see populated `.cow-ids` sidecars.
    let forward_streams = |stdout: &[u8], stderr: &[u8]| {
        if !stdout.is_empty() {
            let _ = io::stdout().write_all(stdout);
        }
        if !stderr.is_empty() {
            let _ = io::stderr().write_all(stderr);
        }
    };

    let dep_info_path = parsed
        .out_dir
        .join(format!("{}{}.d", parsed.crate_name, parsed.extra_filename));
    let Ok(dep_info_raw) = fs::read_to_string(&dep_info_path) else {
        verbose_log(&format!(
            "skip {}: missing dep-info {}",
            parsed.crate_name,
            dep_info_path.display()
        ));
        forward_streams(&out.stdout, &out.stderr);
        return ExitCode::SUCCESS;
    };
    let parsed_deps = parse_dep_info(&dep_info_raw);

    // Soundness guard 1: if crate read CARGO_MANIFEST_DIR / CARGO_MANIFEST_PATH via env!(),
    // never share across checkouts.
    if relocate_ws
        && parsed_deps
            .env_vars
            .iter()
            .any(|v| v == "CARGO_MANIFEST_DIR" || v == "CARGO_MANIFEST_PATH")
    {
        verbose_log(&format!("skip {}: reads CARGO_MANIFEST_DIR", parsed.crate_name));
        forward_streams(&out.stdout, &out.stderr);
        return ExitCode::SUCCESS;
    }

    // Identify exact output files created by this invocation (from `.d` LHS + matching extra_filename).
    let output_paths = collect_unit_outputs(&parsed, &parsed_deps, &dep_info_path);
    if output_paths.is_empty() {
        verbose_log(&format!("skip {}: no outputs collected", parsed.crate_name));
        forward_streams(&out.stdout, &out.stderr);
        return ExitCode::SUCCESS;
    }

    // Soundness guard 2: if any non-dep-info output embeds the literal checkout path, do not
    // store under a relocated key.
    if relocate_ws {
        for out_p in &output_paths {
            if out_p == &dep_info_path {
                continue;
            }
            for sp in &ws_spellings {
                if file_contains_bytes(out_p, sp.as_bytes()) {
                    verbose_log(&format!(
                        "skip {}: output {} embeds workspace path {}",
                        parsed.crate_name,
                        out_p.display(),
                        sp
                    ));
                    forward_streams(&out.stdout, &out.stderr);
                    return ExitCode::SUCCESS;
                }
            }
        }
    }

    // Normalize dep files and compute input_hash.
    let mut norm_files: Vec<String> = Vec::with_capacity(parsed_deps.dep_files.len());
    for df in &parsed_deps.dep_files {
        let p = Path::new(df);
        // Skip storing if a dep lives inside target out_dir (transient generated file).
        if p.starts_with(&parsed.out_dir) {
            verbose_log(&format!("skip {}: dep inside out_dir: {}", parsed.crate_name, df));
            forward_streams(&out.stdout, &out.stderr);
            return ExitCode::SUCCESS;
        }
        norm_files.push(normalize_str_path(
            df,
            &ws_spellings,
            target_root_str.as_deref(),
            &out_dir_str,
            build_out_dir.as_deref(),
            &parsed.crate_name,
        ));
    }
    let dep_set = DepSetRecord {
        files: norm_files,
        env_vars: parsed_deps.env_vars,
    };
    let Some(input_hash) = compute_input_hash(
        &dep_set,
        &ws_spellings,
        ws_primary_str.as_deref(),
        target_root_str.as_deref(),
        &out_dir_str,
        build_out_dir.as_deref(),
        &parsed.crate_name,
        &cwd,
    ) else {
        forward_streams(&out.stdout, &out.stderr);
        return ExitCode::SUCCESS;
    };

    if store.ensure_layout().is_err() {
        forward_streams(&out.stdout, &out.stderr);
        return ExitCode::SUCCESS;
    }

    // Ingest outputs into blob store.
    let mut stored_outputs: Vec<StoredOutput> = Vec::with_capacity(output_paths.len());
    let unit_id_tag = format!("{base_key}-{input_hash}");

    for out_p in &output_paths {
        let Ok(rel) = out_p.strip_prefix(&parsed.out_dir) else {
            forward_streams(&out.stdout, &out.stderr);
            return ExitCode::SUCCESS;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if out_p == &dep_info_path {
            let norm_d = normalize_str_path(
                &dep_info_raw,
                &ws_spellings,
                target_root_str.as_deref(),
                &out_dir_str,
                build_out_dir.as_deref(),
                &parsed.crate_name,
            );
            let norm_bytes = norm_d.as_bytes();
            let sha = sha256_bytes(norm_bytes);
            if let Ok(blob_dst) = store.blob_path(&sha) {
                if !blob_dst.exists() && store.write_atomic_private(&blob_dst, norm_bytes).is_err() {
                    forward_streams(&out.stdout, &out.stderr);
                    return ExitCode::SUCCESS;
                }
            } else {
                forward_streams(&out.stdout, &out.stderr);
                return ExitCode::SUCCESS;
            }
            stored_outputs.push(StoredOutput {
                rel_path: rel_str,
                sha256: sha,
                size: norm_bytes.len() as u64,
                executable: false,
                is_dep_info: true,
            });
        } else {
            let executable = is_file_executable(out_p);
            let Ok((sha, sz)) = store.put_blob_from_file(out_p) else {
                forward_streams(&out.stdout, &out.stderr);
                return ExitCode::SUCCESS;
            };
            write_sidecar_id(out_p, &unit_id_tag, &sha);
            stored_outputs.push(StoredOutput {
                rel_path: rel_str,
                sha256: sha,
                size: sz,
                executable,
                is_dep_info: false,
            });
        }
    }

    // Always normalize target out_dir / build OUT_DIR (and workspace root if relocated) in
    // captured stdout/stderr so Cargo JSON artifact lines and diagnostics point at the active
    // worktree on store hits.
    let stream_ws = if relocate_ws { &ws_spellings[..] } else { &[] };
    let norm_stderr = normalize_output_stream(
        &out.stderr,
        stream_ws,
        target_root_str.as_deref(),
        &out_dir_str,
        build_out_dir.as_deref(),
        &parsed.crate_name,
    );
    let norm_stdout = normalize_output_stream(
        &out.stdout,
        stream_ws,
        target_root_str.as_deref(),
        &out_dir_str,
        build_out_dir.as_deref(),
        &parsed.crate_name,
    );

    let manifest = RustUnitManifest {
        version: 1,
        base_key: base_key.clone(),
        input_hash,
        crate_name: parsed.crate_name,
        relocated_workspace: relocate_ws,
        created_unix: now_unix_secs(),
        outputs: stored_outputs,
        stdout: norm_stdout,
        stderr: norm_stderr,
    };
    if store.save_unit_manifest(&manifest).is_ok() {
        let _ = store.save_deps_index(&base_key, dep_set);
    }

    forward_streams(&out.stdout, &out.stderr);
    ExitCode::SUCCESS
}

fn collect_unit_outputs(
    parsed: &ParsedRustc,
    parsed_deps: &ParsedDepInfo,
    dep_info_path: &Path,
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if p.is_file() && p.starts_with(&parsed.out_dir) && !out.contains(&p) {
            out.push(p);
        }
    };

    push_unique(dep_info_path.to_path_buf());
    for p in &parsed_deps.outputs {
        push_unique(p.clone());
    }

    // Also pick up any companion artifacts in out_dir with our exact crate_name + extra_filename
    // (e.g., `.rmeta` emitted alongside `.rlib`, or `.pdb`/`.dSYM` companions).
    if !parsed.extra_filename.is_empty() {
        let lib_stem = format!("lib{}{}", parsed.crate_name, parsed.extra_filename);
        let bin_stem = format!("{}{}", parsed.crate_name, parsed.extra_filename);
        if let Ok(rd) = fs::read_dir(&parsed.out_dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let Some(fname) = p.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if fname.starts_with('.') {
                    continue;
                }
                let stem = fname.split('.').next().unwrap_or(fname);
                if stem == lib_stem || stem == bin_stem {
                    push_unique(p);
                }
            }
        }
    }

    out.sort();
    out
}

fn restore_unit_outputs(
    store: &BuildStore,
    manifest: &RustUnitManifest,
    out_dir: &Path,
    ws_root_str: Option<&str>,
    target_root_str: Option<&str>,
    out_dir_str: &str,
    build_out_dir: Option<&str>,
    crate_name: &str,
) -> bool {
    let mut restored_paths: Vec<PathBuf> = Vec::with_capacity(manifest.outputs.len());
    let unit_id_tag = format!("{}-{}", manifest.base_key, manifest.input_hash);

    for item in &manifest.outputs {
        let dst = out_dir.join(&item.rel_path);
        if item.is_dep_info {
            let Some(raw) = store.read_blob_verified(&item.sha256, item.size) else {
                cleanup_partial(&restored_paths);
                return false;
            };
            let text = String::from_utf8_lossy(&raw);
            let expanded = expand_str_path(
                &text,
                ws_root_str,
                target_root_str,
                out_dir_str,
                build_out_dir,
                crate_name,
            );
            if let Some(parent) = dst.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if fs::write(&dst, expanded.as_bytes()).is_err() {
                cleanup_partial(&restored_paths);
                return false;
            }
            restored_paths.push(dst);
        } else {
            let ok = store
                .restore_blob_to_file(&item.sha256, item.size, &dst, item.executable)
                .unwrap_or(false);
            if !ok {
                cleanup_partial(&restored_paths);
                return false;
            }
            write_sidecar_id(&dst, &unit_id_tag, &item.sha256);
            restored_paths.push(dst);
        }
    }
    true
}

fn cleanup_partial(paths: &[PathBuf]) {
    for p in paths {
        let _ = fs::remove_file(p);
    }
}

fn is_file_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|m| (m.permissions().mode() & 0o111) != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}
