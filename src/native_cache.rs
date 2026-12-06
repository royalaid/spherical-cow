//! Built-in CoW-backed C/C++ object cache for Cargo build scripts (`cc`, `c++`, `clang`,
//! `clang++`, `gcc`, `g++`), inspired by Forge's `native_cache` / `native_objects`.
//!
//! When `ccache` is on `PATH` and `COW_WT_NATIVE_CACHE` is not forced to `1`, we leave `ccache`
//! in charge. Otherwise on Unix we prepend a private wrapper directory of symlinks pointing to
//! `cow-wt`, which intercepts single-TU `-c <src> -o <out.o>` invocations, keys them on the
//! compiler identity + flags + `-E` preprocessed source, and CoW-clones cached `.o` files into
//! `OUT_DIR`.

use crate::build_store::{BuildStore, NativeObjManifest, now_unix_secs};
use crate::platform;
use sha2::{Digest, Sha256};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

pub const DRIVERS: &[&str] = &["cc", "c++", "clang", "clang++", "gcc", "g++"];
pub const WRAPPERS_ENV: &str = "__COW_WT_NATIVE_WRAPPERS";

/// Check if `argv[0]` is a compiler driver alias installed by `configure_cargo_env`.
pub fn maybe_dispatch_argv0(argv0: &OsStr, args: &[OsString]) -> Option<ExitCode> {
    let name = Path::new(argv0).file_name()?.to_str()?;
    if !DRIVERS.contains(&name) {
        return None;
    }
    Some(run_driver(name, args))
}

/// Configure `PATH` on a child `cargo` command so C/C++ build scripts hit the CoW native cache.
#[cfg(unix)]
pub fn configure_cargo_env(cmd: &mut Command, store: &BuildStore) {
    let mode = env::var("COW_WT_NATIVE_CACHE").unwrap_or_default();
    if mode == "0" || mode.eq_ignore_ascii_case("false") {
        return;
    }
    let orig_path = env::var_os("PATH").unwrap_or_default();
    let inherited = env::var_os(WRAPPERS_ENV);
    let dirs: Vec<PathBuf> = env::split_paths(&orig_path)
        .filter(|d| Some(d.as_os_str()) != inherited.as_deref())
        .collect();

    // Respect an already-installed ccache unless explicitly forced to built-in cache.
    if mode != "1" && find_executable(&dirs, "ccache").is_some() {
        return;
    }

    let Ok(self_exe) = env::current_exe() else {
        return;
    };
    let Ok(self_canon) = self_exe.canonicalize() else {
        return;
    };

    let mut available = Vec::new();
    for &drv in DRIVERS {
        if let Some(found) = find_executable(&dirs, drv) {
            if found.canonicalize().ok().as_deref() != Some(self_canon.as_path()) {
                available.push(drv);
            }
        }
    }
    if available.is_empty() {
        return;
    }

    let wrapper_dir = store.native_wrappers_dir();
    if platform::create_private_dir_all(&wrapper_dir).is_err() {
        return;
    }
    for drv in available {
        let link = wrapper_dir.join(drv);
        if let Ok(target) = fs::read_link(&link) {
            if target == self_canon {
                continue;
            }
            let _ = fs::remove_file(&link);
        } else if link.exists() {
            let _ = fs::remove_file(&link);
        }
        let _ = std::os::unix::fs::symlink(&self_canon, &link);
    }

    if let Ok(new_path) = env::join_paths(std::iter::once(&wrapper_dir).chain(dirs.iter())) {
        cmd.env("PATH", new_path);
        cmd.env(WRAPPERS_ENV, &wrapper_dir);
    }
}

#[cfg(not(unix))]
pub fn configure_cargo_env(_cmd: &mut Command, _store: &BuildStore) {
    // Windows MSVC cl.exe / clang-cl is left untouched for now.
}

#[cfg(unix)]
fn find_executable(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    for dir in dirs {
        let cand = dir.join(name);
        if let Ok(meta) = fs::metadata(&cand) {
            if meta.is_file() && (meta.permissions().mode() & 0o111) != 0 {
                return Some(cand);
            }
        }
    }
    None
}

