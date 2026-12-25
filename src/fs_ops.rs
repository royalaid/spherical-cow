//! Ecosystem-backed CoW filesystem utilities:
//! - `copy_ignored_caches`: parallel reflink cloning via `reflink-copy` + `rayon`
//! - `dedupe_trees`: parallel in-place Linux kernel `FIDEDUPERANGE` deduplication via `rayon` + `sha2`,
//!   held to `io_limit`'s rate and pressure limits

use crate::platform;
use rayon::prelude::*;
use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

// Cargo's `target` is left out on purpose. Cargo decides whether a local crate is fresh from
// file modification times, so a copied `target` can pass off a binary built from another
// checkout's sources as up to date. Callers can still name it explicitly.
pub const DEFAULT_CACHE_DIRS: &[&str] = &[
    "node_modules",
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

/// CoW-clone ignored build cache directories (e.g. `node_modules`, `.turbo`) from `src` to `dst`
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
            if s.is_dir() && platform::try_clone_dir_fast(&s, &d)? {
                let (fc, bc) = count_tree_stats(&d);
                files.fetch_add(fc, Ordering::Relaxed);
                bytes.fetch_add(bc, Ordering::Relaxed);
            } else {
                clone_tree_reflink(&s, &d, &files, &bytes)?;
            }
            copied_dirs.push(rel.clone());
        }
    }

    Ok(CopyIgnoredReport {
        copied_dirs,
        files_cloned: files.load(Ordering::Relaxed),
        bytes_cloned: bytes.load(Ordering::Relaxed),
    })
}

fn count_tree_stats(root: &Path) -> (u64, u64) {
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else { continue };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(p);
            } else if meta.is_file() {
                files += 1;
                bytes += meta.len();
            }
        }
    }
    (files, bytes)
}

#[derive(Debug, Serialize)]
pub struct DuRootReport {
    pub path: String,
    pub files: u64,
    pub logical_bytes: u64,
    pub logical_mib: f64,
    pub allocated_bytes: u64,
    pub allocated_mib: f64,
    pub unique_physical_bytes: u64,
    pub unique_physical_mib: f64,
}

#[derive(Debug, Serialize)]
pub struct DuReport {
    pub extent_accounting: String,
    pub files_scanned: u64,
    pub logical_bytes: u64,
    pub logical_mib: f64,
    pub allocated_bytes: u64,
    pub allocated_mib: f64,
    pub unique_physical_bytes: u64,
    pub unique_physical_mib: f64,
    pub shared_savings_bytes: u64,
    pub shared_savings_mib: f64,
    pub savings_pct: f64,
    pub roots: Vec<DuRootReport>,
}

fn to_mib(bytes: u64) -> f64 {
    (bytes as f64 / (1024.0 * 1024.0) * 100.0).round() / 100.0
}

/// Accumulate physical extents per device:
/// - uncompressed `PhysicalExtent::Range` intervals are unioned per device so partially
///   overlapping extents after a clone-and-modify are never double-counted;
/// - compressed/encoded `PhysicalExtent::Encoded` extents (e.g. Btrfs `FIEMAP_EXTENT_ENCODED`,
///   where `fe_length` is uncompressed logical length) are deduplicated by exact `(dev, phys)`
///   start offset rather than interval-merged so distinct adjacent compressed extents never
///   falsely overlap;
/// - `PhysicalExtent::Private` inline/delalloc extents are deduplicated by `(dev, ino, logical)`
///   so hardlinks to the same inode are counted once while distinct inodes are never merged.
#[derive(Default)]
struct ExtentUnion {
    ranges_by_dev: HashMap<platform::ExtentDevice, Vec<(u64, u64)>>,
    encoded_by_phys: HashMap<(platform::ExtentDevice, u64), u64>,
    private_by_inode_logical: HashMap<(u64, u64, u64), u64>,
    fallback_bytes: u64,
}

