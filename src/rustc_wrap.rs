//! CoW-backed Cargo `RUSTC_WRAPPER` and `cow-wt cargo` frontend using stock LLVM `rustc`.
//!
//! Incorporates Forge's build-store techniques on top of `cow-wt`'s 3-OS CoW primitives
//! (Linux Btrfs, macOS APFS, Windows ReFS) and same-volume cache placement:
//! - Content-addressed SHA-256 unit store with CoW-cloned artifact restore
//! - Workspace, target-root, & `OUT_DIR` path relocation (`--remap-path-prefix` + `.d` dep-info
//!   & JSON stream rewriting)
//! - Soundness guards: skip cross-checkout sharing if `env!("CARGO_MANIFEST_DIR")` is read, if
//!   output bytes embed the checkout path, if a proc-macro dylib inspects `CARGO_MANIFEST_DIR`,
//!   or if native link inputs outside `OUT_DIR` cannot be hashed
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
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};

pub const WORKSPACE_ROOT_ENV: &str = "COW_WT_WORKSPACE_ROOT";
const PROBED_VV_ENV: &str = "__COW_WT_RUSTC_VV";
const PROBED_COMPILER_ENV: &str = "__COW_WT_RUSTC_COMPILER";
const PROBED_TOOLCHAIN_ENV: &str = "__COW_WT_RUSTC_TOOLCHAIN";

const WS_PLACEHOLDER: &str = "/cow-workspace";
const TARGET_ROOT_PLACEHOLDER: &str = "/cow-target-root";
const TARGET_OUT_PLACEHOLDER: &str = "/cow-target-out";
const OUT_DIR_PLACEHOLDER_PREFIX: &str = "/cow-out-dir/";

const KNOWN_SUBCOMMANDS: &[&str] = &[
    "add",
    "t3-create",
    "t3-remove",
    "warm",
    "warm-one",
    "refill-pool",
    "copy-ignored",
    "dedupe",
    "cargo",
    "du",
    "store",
    "status",
    "prune",
    "help",
    "-h",
    "--help",
    "-V",
    "--version",
];

