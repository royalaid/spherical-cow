//! Ecosystem-backed CoW filesystem utilities:
//! - `copy_ignored_caches`: parallel reflink cloning via `reflink-copy` + `rayon`
//! - `dedupe_trees`: parallel in-place Linux kernel `FIDEDUPERANGE` deduplication via `rayon` + `sha2`

use rayon::prelude::*;
use serde::Serialize;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const DEFAULT_CACHE_DIRS: &[&str] = &[
    "node_modules",
    "target",
    ".next",
    ".turbo",
    ".nuxt",
    ".svelte-kit",
    ".parcel-cache",
    ".uv-cache",
    ".mypy_cache",
    ".ruff_cache",
    ".pytest_cache",
    ".gradle",
];

#[derive(Debug, Serialize)]
pub struct CopyIgnoredReport {
    pub copied_dirs: Vec<String>,
    pub files_cloned: u64,
    pub bytes_cloned: u64,
}

fn clone_tree_reflink(
    src: &Path,
    dst: &Path,
    files: &AtomicU64,
    bytes: &AtomicU64,
) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src)?;
        let _ = fs::remove_file(dst);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, dst)?;
        }
        #[cfg(windows)]
        {
            let is_dir_link = fs::metadata(src).map(|m| m.is_dir()).unwrap_or(false);
            if is_dir_link {
                let _ = std::os::windows::fs::symlink_dir(target, dst);
            } else {
                let _ = std::os::windows::fs::symlink_file(target, dst);
            }
        }
        return Ok(());
    }
    if meta.is_file() {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        reflink_copy::reflink_or_copy(src, dst)?;
        let _ = fs::set_permissions(dst, meta.permissions());
        files.fetch_add(1, Ordering::Relaxed);
        bytes.fetch_add(meta.len(), Ordering::Relaxed);
        return Ok(());
    }
    if meta.is_dir() {
        fs::create_dir_all(dst)?;
        let entries: Vec<_> = fs::read_dir(src)?.filter_map(|e| e.ok()).collect();
        entries.par_iter().try_for_each(|entry| {
            let child_src = entry.path();
            let child_dst = dst.join(entry.file_name());
            clone_tree_reflink(&child_src, &child_dst, files, bytes)
        })?;
    }
    Ok(())
}

/// CoW-clone ignored build cache directories (e.g. `node_modules`, `target`) from `src` to `dst`
/// using `reflink-copy` (works on Btrfs, XFS, APFS, ReFS with automatic fallback).
pub fn copy_ignored_caches(
    src: &Path,
    dst: &Path,
    dirs: &[String],
) -> io::Result<CopyIgnoredReport> {
    let targets: Vec<String> = if dirs.is_empty() {
        DEFAULT_CACHE_DIRS.iter().map(|s| (*s).to_string()).collect()
    } else {
        dirs.to_vec()
    };

    let files = AtomicU64::new(0);
    let bytes = AtomicU64::new(0);
    let mut copied_dirs = Vec::new();

    for rel in &targets {
        let s = src.join(rel);
        let d = dst.join(rel);
        if s.exists() && !d.exists() {
            clone_tree_reflink(&s, &d, &files, &bytes)?;
            copied_dirs.push(rel.clone());
        }
    }

    Ok(CopyIgnoredReport {
        copied_dirs,
        files_cloned: files.load(Ordering::Relaxed),
        bytes_cloned: bytes.load(Ordering::Relaxed),
    })
}

#[derive(Debug, Serialize)]
pub struct DedupeReport {
    pub dry_run: bool,
    pub files_scanned: u64,
    pub duplicate_groups: u64,
    pub files_deduped: u64,
    pub bytes_deduped: u64,
    pub mib_deduped: f64,
    pub errors: u64,
}