impl ExtentUnion {
    fn add_extents(&mut self, exts: &[platform::PhysicalExtent]) -> u64 {
        let mut file_alloc = 0u64;
        for &ext in exts {
            match ext {
                platform::PhysicalExtent::Range { dev, start, len } => {
                    if len == 0 {
                        continue;
                    }
                    file_alloc = file_alloc.saturating_add(len);
                    let end = start.saturating_add(len);
                    self.ranges_by_dev
                        .entry(dev)
                        .or_default()
                        .push((start, end));
                }
                platform::PhysicalExtent::Encoded { dev, phys, len } => {
                    if len == 0 {
                        continue;
                    }
                    file_alloc = file_alloc.saturating_add(len);
                    let slot = self.encoded_by_phys.entry((dev, phys)).or_insert(0);
                    if len > *slot {
                        *slot = len;
                    }
                }
                platform::PhysicalExtent::Private {
                    dev,
                    ino,
                    logical,
                    len,
                } => {
                    if len == 0 {
                        continue;
                    }
                    file_alloc = file_alloc.saturating_add(len);
                    let slot = self
                        .private_by_inode_logical
                        .entry((dev, ino, logical))
                        .or_insert(0);
                    if len > *slot {
                        *slot = len;
                    }
                }
            }
        }
        file_alloc
    }

    fn add_fallback(&mut self, bytes: u64) {
        self.fallback_bytes = self.fallback_bytes.saturating_add(bytes);
    }

    fn unique_bytes(self) -> u64 {
        let mut total = self.fallback_bytes;
        for (_, len) in self.private_by_inode_logical {
            total = total.saturating_add(len);
        }
        for (_, len) in self.encoded_by_phys {
            total = total.saturating_add(len);
        }
        for (_, mut spans) in self.ranges_by_dev {
            if spans.is_empty() {
                continue;
            }
            spans.sort_unstable();
            let mut cur_s = spans[0].0;
            let mut cur_e = spans[0].1;
            for (s, e) in spans.into_iter().skip(1) {
                if s <= cur_e {
                    if e > cur_e {
                        cur_e = e;
                    }
                } else {
                    total = total.saturating_add(cur_e.saturating_sub(cur_s));
                    cur_s = s;
                    cur_e = e;
                }
            }
            total = total.saturating_add(cur_e.saturating_sub(cur_s));
        }
        total
    }
}

type ExtentList = Vec<platform::PhysicalExtent>;
type FileExtents = (PathBuf, u64, Option<ExtentList>);
type RootExtents = (PathBuf, Vec<FileExtents>);