#[cfg(not(unix))]
fn find_executable(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    for dir in dirs {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn resolve_real_compiler(name: &str) -> Option<(PathBuf, OsString)> {
    let orig_path = env::var_os("PATH").unwrap_or_default();
    let wrapper_dir = env::var_os(WRAPPERS_ENV).map(PathBuf::from);
    let self_canon = env::current_exe().ok().and_then(|p| p.canonicalize().ok());
    let clean_dirs: Vec<PathBuf> = env::split_paths(&orig_path)
        .filter(|d| {
            if let Some(wd) = &wrapper_dir {
                if d == wd {
                    return false;
                }
            }
            true
        })
        .collect();
    let clean_path = env::join_paths(&clean_dirs).unwrap_or_default();
    for dir in &clean_dirs {
        let cand = dir.join(name);
        if cand.is_file() {
            if let Some(sc) = &self_canon {
                if cand.canonicalize().ok().as_deref() == Some(sc.as_path()) {
                    continue;
                }
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(m) = fs::metadata(&cand) {
                    if (m.permissions().mode() & 0o111) == 0 {
                        continue;
                    }
                }
            }
            return Some((cand, clean_path));
        }
    }
    None
}

struct ParsedCompile {
    source: PathBuf,
    output: PathBuf,
    /// Args for `-E` preprocessing (excludes `-c`, `-o`, output path).
    preproc_args: Vec<OsString>,
    /// Canonical compiler flags affecting codegen (excludes source/output paths and `-I`/`-D`
    /// already reflected in preprocessed output).
    codegen_flags: Vec<String>,
}

fn parse_single_tu_compile(args: &[OsString]) -> Option<ParsedCompile> {
    let mut has_c = false;
    let mut output: Option<PathBuf> = None;
    let mut sources: Vec<PathBuf> = Vec::new();
    let mut preproc_args: Vec<OsString> = Vec::new();
    let mut codegen_flags: Vec<String> = Vec::new();

    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].to_str()?;
        // Bail out on non-cacheable modes: depfiles, preprocessing, response files, stdin,
        // assembly, save-temps, profile/coverage, split-dwarf, or LTO plugins.
        if matches!(
            a,
            "-E" | "-S"
                | "-M"
                | "-MM"
                | "-MD"
                | "-MMD"
                | "-MP"
                | "-MF"
                | "-MT"
                | "-MQ"
                | "-save-temps"
                | "-"
                | "-gsplit-dwarf"
        ) || a.starts_with('@')
            || a.starts_with("-Wp,")
            || a.starts_with("-fprofile")
            || a.starts_with("-fcoverage")
        {
            return None;
        }
        if a == "-c" {
            has_c = true;
            i += 1;
            continue;
        }
        if a == "-o" {
            let next = args.get(i + 1)?;
            output = Some(PathBuf::from(next));
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("-o") {
            if !rest.is_empty() {
                output = Some(PathBuf::from(rest));
                i += 1;
                continue;
            }
        }
        if a == "-x" {
            let lang = args.get(i + 1)?.to_str()?;
            if lang.contains("assembler") {
                return None;
            }
            preproc_args.push(args[i].clone());
            preproc_args.push(args[i + 1].clone());
            codegen_flags.push(format!("-x={lang}"));
            i += 2;
            continue;
        }
        // Flags taking a separate argument.
        if matches!(
            a,
            "-I" | "-isystem"
                | "-iquote"
                | "-include"
                | "-D"
                | "-U"
                | "-target"
                | "-arch"
                | "-isysroot"
                | "--sysroot"
                | "-mllvm"
                | "-Xclang"
        ) {
            let next = args.get(i + 1)?;
            preproc_args.push(args[i].clone());
            preproc_args.push(next.clone());
            if !matches!(a, "-I" | "-isystem" | "-iquote" | "-include" | "-D" | "-U") {
                codegen_flags.push(format!("{a}={}", next.to_string_lossy()));
            }
            i += 2;
            continue;
        }
        if a.starts_with('-') {
            preproc_args.push(args[i].clone());
            if !a.starts_with("-I") && !a.starts_with("-D") && !a.starts_with("-U") {
                codegen_flags.push(a.to_string());
            }
            i += 1;
            continue;
        }
        // Positional source file.
        let p = PathBuf::from(a);
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        if !matches!(ext, "c" | "cc" | "cpp" | "cxx" | "C" | "m" | "mm") {
            return None;
        }
        sources.push(p);
        preproc_args.push(args[i].clone());
        i += 1;
    }

    if !has_c || sources.len() != 1 {
        return None;
    }
    let output = output?;
    if output.extension().and_then(|e| e.to_str()) != Some("o") {
        return None;
    }

    Some(ParsedCompile {
        source: sources.into_iter().next().unwrap(),
        output,
        preproc_args,
        codegen_flags,
    })
}

fn compiler_identity(compiler: &Path) -> Option<String> {
    let resolved = compiler.canonicalize().ok()?;
    let meta = fs::metadata(&resolved).ok()?;
    let mut h = Sha256::new();
    h.update(b"cow-wt-native-cc-v1\0");
    h.update(resolved.to_string_lossy().as_bytes());
    h.update(b"\0");
    h.update(meta.len().to_le_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        h.update(meta.dev().to_le_bytes());
        h.update(meta.ino().to_le_bytes());
        h.update((meta.mtime() as u64).to_le_bytes());
        h.update((meta.mtime_nsec() as u64).to_le_bytes());
    }
    for var in [
        "SDKROOT",
        "DEVELOPER_DIR",
        "MACOSX_DEPLOYMENT_TARGET",
        "IPHONEOS_DEPLOYMENT_TARGET",
    ] {
        h.update(var.as_bytes());
        h.update(b"=");
        h.update(env::var(var).unwrap_or_default().as_bytes());
        h.update(b"\0");
    }
    let digest = h.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Some(hex)
}

fn passthrough(compiler: &Path, clean_path: &OsStr, args: &[OsString]) -> ExitCode {
    let status = Command::new(compiler)
        .args(args)
        .env("PATH", clean_path)
        .env_remove(WRAPPERS_ENV)
        .status();
    match status {
        Ok(s) => ExitCode::from(s.code().unwrap_or(1) as u8),
        Err(e) => {
            eprintln!("cow-wt native-cache: failed to run {}: {e}", compiler.display());
            ExitCode::FAILURE
        }
    }
}

fn run_driver(name: &str, args: &[OsString]) -> ExitCode {
    let Some((compiler, clean_path)) = resolve_real_compiler(name) else {
        eprintln!("cow-wt native-cache: could not locate real `{name}` on PATH");
        return ExitCode::FAILURE;
    };

    let Some(parsed) = parse_single_tu_compile(args) else {
        return passthrough(&compiler, &clean_path, args);
    };
    if !parsed.source.is_file() {
        return passthrough(&compiler, &clean_path, args);
    }

    let store = BuildStore::open(parsed.output.parent());
    let Some(comp_id) = compiler_identity(&compiler) else {
        return passthrough(&compiler, &clean_path, args);
    };

    // Preprocess with `-E -P` (suppress line markers containing worktree paths) so two worktrees
    // produce identical preprocessed output for the exact same headers and macros.
    let preproc = Command::new(&compiler)
        .arg("-E")
        .arg("-P")
        .args(&parsed.preproc_args)
        .env("PATH", &clean_path)
        .env_remove(WRAPPERS_ENV)
        .output();
    let Ok(preproc_out) = preproc else {
        return passthrough(&compiler, &clean_path, args);
    };
    if !preproc_out.status.success() {
        return passthrough(&compiler, &clean_path, args);
    }

    let mut hasher = Sha256::new();
    hasher.update(b"cow-wt-native-obj-v2\0");
    // Include both invocation driver name (e.g. `cc` vs `c++`) and source extension so identical
    // preprocessed text for `.c` vs `.cpp` never collides across C and C++ linkage.
    hasher.update(b"driver=");
    hasher.update(name.as_bytes());
    hasher.update(b"\0ext=");
    hasher.update(
        parsed
            .source
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .as_bytes(),
    );
    hasher.update(b"\0");
    hasher.update(comp_id.as_bytes());
    hasher.update(b"\0");
    let has_debug_info = parsed
        .codegen_flags
        .iter()
        .any(|f| f == "-g" || (f.starts_with("-g") && f != "-g0" && f != "-gdwarf-0"));
    if has_debug_info {
        if let Ok(cwd) = env::current_dir() {
            hasher.update(b"debug_cwd=");
            hasher.update(cwd.to_string_lossy().as_bytes());
            hasher.update(b"\0");
        }
    }
    for f in &parsed.codegen_flags {
        hasher.update(f.as_bytes());
        hasher.update(b"\0");
    }
    hasher.update(b"\0");
    hasher.update(&preproc_out.stdout);
    let key_digest = hasher.finalize();
    let mut key = String::with_capacity(64);
    for b in key_digest {
        use std::fmt::Write as _;
        let _ = write!(&mut key, "{b:02x}");
    }

    // Lookup in build store.
    if let Some(manifest) = store.load_native_manifest(&key) {
        let abs_output = if parsed.output.is_absolute() {
            parsed.output.clone()
        } else {
            env::current_dir()
                .map(|d| d.join(&parsed.output))
                .unwrap_or_else(|_| parsed.output.clone())
        };
        let out_root = abs_output.parent().unwrap_or_else(|| Path::new("."));
        if store
            .restore_blob_to_file(&manifest.blob_sha256, manifest.size, out_root, &abs_output, false)
            .ok()
            .flatten()
            .is_some()
        {
            if env::var("COW_WT_VERBOSE").as_deref() == Ok("1") {
                eprintln!("cow-wt: native hit {}", parsed.source.display());
            }
            if !manifest.stderr.is_empty() {
                let _ = std::io::stderr().write_all(&manifest.stderr);
            }
            return ExitCode::SUCCESS;
        }
    }

    // Cache miss: run real compiler, capture stderr, store `.o` via CoW.
    let out = Command::new(&compiler)
        .args(args)
        .env("PATH", &clean_path)
        .env_remove(WRAPPERS_ENV)
        .output();
    let Ok(out) = out else {
        return passthrough(&compiler, &clean_path, args);
    };
    if !out.stdout.is_empty() {
        let _ = std::io::stdout().write_all(&out.stdout);
    }
    if !out.stderr.is_empty() {
        let _ = std::io::stderr().write_all(&out.stderr);
    }
    if !out.status.success() {
        return ExitCode::from(out.status.code().unwrap_or(1) as u8);
    }

    if parsed.output.is_file() {
        if let Ok(_shared_lock) = store.lock_shared() {
            if let Ok((blob_sha, size)) = store.put_blob_from_file(&parsed.output) {
                let manifest = NativeObjManifest {
                    version: 1,
                    key,
                    blob_sha256: blob_sha,
                    size,
                    created_unix: now_unix_secs(),
                    stderr: out.stderr,
                };
                let _ = store.save_native_manifest(&manifest);
            }
        }
    }
    ExitCode::SUCCESS
}