/// Detect whether `cow-wt` was invoked as Cargo's `RUSTC_WRAPPER` (via `cow-wt cargo` or direct
/// `RUSTC_WRAPPER=cow-wt`) without ever hijacking normal `cow-wt <subcommand>` invocations from
/// build scripts.
pub fn maybe_dispatch_rustc_wrapper(args: &[OsString]) -> Option<ExitCode> {
    if args.is_empty() {
        return None;
    }
    if let Some(first_str) = args[0].to_str() {
        if KNOWN_SUBCOMMANDS.contains(&first_str) {
            return None;
        }
    }
    let first_name_lower = Path::new(&args[0])
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let looks_like_compiler = matches!(
        first_name_lower.as_str(),
        "rustc"
            | "rustc.exe"
            | "rustc.cmd"
            | "rustc.bat"
            | "clippy-driver"
            | "clippy-driver.exe"
            | "clippy-driver.cmd"
            | "clippy-driver.bat"
    ) || env::var_os("RUSTC").as_deref() == Some(args[0].as_os_str())
        || first_name_lower.contains("rustc")
        || first_name_lower.contains("clippy-driver")
        || args[1..].iter().any(|a| {
            let s = a.to_string_lossy();
            s == "--crate-name" || s.starts_with("--crate-name=") || s == "-vV" || s == "--print"
        });
    if !looks_like_compiler {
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
    let native_wrapper_store = BuildStore::open(Some(&target_hint));

    let cargo_bin = env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let mut cmd = Command::new(&cargo_bin);
    cmd.args(cargo_args);
    cmd.env("RUSTC_WRAPPER", &self_exe);
    cmd.env(WORKSPACE_ROOT_ENV, &ws_root);
    // Do NOT override COW_WT_STORE_DIR here unless the user explicitly set it; each wrapped
    // rustc / native cc invocation resolves its own same-volume store from its actual output dir.
    cmd.env_remove(PROBED_VV_ENV)
        .env_remove(PROBED_COMPILER_ENV)
        .env_remove(PROBED_TOOLCHAIN_ENV);

    let has_plus_toolchain = cargo_args
        .first()
        .and_then(|a| a.to_str())
        .is_some_and(|s| s.starts_with('+'));
    if !has_plus_toolchain {
        let rustc_bin = env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
        if let Ok(vv) = Command::new(&rustc_bin)
            .current_dir(&ws_root)
            .arg("-vV")
            .output()
        {
            if vv.status.success() {
                let text = String::from_utf8_lossy(&vv.stdout).into_owned();
                if !text.trim().is_empty() {
                    let resolved = resolve_on_path(OsStr::new(&rustc_bin))
                        .unwrap_or_else(|| PathBuf::from(&rustc_bin));
                    cmd.env(PROBED_VV_ENV, text);
                    cmd.env(PROBED_COMPILER_ENV, resolved);
                    cmd.env(
                        PROBED_TOOLCHAIN_ENV,
                        env::var_os("RUSTUP_TOOLCHAIN").unwrap_or_default(),
                    );
                }
            }
        }
    }
    native_cache::configure_cargo_env(&mut cmd, &native_wrapper_store);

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
    native_search_dirs: Vec<PathBuf>,
    link_libs: Vec<String>,
    has_custom_link_args: bool,
    #[allow(dead_code)]
    has_custom_linker: bool,
    #[allow(dead_code)]
    links_native_output: bool,
    #[allow(dead_code)]
    target_triple: Option<String>,
    #[allow(dead_code)]
    has_debuginfo: bool,
    #[allow(dead_code)]
    split_debuginfo: Option<String>,
    has_remap_path_prefix: bool,
    unsupported: bool,
}

impl ParsedRustc {
    #[cfg(target_os = "macos")]
    fn is_apple_target(&self) -> bool {
        match &self.target_triple {
            None => true,
            Some(t) => !t.ends_with(".json") && t.contains("-apple-"),
        }
    }
}

fn parse_rustc_args(compiler: &OsStr, args: &[OsString]) -> Option<ParsedRustc> {
    let comp_name = Path::new(compiler)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_clippy = comp_name.contains("clippy-driver");

    let mut crate_name: Option<String> = None;
    let mut extra_filename = String::new();
    let mut out_dir: Option<PathBuf> = None;
    let mut emits: Vec<String> = Vec::new();
    let mut incremental_arg_indices: Vec<usize> = Vec::new();
    let mut externs: Vec<(String, PathBuf)> = Vec::new();
    let mut native_search_dirs: Vec<PathBuf> = Vec::new();
    let mut link_libs: Vec<String> = Vec::new();
    let mut has_custom_link_args = false;
    let mut has_custom_linker = false;
    let mut crate_types: Vec<String> = Vec::new();
    let mut is_test_harness = false;
    let mut target_triple: Option<String> = None;
    let mut has_debuginfo = false;
    let mut split_debuginfo: Option<String> = None;
    let mut has_remap_path_prefix = false;
    let mut unsupported = false;

    let mut i = 0usize;
    if is_clippy && args.first().and_then(|a| a.to_str()) == Some("rustc") {
        i = 1;
    }

    let parse_emit_val = |val: &str, emits: &mut Vec<String>, unsupported: &mut bool| {
        for part in val.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            // Explicit `--emit=kind=path` writes outside `--out-dir`: bypass caching cleanly.
            if trimmed.contains('=') {
                *unsupported = true;
                continue;
            }
            if !matches!(trimmed, "dep-info" | "metadata" | "link") {
                *unsupported = true;
            }
            emits.push(trimmed.to_string());
        }
    };

    let parse_search_dir =
        |val: &str, native_dirs: &mut Vec<PathBuf>, has_custom_link_args: &mut bool| {
            if val.starts_with("dependency=") || val.starts_with("crate=") {
                return;
            }
            if val.starts_with("framework=") {
                *has_custom_link_args = true;
                return;
            }
            let path_part = val
                .strip_prefix("native=")
                .or_else(|| val.strip_prefix("all="))
                .unwrap_or(val);
            if !path_part.is_empty() {
                native_dirs.push(PathBuf::from(path_part));
            }
        };

    while i < args.len() {
        let a = args[i].to_str()?;
        if matches!(a, "-vV" | "--version" | "-V" | "-h" | "--help" | "-") {
            return None;
        }
        if a == "--print" || a.starts_with("--print=") {
            return None;
        }
        if a.starts_with('@') || a.contains("clippy::cargo") {
            unsupported = true;
        }
        if a == "-o" {
            unsupported = true;
            i += 2;
            continue;
        }
        if a.starts_with("-o") && a.len() > 2 {
            unsupported = true;
            i += 1;
            continue;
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
        if a == "-g" {
            has_debuginfo = true;
            i += 1;
            continue;
        }
        if a == "-O" {
            i += 1;
            continue;
        }
        if a == "--test" {
            is_test_harness = true;
            i += 1;
            continue;
        }
        if a == "--target" {
            target_triple = args.get(i + 1).and_then(|v| v.to_str()).map(str::to_string);
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("--target=") {
            target_triple = Some(rest.to_string());
            i += 1;
            continue;
        }
        if a == "--crate-type" {
            if let Some(val) = args.get(i + 1).and_then(|v| v.to_str()) {
                for part in val.split(',') {
                    if !part.is_empty() {
                        crate_types.push(part.to_string());
                    }
                }
            }
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--crate-type=") {
            for part in val.split(',') {
                if !part.is_empty() {
                    crate_types.push(part.to_string());
                }
            }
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
                parse_emit_val(val, &mut emits, &mut unsupported);
            }
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--emit=") {
            parse_emit_val(val, &mut emits, &mut unsupported);
            i += 1;
            continue;
        }
        if a == "-L" {
            if let Some(val) = args.get(i + 1).and_then(|v| v.to_str()) {
                parse_search_dir(val, &mut native_search_dirs, &mut has_custom_link_args);
            }
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("-L") {
            if !val.is_empty() {
                parse_search_dir(val, &mut native_search_dirs, &mut has_custom_link_args);
            }
            i += 1;
            continue;
        }
        if a == "-l" {
            if let Some(val) = args.get(i + 1).and_then(|v| v.to_str()) {
                link_libs.push(val.to_string());
            }
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("-l") {
            if !val.is_empty() {
                link_libs.push(val.to_string());
            }
            i += 1;
            continue;
        }
        if a == "-C"
            || (a.starts_with("-C") && a.len() > 2)
            || a == "--codegen"
            || a.starts_with("--codegen=")
        {
            let separate = a == "-C" || a == "--codegen";
            let maybe_val = if separate {
                args.get(i + 1).and_then(|v| v.to_str())
            } else {
                a.strip_prefix("-C").or_else(|| a.strip_prefix("--codegen="))
            };
            if let Some(val) = maybe_val {
                let (raw_key, opt_val) = match val.split_once('=') {
                    Some((k, v)) => (k, Some(v)),
                    None => (val, None),
                };
                // rustc accepts both `-` and `_` interchangeably in `-C` option names.
                let key = raw_key.replace('_', "-");
                match key.as_str() {
                    "extra-filename" => {
                        if let Some(ef) = opt_val {
                            extra_filename = ef.to_string();
                        }
                    }
                    "incremental" => {
                        if opt_val.is_some() {
                            incremental_arg_indices.push(i);
                            if separate {
                                incremental_arg_indices.push(i + 1);
                            }
                        }
                    }
                    "link-arg" | "link-args" => {
                        has_custom_link_args = true;
                    }
                    "linker" | "linker-flavor" => {
                        has_custom_linker = true;
                    }
                    "debuginfo" => {
                        has_debuginfo = !matches!(opt_val, Some("0" | "none"));
                    }
                    "split-debuginfo" => {
                        if let Some(sd) = opt_val {
                            split_debuginfo = Some(sd.to_string());
                        }
                    }
                    "instrument-coverage" | "profile-generate" | "profile-use" => {
                        unsupported = true;
                    }
                    _ => {}
                }
            }
            i += if separate { 2 } else { 1 };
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
        // Any combined short-option cluster not explicitly handled above (e.g. `-gO`, `-OgC...`,
        // `-OCdebuginfo=2`) passes straight through to stock rustc so flags like `-g` or `-C`
        // tucked inside a cluster can never bypass our guards.
        if a.starts_with('-')
            && !a.starts_with("--")
            && a.len() > 2
            && !matches!(
                a.as_bytes()[1],
                b'A' | b'W' | b'D' | b'F' | b'Z' | b'L' | b'l' | b'C' | b'o'
            )
        {
            unsupported = true;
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
    let links_native_output = is_test_harness
        || crate_types.is_empty()
        || crate_types
            .iter()
            .any(|t| matches!(t.as_str(), "bin" | "dylib" | "cdylib" | "proc-macro"));

    // On macOS, packed split-debuginfo (explicit `split-debuginfo=packed` or rustc's default when
    // debuginfo is enabled without `-C split-debuginfo=`) invokes `dsymutil` and emits a `.dSYM`
    // directory bundle that our regular-file store cannot restore; bypass caching cleanly.
    #[cfg(target_os = "macos")]
    {
        let is_apple = match &target_triple {
            None => true,
            Some(t) => !t.ends_with(".json") && t.contains("-apple-"),
        };
        let uses_packed_dsym = split_debuginfo.as_deref() == Some("packed")
            || (has_debuginfo && split_debuginfo.is_none());
        if !metadata_only && links_native_output && is_apple && uses_packed_dsym {
            unsupported = true;
        }
    }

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
        native_search_dirs,
        link_libs,
        has_custom_link_args,
        has_custom_linker,
        links_native_output,
        target_triple,
        has_debuginfo,
        split_debuginfo,
        has_remap_path_prefix,
        unsupported,
    })
}

fn parse_extern_spec(spec: &str) -> Option<(String, PathBuf)> {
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
            eprintln!(
                "cow-wt rustc-wrap: failed to run {}: {e}",
                compiler.to_string_lossy()
            );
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

fn resolve_on_path(program: &OsStr) -> Option<PathBuf> {
    let p = Path::new(program);
    if p.components().count() > 1 {
        return p.exists().then(|| p.to_path_buf());
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(program);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Identify the exact `compiler` Cargo supplied. Reuses the `cow-wt cargo` pre-probe ONLY when
/// both the resolved compiler path and `RUSTUP_TOOLCHAIN` match what was probed.
fn rustc_version_identity(compiler: &OsStr, is_clippy: bool) -> Option<String> {
    if !is_clippy {
        if let (Some(probed_vv), Some(probed_comp), Some(probed_tc)) = (
            env::var(PROBED_VV_ENV).ok().filter(|s| !s.trim().is_empty()),
            env::var_os(PROBED_COMPILER_ENV),
            env::var_os(PROBED_TOOLCHAIN_ENV),
        ) {
            let cur_tc = env::var_os("RUSTUP_TOOLCHAIN").unwrap_or_default();
            let resolved_comp = resolve_on_path(compiler).unwrap_or_else(|| PathBuf::from(compiler));
            if cur_tc == probed_tc && resolved_comp.as_os_str() == probed_comp.as_os_str() {
                return Some(probed_vv);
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

fn stage_file_atomic_nofollow(
    store: &BuildStore,
    out_root: &Path,
    dst: &Path,
    bytes: &[u8],
) -> io::Result<platform::StagedFile> {
    let (parent, leaf) = platform::SafeParentDir::open_or_create(out_root, dst)?;
    let stage_dir = store.staging_dir();
    parent.stage_atomic_bytes(&leaf, bytes, Some((store.root(), &stage_dir)))
}

fn write_file_atomic_nofollow(
    store: &BuildStore,
    out_root: &Path,
    dst: &Path,
    bytes: &[u8],
) -> io::Result<bool> {
    let (parent, leaf) = platform::SafeParentDir::open_or_create(out_root, dst)?;
    let stage_dir = store.staging_dir();
    parent.write_atomic_bytes(&leaf, bytes, Some((store.root(), &stage_dir)))
}

fn write_sidecar_id(
    store: &BuildStore,
    out_root: &Path,
    artifact: &Path,
    unit_key: &str,
    file_sha: &str,
) {
    let Some(sidecar) = sidecar_id_path(artifact) else {
        return;
    };
    let Ok(meta) = fs::symlink_metadata(artifact) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return;
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let body = format!("{}:{}:{unit_key}:{file_sha}\n", meta.len(), mtime_ns);
    let _ = write_file_atomic_nofollow(store, out_root, &sidecar, body.as_bytes());
}

fn extern_identity(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    if let Some(sidecar) = sidecar_id_path(path) {
        if let Ok(mut f) = platform::open_file_nofollow(&sidecar) {
            use std::io::Read as _;
            let mut text = String::new();
            if f.read_to_string(&mut text).is_ok() {
                let parts: Vec<&str> = text.trim().splitn(4, ':').collect();
                if parts.len() == 4
                    && parts[0].parse::<u64>().ok() == Some(meta.len())
                    && parts[1].parse::<u128>().ok() == Some(mtime_ns)
                {
                    return Some(format!("sha:{}:{}", meta.len(), parts[3]));
                }
            }
        }
    }
    let (sha, sz) = sha256_file_nofollow(path).ok()?;
    Some(format!("sha:{sz}:{sha}"))
}

/// Detect whether any `--extern` is a proc-macro dylib that reads `CARGO_MANIFEST_DIR` (or all
/// proc-macro consumers when `COW_WT_NO_PROC_MACRO_CACHE=1`).
fn has_untracked_proc_macro_extern(externs: &[(String, PathBuf)]) -> bool {
    let strict = env::var("COW_WT_NO_PROC_MACRO_CACHE").as_deref() == Ok("1");
    for (_, path) in externs {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if matches!(ext, "so" | "dylib" | "dll") {
            if strict || file_contains_bytes(path, b"CARGO_MANIFEST_DIR") {
                return true;
            }
        }
    }
    false
}

/// Soundness guard for native library linking (`-l` / `-L` / `-C link-arg`).
///
/// Any `-L` search directory outside already-content-hashed `OUT_DIR` can be read by either CLI
/// `-l` flags OR inline `#[link(...)]` attributes in Rust source (or shadow later `-L` dirs), so
/// any native/all/bare `-L` outside `OUT_DIR` bypasses caching cleanly (`None`). When all `-L`
/// directories lie inside `OUT_DIR`, every `-l` spec is still resolved in exact CLI `-L` order
/// and hashed (with ambiguity or unresolved static archives bypassing caching).
fn hash_external_native_links(
    parsed: &ParsedRustc,
    build_out_dir: Option<&Path>,
    cwd: &Path,
) -> Option<String> {
    if parsed.metadata_only {
        return Some(String::new());
    }
    if parsed.has_custom_link_args {
        return None;
    }

    // Preserve exact compiler CLI `-L` search order and canonicalize both `OUT_DIR` and every
    // `-L` directory before checking containment so `..` segments (e.g. `$OUT_DIR/../external`)
    // or symlinks cannot bypass the check; fail closed if canonicalization fails.
    let canon_build_out = match build_out_dir {
        Some(bo) => match fs::canonicalize(bo) {
            Ok(c) => Some(c),
            Err(_) => return None,
        },
        None => None,
    };

    let mut search_dirs: Vec<PathBuf> = Vec::with_capacity(parsed.native_search_dirs.len());
    for d in &parsed.native_search_dirs {
        let abs = if d.is_absolute() { d.clone() } else { cwd.join(d) };
        let Ok(canon) = fs::canonicalize(&abs) else {
            return None;
        };
        if !canon_build_out
            .as_ref()
            .is_some_and(|bo| canon.starts_with(bo))
        {
            return None;
        }
        search_dirs.push(canon);
    }

    if parsed.link_libs.is_empty() {
        return Some(String::new());
    }

    let mut h = Sha256::new();
    h.update(b"cow-wt-native-links-v2\0");

    for spec in &parsed.link_libs {
        // Parse `[kind[:modifiers]=]NAME[:RENAME]`
        let (kind_full, rest) = match spec.split_once('=') {
            Some((k, r)) => (k, r),
            None => ("", spec.as_str()),
        };
        let mut kind_parts = kind_full.split(':');
        let kind = kind_parts.next().unwrap_or("");
        let is_verbatim = kind_parts.any(|m| m == "+verbatim" || m == "verbatim");
        let lib_name = rest.split(':').next().unwrap_or(rest);
        if lib_name.is_empty() || matches!(kind, "framework" | "raw-dylib") {
            return None;
        }
        let candidates: Vec<String> = if is_verbatim {
            vec![lib_name.to_string()]
        } else if kind == "static" {
            vec![format!("lib{lib_name}.a"), format!("{lib_name}.lib")]
        } else {
            vec![
                format!("lib{lib_name}.so"),
                format!("lib{lib_name}.dylib"),
                format!("lib{lib_name}.a"),
                format!("{lib_name}.dll.lib"),
                format!("{lib_name}.lib"),
            ]
        };

        let mut found: Option<(PathBuf, String)> = None;
        for dir in &search_dirs {
            let mut dir_matches: Vec<(PathBuf, String)> = Vec::new();
            for cand in &candidates {
                let p = dir.join(cand);
                if fs::symlink_metadata(&p).is_ok() {
                    dir_matches.push((p, cand.clone()));
                }
            }
            if dir_matches.len() > 1 {
                return None;
            }
            if dir_matches.len() == 1 {
                found = dir_matches.pop();
                break;
            }
        }

        if let Some((lib_path, cand_name)) = found {
            let (sha, sz) = sha256_file_nofollow(&lib_path).ok()?;
            h.update(spec.as_bytes());
            h.update(b"=");
            h.update(cand_name.as_bytes());
            h.update(b":");
            h.update(sz.to_le_bytes());
            h.update(sha.as_bytes());
            h.update(b"\0");
        } else if kind == "static" || !search_dirs.is_empty() {
            return None;
        } else {
            // Standard system dynamic library (e.g. `-l btrfsutil`, `-l dl`, `-l pthread`) with
            // no custom `-L` search directories.
            h.update(b"syslib:");
            h.update(spec.as_bytes());
            h.update(b"\0");
        }
    }

    Some(hex_digest(h.finalize()))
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
    for (needle, repl) in
        build_path_replacements(ws_roots, target_root, out_dir_str, build_out_dir, &out_ph)
    {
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

/// Normalize a `.d` dep-info file, handling rustc's `\ `-escaped spaces in makefile paths.
fn normalize_dep_info_text(
    raw: &str,
    ws_roots: &[String],
    target_root: Option<&str>,
    out_dir_str: &str,
    build_out_dir: Option<&str>,
    crate_name: &str,
) -> String {
    let mut out = String::with_capacity(raw.len());
    for line in raw.split_inclusive('\n') {
        let (body, nl) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        if body.starts_with('#') || body.trim().is_empty() {
            out.push_str(&normalize_str_path(
                body,
                ws_roots,
                target_root,
                out_dir_str,
                build_out_dir,
                crate_name,
            ));
            out.push_str(nl);
            continue;
        }
        if let Some(colon_pos) = find_dep_colon(body) {
            let lhs = split_dep_tokens(&body[..colon_pos]);
            let rhs = split_dep_tokens(&body[colon_pos + 1..]);
            for (idx, tok) in lhs.iter().enumerate() {
                if idx > 0 {
                    out.push(' ');
                }
                let norm = normalize_str_path(
                    tok,
                    ws_roots,
                    target_root,
                    out_dir_str,
                    build_out_dir,
                    crate_name,
                );
                out.push_str(&escape_dep_token(&norm));
            }
            out.push(':');
            for tok in &rhs {
                out.push(' ');
                let norm = normalize_str_path(
                    tok,
                    ws_roots,
                    target_root,
                    out_dir_str,
                    build_out_dir,
                    crate_name,
                );
                out.push_str(&escape_dep_token(&norm));
            }
            out.push_str(nl);
        } else {
            out.push_str(&normalize_str_path(
                body,
                ws_roots,
                target_root,
                out_dir_str,
                build_out_dir,
                crate_name,
            ));
            out.push_str(nl);
        }
    }
    out
}

/// Expand placeholders inside a stored `.d` dep-info file back into escaped makefile tokens.
fn expand_dep_info_text(
    stored: &str,
    ws_root: Option<&str>,
    target_root: Option<&str>,
    out_dir_str: &str,
    build_out_dir: Option<&str>,
    crate_name: &str,
) -> String {
    let mut out = String::with_capacity(stored.len());
    for line in stored.split_inclusive('\n') {
        let (body, nl) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        if body.starts_with('#') || body.trim().is_empty() {
            out.push_str(&expand_str_path(
                body,
                ws_root,
                target_root,
                out_dir_str,
                build_out_dir,
                crate_name,
            ));
            out.push_str(nl);
            continue;
        }
        if let Some(colon_pos) = find_dep_colon(body) {
            let lhs = split_dep_tokens(&body[..colon_pos]);
            let rhs = split_dep_tokens(&body[colon_pos + 1..]);
            for (idx, tok) in lhs.iter().enumerate() {
                if idx > 0 {
                    out.push(' ');
                }
                let exp = expand_str_path(
                    tok,
                    ws_root,
                    target_root,
                    out_dir_str,
                    build_out_dir,
                    crate_name,
                );
                out.push_str(&escape_dep_token(&exp));
            }
            out.push(':');
            for tok in &rhs {
                out.push(' ');
                let exp = expand_str_path(
                    tok,
                    ws_root,
                    target_root,
                    out_dir_str,
                    build_out_dir,
                    crate_name,
                );
                out.push_str(&escape_dep_token(&exp));
            }
            out.push_str(nl);
        } else {
            out.push_str(&expand_str_path(
                body,
                ws_root,
                target_root,
                out_dir_str,
                build_out_dir,
                crate_name,
            ));
            out.push_str(nl);
        }
    }
    out
}

fn escape_dep_token(s: &str) -> String {
    s.replace(' ', "\\ ")
}

fn rewrite_json_strings(val: &mut serde_json::Value, f: &dyn Fn(&str) -> String) {
    match val {
        serde_json::Value::String(s) => {
            *s = f(s);
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                rewrite_json_strings(item, f);
            }
        }
        serde_json::Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                rewrite_json_strings(v, f);
            }
        }
        _ => {}
    }
}

/// Normalize paths line-by-line, parsing JSON lines structurally so quotes/backslashes stay valid.
fn normalize_output_stream(
    raw: &[u8],
    ws_roots: &[String],
    target_root: Option<&str>,
    out_dir_str: &str,
    build_out_dir: Option<&str>,
    crate_name: &str,
) -> Vec<u8> {
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(text.len());
    let norm_fn = |s: &str| {
        normalize_str_path(
            s,
            ws_roots,
            target_root,
            out_dir_str,
            build_out_dir,
            crate_name,
        )
    };
    for line in text.split_inclusive('\n') {
        let (body, nl) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        if body.starts_with('{') {
            if let Ok(mut val) = serde_json::from_str::<serde_json::Value>(body) {
                rewrite_json_strings(&mut val, &norm_fn);
                if let Ok(serialized) = serde_json::to_string(&val) {
                    out.push_str(&serialized);
                    out.push_str(nl);
                    continue;
                }
            }
        }
        out.push_str(&norm_fn(body));
        out.push_str(nl);
    }
    out.into_bytes()
}

/// Expand paths line-by-line, rewriting JSON strings structurally so quotes/backslashes are
/// properly JSON-escaped on every OS.
fn expand_output_stream(
    raw: &[u8],
    ws_root: Option<&str>,
    target_root: Option<&str>,
    out_dir_str: &str,
    build_out_dir: Option<&str>,
    crate_name: &str,
) -> Vec<u8> {
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(text.len());
    let exp_fn = |s: &str| {
        expand_str_path(
            s,
            ws_root,
            target_root,
            out_dir_str,
            build_out_dir,
            crate_name,
        )
    };
    for line in text.split_inclusive('\n') {
        let (body, nl) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        if body.starts_with('{') {
            if let Ok(mut val) = serde_json::from_str::<serde_json::Value>(body) {
                rewrite_json_strings(&mut val, &exp_fn);
                if let Ok(serialized) = serde_json::to_string(&val) {
                    out.push_str(&serialized);
                    out.push_str(nl);
                    continue;
                }
            }
        }
        out.push_str(&exp_fn(body));
        out.push_str(nl);
    }
    out.into_bytes()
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

#[allow(clippy::too_many_arguments)]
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
                match v.to_str() {
                    Some(s) => {
                        let norm = normalize_str_path(
                            s,
                            ws_spellings,
                            target_root_str,
                            out_dir_str,
                            build_out_dir,
                            crate_name,
                        );
                        h.update(norm.as_bytes());
                    }
                    None => {
                        h.update(v.as_encoded_bytes());
                    }
                }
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

/// Ensure a manifest `rel_path` stays strictly inside `out_dir` (no `..`, no absolute/prefix).
fn is_safe_rel_path(rel: &str) -> bool {
    if rel.is_empty() || rel.contains('\0') {
        return false;
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return false;
    }
    let mut count = 0usize;
    for comp in p.components() {
        match comp {
            Component::Normal(_) => count += 1,
            _ => return false,
        }
    }
    count > 0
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

    // Bypass caching if an extern proc-macro dylib inspects CARGO_MANIFEST_DIR (or under strict mode).
    if has_untracked_proc_macro_extern(&parsed.externs) {
        verbose_log(&format!(
            "skip {}: extern proc-macro reads CARGO_MANIFEST_DIR",
            parsed.crate_name
        ));
        return passthrough_rustc(compiler, args);
    }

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
    let Some(comp_id) = rustc_version_identity(compiler, parsed.is_clippy) else {
        return passthrough_rustc(compiler, args);
    };
    let Ok(cwd) = env::current_dir() else {
        return passthrough_rustc(compiler, args);
    };

    let raw_ws_root = env::var_os(WORKSPACE_ROOT_ENV)
        .map(PathBuf::from)
        .or_else(|| find_workspace_root(&cwd))
        .or_else(|| {
            env::var_os("CARGO_MANIFEST_DIR")
                .map(PathBuf::from)
                .and_then(|p| find_workspace_root(&p))
        });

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
    let target_root_path = infer_target_root(&parsed.out_dir);
    let target_root_str = target_root_path
        .as_ref()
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

    // Soundness check for native link libraries (`-l` / `-L` in exact CLI order / `-C link-arg`).
    let Some(native_links_hash) = hash_external_native_links(
        &parsed,
        build_out_dir.as_deref().map(Path::new),
        &cwd,
    ) else {
        verbose_log(&format!(
            "skip {}: unhashable external native link inputs",
            parsed.crate_name
        ));
        return passthrough_rustc(compiler, args);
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

    // Build effective rustc command arguments; record `user_arg_len` so user-supplied
    // `--remap-path-prefix` flags remain hashed while wrapper-generated remaps are excluded.
    let mut exec_args: Vec<OsString> = Vec::with_capacity(args.len() + 6);
    for (idx, a) in args.iter().enumerate() {
        if strip_incremental && parsed.incremental_arg_indices.contains(&idx) {
            continue;
        }
        exec_args.push(a.clone());
    }
    let user_arg_len = exec_args.len();
    #[allow(unused_mut)]
    let mut injected_oso_prefix = false;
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
        // On macOS, Apple ld64 embeds absolute `.o`/`.rlib` paths into Mach-O N_OSO STABS debug
        // maps even with `--remap-path-prefix`; pass `-Wl,-oso_prefix,<ws_root>/` so linked
        // debug binaries strip the checkout prefix and remain relocatable across worktrees.
        #[cfg(target_os = "macos")]
        if !parsed.metadata_only
            && !parsed.has_custom_linker
            && parsed.links_native_output
            && parsed.is_apple_target()
        {
            let matching_sp = ws_spellings
                .iter()
                .find(|sp| out_dir_str.starts_with(sp.as_str()))
                .or_else(|| ws_spellings.last());
            if let Some(sp) = matching_sp {
                if !sp.is_empty() && !sp.contains(',') {
                    let prefix = if sp.ends_with('/') {
                        sp.clone()
                    } else {
                        format!("{sp}/")
                    };
                    exec_args.push(OsString::from("-C"));
                    exec_args.push(OsString::from(format!("link-arg=-Wl,-oso_prefix,{prefix}")));
                    injected_oso_prefix = true;
                }
            }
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
    feed(b"cow-wt-rustc-unit-v2\0");
    feed(if parsed.is_clippy {
        b"clippy\0".as_slice()
    } else {
        b"rustc\0".as_slice()
    });
    feed(if relocate_ws { b"reloc1\0" } else { b"reloc0\0" });
    if injected_oso_prefix {
        feed(b"oso1\0");
    }
    feed(comp_id.as_bytes());
    feed(b"\0");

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

    // Hash all user arguments; explicit caller `--remap-path-prefix` operands are hashed verbatim
    // (without target/workspace normalization) because different remap destinations produce
    // different `file!()` strings in the compiled artifact.
    let user_args = &exec_args[..user_arg_len];
    let mut i = 0usize;
    while i < user_args.len() {
        let a = user_args[i].to_string_lossy();
        if a == "--remap-path-prefix" {
            feed(b"--remap-path-prefix\0");
            if let Some(next) = user_args.get(i + 1) {
                feed(next.as_encoded_bytes());
                feed(b"\0");
            }
            i += 2;
            continue;
        }
        if a.starts_with("--remap-path-prefix=") {
            feed(user_args[i].as_encoded_bytes());
            feed(b"\0");
            i += 1;
            continue;
        }
        if a == "-L" {
            if let Some(next) = user_args.get(i + 1) {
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

    feed(b"EXTERNS\0");
    for (name, eid) in &extern_ids {
        feed(name.as_bytes());
        feed(b"=");
        feed(eid.as_bytes());
        feed(b"\0");
    }

    feed(b"OUT_DIR_HASH=");
    feed(out_dir_content_hash.as_bytes());
    feed(b"\0NATIVE_LINKS=");
    feed(native_links_hash.as_bytes());
    feed(b"\0");

    // Use `vars_os()` so unrelated non-UTF8 Unix environment variables never panic.
    let mut env_map: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (k_os, v_os) in env::vars_os() {
        let Some(k) = k_os.to_str() else {
            continue;
        };
        let relevant = k.starts_with("CARGO_PKG_")
            || k.starts_with("CARGO_CFG_")
            || k.starts_with("CARGO_FEATURE_")
            || matches!(
                k,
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
                    k,
                    "CLIPPY_ARGS" | "CLIPPY_CONF_DIR" | "CLIPPY_DISABLE_DOCS_LINKS" | "SYSROOT"
                ));
        if relevant {
            let val_bytes = match v_os.to_str() {
                Some(s) => normalize_str_path(
                    s,
                    &ws_spellings,
                    target_root_str.as_deref(),
                    &out_dir_str,
                    build_out_dir.as_deref(),
                    &parsed.crate_name,
                )
                .into_bytes(),
                None => v_os.as_encoded_bytes().to_vec(),
            };
            env_map.insert(k.to_string(), val_bytes);
        }
    }
    for (k, v) in &env_map {
        feed(k.as_bytes());
        feed(b"=");
        feed(v);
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
                verbose_log(&format!("hit {}", parsed.crate_name));
                if !manifest.stdout.is_empty() {
                    let expanded = expand_output_stream(
                        &manifest.stdout,
                        ws_primary_str.as_deref(),
                        target_root_str.as_deref(),
                        &out_dir_str,
                        build_out_dir.as_deref(),
                        &parsed.crate_name,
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
                    );
                    let _ = io::stderr().write_all(&expanded);
                }
                return ExitCode::SUCCESS;
            }
        }
    }

    // 2. Cache miss: execute real compiler.
    verbose_log(&format!("miss {}", parsed.crate_name));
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

    let output_paths = collect_unit_outputs(&parsed, &parsed_deps, &dep_info_path);
    if output_paths.is_empty() {
        verbose_log(&format!("skip {}: no outputs collected", parsed.crate_name));
        forward_streams(&out.stdout, &out.stderr);
        return ExitCode::SUCCESS;
    }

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

    let mut norm_files: Vec<String> = Vec::with_capacity(parsed_deps.dep_files.len());
    for df in &parsed_deps.dep_files {
        let p = Path::new(df);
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

    // Coordinate publication with GC via shared store lock.
    let Ok(_shared_lock) = store.lock_shared() else {
        forward_streams(&out.stdout, &out.stderr);
        return ExitCode::SUCCESS;
    };

    let mut stored_outputs: Vec<StoredOutput> = Vec::with_capacity(output_paths.len());
    let unit_id_tag = format!("{base_key}-{input_hash}");

    for out_p in &output_paths {
        let Ok(rel) = out_p.strip_prefix(&parsed.out_dir) else {
            forward_streams(&out.stdout, &out.stderr);
            return ExitCode::SUCCESS;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if !is_safe_rel_path(&rel_str) {
            forward_streams(&out.stdout, &out.stderr);
            return ExitCode::SUCCESS;
        }
        if out_p == &dep_info_path {
            let norm_d = normalize_dep_info_text(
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
                if !blob_dst.exists() && store.write_atomic_private(&blob_dst, norm_bytes).is_err()
                {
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
            write_sidecar_id(&store, &parsed.out_dir, out_p, &unit_id_tag, &sha);
            stored_outputs.push(StoredOutput {
                rel_path: rel_str,
                sha256: sha,
                size: sz,
                executable,
                is_dep_info: false,
            });
        }
    }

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

#[allow(clippy::too_many_arguments)]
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
    // Validate ALL relative paths before touching out_dir.
    if manifest.outputs.is_empty()
        || !manifest.outputs.iter().all(|o| is_safe_rel_path(&o.rel_path))
    {
        return false;
    }

    // Two-phase restore: stage & verify ALL outputs into private temp files before publishing any
    // destination leaf. If any item misses or fails verification, dropping `staged` unlinks only
    // our own private temp files and never touches or unlinks any destination leaf.
    let mut staged: Vec<(platform::StagedFile, PathBuf, Option<String>)> =
        Vec::with_capacity(manifest.outputs.len());
    let unit_id_tag = format!("{}-{}", manifest.base_key, manifest.input_hash);

    for item in &manifest.outputs {
        let dst = out_dir.join(&item.rel_path);
        if item.is_dep_info {
            let Some(raw) = store.read_blob_verified(&item.sha256, item.size) else {
                return false;
            };
            let text = String::from_utf8_lossy(&raw);
            let expanded = expand_dep_info_text(
                &text,
                ws_root_str,
                target_root_str,
                out_dir_str,
                build_out_dir,
                crate_name,
            );
            let Ok(sf) = stage_file_atomic_nofollow(store, out_dir, &dst, expanded.as_bytes())
            else {
                return false;
            };
            staged.push((sf, dst, None));
        } else {
            let Some(sf) = store
                .stage_blob_for_file(&item.sha256, item.size, out_dir, &dst, item.executable)
                .ok()
                .flatten()
            else {
                return false;
            };
            staged.push((sf, dst, Some(item.sha256.clone())));
        }
    }

    for (sf, dst, maybe_sha) in staged {
        if !sf.publish().unwrap_or(false) {
            return false;
        }
        if let Some(sha) = maybe_sha {
            write_sidecar_id(store, out_dir, &dst, &unit_id_tag, &sha);
        }
    }
    true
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