/// Measure logical, per-file allocated, and deduplicated physical disk usage across one or more
/// trees, unioning overlapping physical extent ranges per device (Linux `FIEMAP`, macOS
/// `F_LOG2PHYS_EXT`) so shared CoW extents are counted once and sparse holes are not misreported
/// as CoW savings.
pub fn cow_du(roots: &[PathBuf]) -> io::Result<DuReport> {
    if roots.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no paths provided",
        ));
    }

    let mut per_root_files: Vec<(PathBuf, Vec<(PathBuf, u64)>)> = Vec::new();
    for root in roots {
        if !root.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("path does not exist: {}", root.display()),
            ));
        }
        let mut files = Vec::new();
        let meta = fs::symlink_metadata(root)?;
        if meta.is_file() {
            files.push((root.clone(), meta.len()));
        } else if meta.is_dir() {
            let mut stack = vec![root.clone()];
            while let Some(dir) = stack.pop() {
                let Ok(rd) = fs::read_dir(&dir) else { continue };
                for entry in rd.flatten() {
                    let p = entry.path();
                    let Ok(m) = fs::symlink_metadata(&p) else { continue };
                    if m.file_type().is_symlink() {
                        continue;
                    }
                    if m.is_dir() {
                        stack.push(p);
                    } else if m.is_file() {
                        files.push((p, m.len()));
                    }
                }
            }
        }
        per_root_files.push((root.clone(), files));
    }

    // Query physical extents in parallel across all files with a scan-scoped Btrfs UUID cache.
    let dev_cache = platform::ExtentDeviceCache::default();
    let queried: Vec<RootExtents> = per_root_files
        .into_iter()
        .map(|(root, files)| {
            let items = files
                .into_par_iter()
                .map(|(p, len)| {
                    let exts = if len > 0 {
                        platform::file_physical_extents_cached(&p, Some(&dev_cache))
                    } else {
                        Some(Vec::new())
                    };
                    (p, len, exts)
                })
                .collect();
            (root, items)
        })
        .collect();

    let mut global_union = ExtentUnion::default();
    let mut global_logical = 0u64;
    let mut global_allocated = 0u64;
    let mut total_files = 0u64;
    let mut used_extents = false;
    let mut used_fallback = false;
    let mut root_reports = Vec::new();

    for (root, items) in queried {
        let mut r_logical = 0u64;
        let mut r_allocated = 0u64;
        let mut r_union = ExtentUnion::default();
        let r_files = items.len() as u64;
        total_files += r_files;

        for (p, len, exts) in items {
            r_logical = r_logical.saturating_add(len);
            global_logical = global_logical.saturating_add(len);
            match exts {
                Some(list) => {
                    if len > 0 {
                        used_extents = true;
                    }
                    let file_alloc = r_union.add_extents(&list);
                    let _ = global_union.add_extents(&list);
                    r_allocated = r_allocated.saturating_add(file_alloc);
                    global_allocated = global_allocated.saturating_add(file_alloc);
                }
                None => {
                    used_fallback = true;
                    let fallback_bytes = fallback_allocated_bytes(&p, len);
                    r_union.add_fallback(fallback_bytes);
                    global_union.add_fallback(fallback_bytes);
                    r_allocated = r_allocated.saturating_add(fallback_bytes);
                    global_allocated = global_allocated.saturating_add(fallback_bytes);
                }
            }
        }

        let r_unique = r_union.unique_bytes();
        root_reports.push(DuRootReport {
            path: root.to_string_lossy().into_owned(),
            files: r_files,
            logical_bytes: r_logical,
            logical_mib: to_mib(r_logical),
            allocated_bytes: r_allocated,
            allocated_mib: to_mib(r_allocated),
            unique_physical_bytes: r_unique,
            unique_physical_mib: to_mib(r_unique),
        });
    }

    let global_unique = global_union.unique_bytes();
    // Compare deduplicated physical union against per-file allocated bytes (not logical bytes)
    // so sparse file holes are never misattributed to CoW sharing.
    let shared_savings = global_allocated.saturating_sub(global_unique);
    let savings_pct = if global_allocated > 0 {
        ((shared_savings as f64 / global_allocated as f64) * 1000.0).round() / 10.0
    } else {
        0.0
    };

    let mode = match (used_extents, used_fallback) {
        (true, false) => {
            #[cfg(target_os = "linux")]
            {
                "fiemap"
            }
            #[cfg(target_os = "macos")]
            {
                "f_log2phys_ext"
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                "extents"
            }
        }
        (true, true) => "mixed_extents_and_fallback",
        (false, _) => "logical_fallback",
    };

    Ok(DuReport {
        extent_accounting: mode.to_string(),
        files_scanned: total_files,
        logical_bytes: global_logical,
        logical_mib: to_mib(global_logical),
        allocated_bytes: global_allocated,
        allocated_mib: to_mib(global_allocated),
        unique_physical_bytes: global_unique,
        unique_physical_mib: to_mib(global_unique),
        shared_savings_bytes: shared_savings,
        shared_savings_mib: to_mib(shared_savings),
        savings_pct,
        roots: root_reports,
    })
}

fn fallback_allocated_bytes(path: &Path, logical_len: u64) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(path)
            .map(|m| m.blocks().saturating_mul(512))
            .unwrap_or(logical_len)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        logical_len
    }
}

#[derive(Debug, Serialize)]
pub struct DedupeReport {
    pub dry_run: bool,
    pub files_scanned: u64,
    /// Files that already shared all their storage with another scanned file.
    pub files_already_shared: u64,
    pub duplicate_groups: u64,
    pub files_deduped: u64,
    pub bytes_deduped: u64,
    pub mib_deduped: f64,
    /// Files deleted or replaced while the run was going.
    pub files_vanished: u64,
    pub errors: u64,
    /// The time limit ended the run early; run it again to carry on.
    pub stopped_early: bool,
    pub paused_secs: u64,
    pub elapsed_secs: u64,
}

pub struct DedupeOptions {
    pub min_size: u64,
    pub dry_run: bool,
    pub threads: usize,
    pub limits: crate::io_limit::IoLimits,
}

#[cfg(target_os = "linux")]
pub fn dedupe_trees(roots: &[PathBuf], opts: &DedupeOptions) -> io::Result<DedupeReport> {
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
    rayon::ThreadPoolBuilder::new()
        .num_threads(opts.threads.max(1))
        .build()
        .map_err(io::Error::other)?
        .install(|| dedupe_in_pool(roots, opts))
}