#[cfg(target_os = "linux")]
pub fn dedupe_trees(roots: &[PathBuf], min_size: u64, dry_run: bool) -> io::Result<DedupeReport> {
    use crate::platform;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::fs::File;
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;

    fn sha256_file(path: &Path) -> io::Result<[u8; 32]> {
        let mut f = File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 65536];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hasher.finalize().into())
    }

    fn collect_regular_files(roots: &[PathBuf], min_size: u64) -> Vec<(u64, u64, u64, PathBuf)> {
        let mut out = Vec::new();
        for root in roots {
            let mut stack = vec![root.clone()];
            while let Some(dir) = stack.pop() {
                let Ok(rd) = fs::read_dir(&dir) else { continue };
                for entry in rd.flatten() {
                    let path = entry.path();
                    if entry.file_name() == ".git" {
                        continue;
                    }
                    let Ok(meta) = fs::symlink_metadata(&path) else { continue };
                    if meta.file_type().is_symlink() {
                        continue;
                    }
                    if meta.is_dir() {
                        stack.push(path);
                    } else if meta.is_file() && meta.len() >= min_size {
                        out.push((meta.len(), meta.dev(), meta.ino(), path));
                    }
                }
            }
        }
        out
    }

    if roots.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no roots provided",
        ));
    }
    for r in roots {
        if !platform::is_btrfs(r) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{} is not on a Btrfs filesystem", r.display()),
            ));
        }
    }

    let files = collect_regular_files(roots, min_size);
    let files_scanned = files.len() as u64;

    let mut by_size: HashMap<u64, Vec<(u64, u64, PathBuf)>> = HashMap::new();
    for (len, dev, ino, path) in files {
        by_size.entry(len).or_default().push((dev, ino, path));
    }

    let size_candidates: Vec<(u64, Vec<(u64, u64, PathBuf)>)> = by_size
        .into_iter()
        .filter(|(_, group)| group.len() >= 2)
        .collect();

    let hashed: Vec<(u64, [u8; 32], u64, u64, PathBuf)> = size_candidates
        .into_par_iter()
        .flat_map(|(len, group)| {
            group
                .into_par_iter()
                .filter_map(move |(dev, ino, path)| {
                    sha256_file(&path)
                        .ok()
                        .map(|digest| (len, digest, dev, ino, path))
                })
        })
        .collect();

    let mut by_hash: HashMap<(u64, [u8; 32]), Vec<(u64, u64, PathBuf)>> = HashMap::new();
    for (len, digest, dev, ino, path) in hashed {
        by_hash.entry((len, digest)).or_default().push((dev, ino, path));
    }

    let dup_groups: Vec<(u64, Vec<(u64, u64, PathBuf)>)> = by_hash
        .into_iter()
        .filter_map(|((len, _), mut group)| {
            group.sort_by(|a, b| a.2.cmp(&b.2));
            let mut seen = std::collections::HashSet::new();
            group.retain(|(dev, ino, _)| seen.insert((*dev, *ino)));
            if group.len() >= 2 {
                Some((len, group))
            } else {
                None
            }
        })
        .collect();

    let duplicate_groups = dup_groups.len() as u64;
    let files_deduped = AtomicU64::new(0);
    let bytes_deduped = AtomicU64::new(0);
    let errors = AtomicU64::new(0);

    dup_groups.par_iter().for_each(|(len, group)| {
        let donor = &group[0].2;
        for (_, _, target) in &group[1..] {
            if dry_run {
                files_deduped.fetch_add(1, Ordering::Relaxed);
                bytes_deduped.fetch_add(*len, Ordering::Relaxed);
            } else {
                match platform::dedupe_file_pair(donor, target, *len) {
                    Ok(n) if n > 0 => {
                        files_deduped.fetch_add(1, Ordering::Relaxed);
                        bytes_deduped.fetch_add(n, Ordering::Relaxed);
                    }
                    Ok(_) => {}
                    Err(_) => {
                        errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
    });

    let b = bytes_deduped.load(Ordering::Relaxed);
    Ok(DedupeReport {
        dry_run,
        files_scanned,
        duplicate_groups,
        files_deduped: files_deduped.load(Ordering::Relaxed),
        bytes_deduped: b,
        mib_deduped: (b as f64 / (1024.0 * 1024.0) * 10.0).round() / 10.0,
        errors: errors.load(Ordering::Relaxed),
    })
}

#[cfg(not(target_os = "linux"))]
pub fn dedupe_trees(
    _roots: &[PathBuf],
    _min_size: u64,
    _dry_run: bool,
) -> io::Result<DedupeReport> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "cow-wt dedupe requires Linux kernel FIDEDUPERANGE (in-place deduplication of live files is not supported on macOS/Windows)",
    ))
}