#[cfg(target_os = "linux")]
fn dedupe_in_pool(roots: &[PathBuf], opts: &DedupeOptions) -> io::Result<DedupeReport> {
    use crate::io_limit::IoLimiter;
    use sha2::{Digest, Sha256};
    use std::collections::HashSet;
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;

    /// Files with identical extents. Reading one of them stands for all.
    type Shared = Vec<PathBuf>;

    /// Hash the first `len` bytes; the file may be growing.
    fn sha256_file(path: &Path, len: u64, limiter: &IoLimiter) -> io::Result<[u8; 32]> {
        if limiter.out_of_time() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut f = fs::File::open(path)?.take(len);
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; len.min(1 << 20) as usize];
        while f.limit() > 0 {
            if !limiter.acquire(f.limit().min(buf.len() as u64)) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hasher.finalize().into())
    }

    let started = std::time::Instant::now();
    let limiter = IoLimiter::new(opts.limits.clone());

    let mut files_scanned = 0u64;
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    let mut by_size: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    for root in roots {
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            if !limiter.acquire_metadata() {
                break;
            }
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for entry in rd.flatten() {
                if entry.file_name() == ".git" {
                    continue;
                }
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else { continue };
                if meta.is_dir() {
                    stack.push(path);
                } else if meta.is_file() && meta.len() >= opts.min_size {
                    files_scanned += 1;
                    if seen.insert((meta.dev(), meta.ino())) {
                        by_size.entry(meta.len()).or_default().push(path);
                    }
                }
            }
        }
    }
    drop(seen);

    let cache = platform::ExtentDeviceCache::default();
    let already_shared = AtomicU64::new(0);
    let duplicate_groups = AtomicU64::new(0);
    let files_deduped = AtomicU64::new(0);
    let bytes_deduped = AtomicU64::new(0);
    let vanished = AtomicU64::new(0);
    let errors = AtomicU64::new(0);
    let add = |counter: &AtomicU64, n: u64| {
        counter.fetch_add(n, Ordering::Relaxed);
    };

    // Extent lists are cheap to read, and spare reading data that is already shared.
    let split_by_extents = |mut paths: Vec<PathBuf>| {
        paths.sort();
        let mut index: HashMap<Vec<platform::PhysicalExtent>, usize> = HashMap::new();
        let mut sets: Vec<Shared> = Vec::new();
        for path in paths {
            if !limiter.acquire_metadata() {
                break;
            }
            let extents = platform::file_physical_extents_cached(&path, Some(&cache))
                .filter(|e| !e.is_empty());
            match extents.map(|e| *index.entry(e).or_insert(sets.len())) {
                Some(i) if i < sets.len() => {
                    add(&already_shared, 1);
                    sets[i].push(path);
                }
                _ => sets.push(vec![path]),
            }
        }
        sets
    };

    let share = |len: u64, mut sets: Vec<Shared>| {
        // Keep the copy most files already use, so the fewest are rewritten.
        sets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a[0].cmp(&b[0])));
        // Held open for the whole group: a file deleted meanwhile still serves as the source.
        let Some((kept, donor)) = sets.iter().enumerate().find_map(|(i, set)| {
            let file = set.iter().find_map(|p| fs::File::open(p).ok())?;
            Some((i, file))
        }) else {
            return;
        };
        let others = sets.iter().enumerate().filter(|(i, _)| *i != kept);
        for target in others.flat_map(|(_, set)| set) {
            if limiter.out_of_time() {
                return;
            }
            let shared = if opts.dry_run {
                Ok(len)
            } else {
                platform::dedupe_file_pair(&donor, target, len, &|bytes| limiter.acquire(bytes))
            };
            match shared {
                Ok(0) => {}
                Ok(n) => {
                    add(&files_deduped, 1);
                    add(&bytes_deduped, n);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => add(&vanished, 1),
                Err(_) => add(&errors, 1),
            }
        }
    };

    // Each thread takes the biggest size left and finishes it, so a run cut short has still freed
    // what it could.
    let mut sizes: Vec<(u64, Vec<PathBuf>)> =
        by_size.into_iter().filter(|(_, paths)| paths.len() >= 2).collect();
    sizes.sort_by_key(|(len, _)| std::cmp::Reverse(*len));
    sizes.into_iter().par_bridge().for_each(|(len, paths)| {
        let sets = split_by_extents(paths);
        if sets.len() < 2 {
            return;
        }
        let mut by_hash: HashMap<[u8; 32], Vec<Shared>> = HashMap::new();
        for set in sets {
            if let Some(digest) = set.iter().find_map(|p| sha256_file(p, len, &limiter).ok()) {
                by_hash.entry(digest).or_default().push(set);
            }
        }
        for sets in by_hash.into_values().filter(|sets| sets.len() >= 2) {
            add(&duplicate_groups, 1);
            share(len, sets);
        }
    });

    let b = bytes_deduped.load(Ordering::Relaxed);
    Ok(DedupeReport {
        dry_run: opts.dry_run,
        files_scanned,
        files_already_shared: already_shared.load(Ordering::Relaxed),
        duplicate_groups: duplicate_groups.load(Ordering::Relaxed),
        files_deduped: files_deduped.load(Ordering::Relaxed),
        bytes_deduped: b,
        mib_deduped: (b as f64 / (1024.0 * 1024.0) * 10.0).round() / 10.0,
        files_vanished: vanished.load(Ordering::Relaxed),
        errors: errors.load(Ordering::Relaxed),
        stopped_early: limiter.out_of_time(),
        paused_secs: limiter.paused().as_secs(),
        elapsed_secs: started.elapsed().as_secs(),
    })
}

#[cfg(not(target_os = "linux"))]
pub fn dedupe_trees(_roots: &[PathBuf], _opts: &DedupeOptions) -> io::Result<DedupeReport> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "cow-wt dedupe requires Linux kernel FIDEDUPERANGE (in-place deduplication of live files is not supported on macOS/Windows)",
    ))
}

#[cfg(test)]
mod tests {
    use super::ExtentUnion;
    use crate::platform::{ExtentDevice, PhysicalExtent};

    #[test]
    fn encoded_compressed_extents_do_not_falsely_overlap() {
        // Two distinct adjacent compressed Btrfs extents: compressed disk size is 16 KiB each
        // (phys 0x100000 and 0x104000), but FIEMAP reports uncompressed logical length 128 KiB.
        // An interval union on [phys, phys + len) would falsely merge them and claim savings.
        let dev = ExtentDevice::BtrfsUuid([1u8; 16]);
        let mut u = ExtentUnion::default();
        let alloc = u.add_extents(&[
            PhysicalExtent::Encoded {
                dev,
                phys: 0x10_0000,
                len: 131_072,
            },
            PhysicalExtent::Encoded {
                dev,
                phys: 0x10_4000,
                len: 131_072,
            },
        ]);
        assert_eq!(alloc, 262_144);
        assert_eq!(u.unique_bytes(), 262_144);
    }

    #[test]
    fn cloned_encoded_and_overlapping_range_extents_deduplicate_accurately() {
        let dev = ExtentDevice::OsDev(7);
        let mut u = ExtentUnion::default();
        // Two clones sharing the exact same compressed extent (dev=7, phys=0x200000).
        let a1 = u.add_extents(&[PhysicalExtent::Encoded {
            dev,
            phys: 0x20_0000,
            len: 131_072,
        }]);
        let a2 = u.add_extents(&[PhysicalExtent::Encoded {
            dev,
            phys: 0x20_0000,
            len: 65_536,
        }]);
        // Two partially overlapping uncompressed Range extents + hardlinked & distinct Private extents.
        let a3 = u.add_extents(&[
            PhysicalExtent::Range {
                dev,
                start: 1000,
                len: 4096,
            },
            PhysicalExtent::Range {
                dev,
                start: 3048,
                len: 4096,
            },
            // Hardlink 1 and Hardlink 2 of the same inode (dev=7, ino=42, logical=0): counted once!
            PhysicalExtent::Private {
                dev: 7,
                ino: 42,
                logical: 0,
                len: 512,
            },
            PhysicalExtent::Private {
                dev: 7,
                ino: 42,
                logical: 0,
                len: 512,
            },
            // Separate inode (dev=7, ino=43): counted separately!
            PhysicalExtent::Private {
                dev: 7,
                ino: 43,
                logical: 0,
                len: 512,
            },
        ]);
        assert_eq!(a1 + a2 + a3, 131_072 + 65_536 + 4096 + 4096 + 1536);
        // Encoded deduplicates to max(131072, 65536) = 131072.
        // Range union: [1000, 5096) U [3048, 7144) = [1000, 7144) = 6144.
        // Private deduplicates hardlinks of ino 42 -> 512 + 512 (ino 43) = 1024.
        assert_eq!(u.unique_bytes(), 131_072 + 6144 + 1024);
    }
}
