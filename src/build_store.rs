//! Content-addressed, CoW-backed build artifact store for `cow-wt`:
//! - Same-volume placement via `platform::cache_root_for_target` (Btrfs / APFS / ReFS)
//! - SHA-256 content-addressed blobs cloned in/out via `platform::cow_clone_file`
//! - Owner-only permissions (`0700`/`0600`), `O_NOFOLLOW` reads, atomic temp-file renames
//! - Integrity verification (`verify`) with quarantine and LRU byte-budget garbage collection (`gc`)

use crate::platform;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_GC_MAX_AGE_DAYS: u64 = 30;

/// Strict lowercase 64-hex SHA-256 validation so no store key can traverse paths.
pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn sha256_bytes(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    hex_encode(&digest)
}

pub fn sha256_open_file(mut file: File) -> io::Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex_encode(&hasher.finalize()), total))
}

pub fn sha256_file_nofollow(path: &Path) -> io::Result<(String, u64)> {
    let file = platform::open_file_nofollow(path)?;
    sha256_open_file(file)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Parse human size strings like `500M`, `4G`, `2GiB`, `1024K`, or raw byte counts.
pub fn parse_size_bytes(raw: &str) -> Result<u64, String> {
    let s = raw.trim().to_ascii_uppercase();
    if s.is_empty() {
        return Err("empty size".to_string());
    }
    let (num_str, mult): (&str, u64) = if let Some(n) = s.strip_suffix("TIB").or_else(|| s.strip_suffix("TB")).or_else(|| s.strip_suffix('T')) {
        (n, 1024u64 * 1024 * 1024 * 1024)
    } else if let Some(n) = s.strip_suffix("GIB").or_else(|| s.strip_suffix("GB")).or_else(|| s.strip_suffix('G')) {
        (n, 1024u64 * 1024 * 1024)
    } else if let Some(n) = s.strip_suffix("MIB").or_else(|| s.strip_suffix("MB")).or_else(|| s.strip_suffix('M')) {
        (n, 1024u64 * 1024)
    } else if let Some(n) = s.strip_suffix("KIB").or_else(|| s.strip_suffix("KB")).or_else(|| s.strip_suffix('K')) {
        (n, 1024u64)
    } else if let Some(n) = s.strip_suffix('B') {
        (n, 1)
    } else {
        (s.as_str(), 1)
    };
    let val: f64 = num_str
        .trim()
        .parse()
        .map_err(|_| format!("invalid size value: {raw}"))?;
    if !val.is_finite() || val < 0.0 {
        return Err(format!("invalid size value: {raw}"));
    }
    Ok((val * mult as f64) as u64)
}

#[derive(Debug, Clone)]
pub struct BuildStore {
    root: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredOutput {
    /// Relative path inside the target output directory (e.g. `libfoo-abc123.rlib`).
    pub rel_path: String,
    pub sha256: String,
    pub size: u64,
    pub executable: bool,
    #[serde(default)]
    pub is_dep_info: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RustUnitManifest {
    pub version: u32,
    pub base_key: String,
    pub input_hash: String,
    pub crate_name: String,
    pub relocated_workspace: bool,
    pub created_unix: u64,
    pub outputs: Vec<StoredOutput>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DepSetRecord {
    /// Normalized paths (workspace root replaced by `/cow-workspace` when relocated).
    pub files: Vec<String>,
    /// Environment variable names observed in `# env-dep:`.
    pub env_vars: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BaseKeyDepsIndex {
    pub version: u32,
    pub dep_sets: Vec<DepSetRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeObjManifest {
    pub version: u32,
    pub key: String,
    pub blob_sha256: String,
    pub size: u64,
    pub created_unix: u64,
    pub stderr: Vec<u8>,
}

#[derive(Debug, Serialize)]
pub struct StoreStats {
    pub root: String,
    pub backend: String,
    pub rust_units: u64,
    pub native_objects: u64,
    pub blobs: u64,
    pub total_logical_bytes: u64,
    pub total_logical_mib: f64,
    pub quarantine_entries: u64,
}

#[derive(Debug, Serialize)]
pub struct VerifyReport {
    pub root: String,
    pub dry_run: bool,
    pub blobs_checked: u64,
    pub manifests_checked: u64,
    pub issues_found: u64,
    pub quarantined: u64,
    pub details: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct GcReport {
    pub root: String,
    pub dry_run: bool,
    pub max_age_days: u64,
    pub max_size_bytes: Option<u64>,
    pub manifests_removed: u64,
    pub blobs_removed: u64,
    pub quarantine_removed: u64,
    pub bytes_freed: u64,
    pub bytes_remaining: u64,
}

impl BuildStore {
    /// Resolve the same-volume build store root for `target_hint` (or `COW_WT_STORE_DIR` if set).
    pub fn open(target_hint: Option<&Path>) -> Self {
        let root = if let Ok(v) = env::var("COW_WT_STORE_DIR") {
            if !v.trim().is_empty() {
                PathBuf::from(v)
            } else {
                platform::cache_root_for_target(target_hint)
                    .join("build-store")
                    .join("v1")
            }
        } else {
            platform::cache_root_for_target(target_hint)
                .join("build-store")
                .join("v1")
        };
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn blobs_dir(&self) -> PathBuf {
        self.root.join("blobs")
    }

    pub fn units_dir(&self) -> PathBuf {
        self.root.join("units")
    }

    pub fn native_dir(&self) -> PathBuf {
        self.root.join("native")
    }

    pub fn quarantine_dir(&self) -> PathBuf {
        self.root.join("quarantine")
    }

    pub fn staging_dir(&self) -> PathBuf {
        self.root.join("staging")
    }

    pub fn native_wrappers_dir(&self) -> PathBuf {
        self.root.join("native-wrappers")
    }

    pub fn store_lock_path(&self) -> PathBuf {
        self.root.join(".store.lock")
    }

    /// Acquire a shared lock while publishing blobs + manifests so parallel builds never block
    /// each other while preventing GC from sweeping in-flight blobs.
    pub fn lock_shared(&self) -> io::Result<platform::FileLock> {
        self.ensure_layout()?;
        platform::FileLock::lock_shared(&self.store_lock_path())
    }

    /// Acquire an exclusive lock for garbage collection.
    pub fn lock_exclusive(&self) -> io::Result<platform::FileLock> {
        self.ensure_layout()?;
        platform::FileLock::lock(&self.store_lock_path(), false)?
            .ok_or_else(|| io::Error::other("failed to acquire exclusive store lock"))
    }

    pub fn ensure_layout(&self) -> io::Result<()> {
        platform::create_private_dir_all(&self.root)?;
        platform::create_private_dir_all(&self.blobs_dir())?;
        platform::create_private_dir_all(&self.units_dir())?;
        platform::create_private_dir_all(&self.native_dir())?;
        platform::create_private_dir_all(&self.quarantine_dir())?;
        platform::create_private_dir_all(&self.staging_dir())?;
        Ok(())
    }

    pub fn blob_path(&self, sha: &str) -> io::Result<PathBuf> {
        if !is_valid_sha256_hex(sha) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid blob hash: {sha}"),
            ));
        }
        Ok(self.blobs_dir().join(&sha[..2]).join(sha))
    }

    pub fn unit_deps_path(&self, base_key: &str) -> io::Result<PathBuf> {
        if !is_valid_sha256_hex(base_key) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid base key",
            ));
        }
        Ok(self
            .units_dir()
            .join(&base_key[..2])
            .join(format!("{base_key}.deps.json")))
    }

    pub fn unit_manifest_path(&self, base_key: &str, input_hash: &str) -> io::Result<PathBuf> {
        if !is_valid_sha256_hex(base_key) || !is_valid_sha256_hex(input_hash) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid unit key",
            ));
        }
        Ok(self
            .units_dir()
            .join(&base_key[..2])
            .join(format!("{base_key}-{input_hash}.json")))
    }

    pub fn native_manifest_path(&self, key: &str) -> io::Result<PathBuf> {
        if !is_valid_sha256_hex(key) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid native key",
            ));
        }
        Ok(self
            .native_dir()
            .join(&key[..2])
            .join(format!("{key}.json")))
    }

    /// Write bytes atomically into `dst` with `0600` permissions on Unix.
    pub fn write_atomic_private(&self, dst: &Path, bytes: &[u8]) -> io::Result<()> {
        if let Some(parent) = dst.parent() {
            platform::create_private_dir_all(parent)?;
        }
        let tmp = dst.with_file_name(format!(
            ".tmp-{}-{}",
            std::process::id(),
            &uuid::Uuid::new_v4().simple().to_string()[..10]
        ));
        {
            let mut f = File::create(&tmp)?;
            f.write_all(bytes)?;
            f.flush()?;
        }
        platform::set_private_file_perms(&tmp, false)?;
        if let Err(e) = fs::rename(&tmp, dst) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }

    /// Ingest a file into the content-addressed blob store using CoW cloning when same-volume.
    /// Returns `(sha256, size)`.
    pub fn put_blob_from_file(&self, src: &Path) -> io::Result<(String, u64)> {
        let (sha, size) = sha256_file_nofollow(src)?;
        let dst = self.blob_path(&sha)?;
        if let Ok(meta) = fs::symlink_metadata(&dst) {
            if meta.is_file() && !meta.file_type().is_symlink() && meta.len() == size {
                platform::touch_mtime_under_root(&self.root, &dst);
                return Ok((sha, size));
            }
        }
        if let Some(parent) = dst.parent() {
            platform::create_private_dir_all(parent)?;
        }
        let tmp = dst.with_file_name(format!(
            ".blob-{}-{}",
            std::process::id(),
            &uuid::Uuid::new_v4().simple().to_string()[..10]
        ));
        if let Err(e) = platform::cow_clone_file(src, &tmp) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = platform::set_private_file_perms(&tmp, false) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        if fs::rename(&tmp, &dst).is_err() {
            let _ = fs::remove_file(&tmp);
        } else {
            platform::touch_mtime_under_root(&self.root, &dst);
        }
        Ok((sha, size))
    }

    /// Stage and verify a CoW-cloned copy of a store blob relative to an open validated parent
    /// directory handle beneath `out_root` (`SafeParentDir`), without touching the destination
    /// leaf yet. Call `.publish()` on the returned `StagedFile` once all unit outputs are staged
    /// and verified.
    pub fn stage_blob_for_file(
        &self,
        sha: &str,
        expected_size: u64,
        out_root: &Path,
        dst: &Path,
        executable: bool,
    ) -> io::Result<Option<platform::StagedFile>> {
        let (out_parent, leaf) = platform::SafeParentDir::open_or_create(out_root, dst)?;
        let Ok(blob) = self.blob_path(sha) else {
            return Ok(None);
        };
        let Ok((blob_parent, blob_leaf)) = platform::SafeParentDir::open_existing(&self.root, &blob)
        else {
            return Ok(None);
        };
        let Ok(blob_file) = blob_parent.open_leaf_readonly(&blob_leaf) else {
            if env::var("COW_WT_STORE_VERIFY").as_deref() == Ok("1") {
                if fs::symlink_metadata(&blob).is_ok() {
                    let _ = self.quarantine_path(&blob);
                }
            }
            return Ok(None);
        };

        let _ = platform::create_private_dir_all(&self.staging_dir());
        let stage_dir = self.staging_dir();
        match out_parent.stage_clone_verified(
            &blob,
            blob_file,
            &leaf,
            sha,
            expected_size,
            executable,
            Some((&self.root, &stage_dir)),
        ) {
            Ok(Some(staged)) => {
                let _ = blob_parent.touch_leaf_mtime(&blob_leaf);
                Ok(Some(staged))
            }
            Ok(None) => {
                if env::var("COW_WT_STORE_VERIFY").as_deref() == Ok("1") {
                    let _ = self.quarantine_path(&blob);
                }
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Stage, verify, and atomically publish a single store blob into `dst` beneath `out_root`.
    pub fn restore_blob_to_file(
        &self,
        sha: &str,
        expected_size: u64,
        out_root: &Path,
        dst: &Path,
        executable: bool,
    ) -> io::Result<bool> {
        let Some(staged) =
            self.stage_blob_for_file(sha, expected_size, out_root, dst, executable)?
        else {
            return Ok(false);
        };
        staged.publish()
    }

    pub fn read_blob_verified(&self, sha: &str, expected_size: u64) -> Option<Vec<u8>> {
        let blob = self.blob_path(sha).ok()?;
        let (blob_parent, blob_leaf) =
            platform::SafeParentDir::open_existing(&self.root, &blob).ok()?;
        let mut f = blob_parent.open_leaf_readonly(&blob_leaf).ok()?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).ok()?;
        if buf.len() as u64 != expected_size || sha256_bytes(&buf) != sha {
            if env::var("COW_WT_STORE_VERIFY").as_deref() == Ok("1") {
                let _ = self.quarantine_path(&blob);
            }
            return None;
        }
        let _ = blob_parent.touch_leaf_mtime(&blob_leaf);
        Some(buf)
    }

    fn open_store_file_nofollow(&self, path: &Path) -> io::Result<File> {
        let (parent, leaf) = platform::SafeParentDir::open_existing(&self.root, path)?;
        parent.open_leaf_readonly(&leaf)
    }

    pub fn load_deps_index(&self, base_key: &str) -> Option<BaseKeyDepsIndex> {
        let path = self.unit_deps_path(base_key).ok()?;
        let mut f = self.open_store_file_nofollow(&path).ok()?;
        let mut s = String::new();
        f.read_to_string(&mut s).ok()?;
        serde_json::from_str(&s).ok()
    }

    pub fn save_deps_index(&self, base_key: &str, dep_set: DepSetRecord) -> io::Result<()> {
        let path = self.unit_deps_path(base_key)?;
        let mut idx = self.load_deps_index(base_key).unwrap_or(BaseKeyDepsIndex {
            version: 1,
            dep_sets: Vec::new(),
        });
        // Keep up to 8 distinct dep-sets per base_key so branch switches stay warm.
        idx.dep_sets
            .retain(|d| !(d.files == dep_set.files && d.env_vars == dep_set.env_vars));
        idx.dep_sets.insert(0, dep_set);
        idx.dep_sets.truncate(8);
        idx.version = 1;
        let bytes = serde_json::to_vec(&idx).map_err(io::Error::other)?;
        self.write_atomic_private(&path, &bytes)
    }

    pub fn load_unit_manifest(
        &self,
        base_key: &str,
        input_hash: &str,
    ) -> Option<RustUnitManifest> {
        let path = self.unit_manifest_path(base_key, input_hash).ok()?;
        let (parent, leaf) = platform::SafeParentDir::open_existing(&self.root, &path).ok()?;
        let mut f = parent.open_leaf_readonly(&leaf).ok()?;
        let mut s = String::new();
        f.read_to_string(&mut s).ok()?;
        let m: RustUnitManifest = serde_json::from_str(&s).ok()?;
        if m.version != 1 || m.base_key != base_key || m.input_hash != input_hash {
            return None;
        }
        let _ = parent.touch_leaf_mtime(&leaf);
        Some(m)
    }

    pub fn save_unit_manifest(&self, manifest: &RustUnitManifest) -> io::Result<()> {
        let path = self.unit_manifest_path(&manifest.base_key, &manifest.input_hash)?;
        let bytes = serde_json::to_vec(manifest).map_err(io::Error::other)?;
        self.write_atomic_private(&path, &bytes)
    }

    pub fn load_native_manifest(&self, key: &str) -> Option<NativeObjManifest> {
        let path = self.native_manifest_path(key).ok()?;
        let (parent, leaf) = platform::SafeParentDir::open_existing(&self.root, &path).ok()?;
        let mut f = parent.open_leaf_readonly(&leaf).ok()?;
        let mut s = String::new();
        f.read_to_string(&mut s).ok()?;
        let m: NativeObjManifest = serde_json::from_str(&s).ok()?;
        if m.version != 1 || m.key != key || !is_valid_sha256_hex(&m.blob_sha256) {
            return None;
        }
        let _ = parent.touch_leaf_mtime(&leaf);
        Some(m)
    }

    pub fn save_native_manifest(&self, manifest: &NativeObjManifest) -> io::Result<()> {
        let path = self.native_manifest_path(&manifest.key)?;
        let bytes = serde_json::to_vec(manifest).map_err(io::Error::other)?;
        self.write_atomic_private(&path, &bytes)
    }

    fn quarantine_path(&self, path: &Path) -> io::Result<()> {
        platform::create_private_dir_all(&self.quarantine_dir())?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("stray");
        let dst = self.quarantine_dir().join(format!(
            "{}-{}-{}",
            now_unix_secs(),
            &uuid::Uuid::new_v4().simple().to_string()[..8],
            name
        ));
        if fs::rename(path, &dst).is_err() {
            platform::remove_subvol_or_tree(path);
        }
        Ok(())
    }

    pub fn stats(&self) -> io::Result<StoreStats> {
        self.check_root_dirs_not_symlinks()?;
        let mut rust_units = 0u64;
        let mut native_objects = 0u64;
        let mut blobs = 0u64;
        let mut total_bytes = 0u64;
        let mut quarantine_entries = 0u64;

        if fs::symlink_metadata(&self.root).is_ok() {
            for p in walk_files(&self.blobs_dir()) {
                if let Ok(m) = fs::symlink_metadata(&p) {
                    if !m.file_type().is_symlink() && m.is_file() {
                        blobs += 1;
                        total_bytes += m.len();
                    }
                }
            }
            for p in walk_files(&self.units_dir()) {
                if let Ok(m) = fs::symlink_metadata(&p) {
                    if !m.file_type().is_symlink() && m.is_file() {
                        total_bytes += m.len();
                        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                            if name.ends_with(".json") && !name.ends_with(".deps.json") {
                                rust_units += 1;
                            }
                        }
                    }
                }
            }
            for p in walk_files(&self.native_dir()) {
                if let Ok(m) = fs::symlink_metadata(&p) {
                    if !m.file_type().is_symlink() && m.is_file() {
                        total_bytes += m.len();
                        if p.extension().and_then(|e| e.to_str()) == Some("json") {
                            native_objects += 1;
                        }
                    }
                }
            }
            let qdir = self.quarantine_dir();
            if let Ok(qm) = fs::symlink_metadata(&qdir) {
                if !qm.file_type().is_symlink() && qm.is_dir() {
                    if let Ok(rd) = fs::read_dir(&qdir) {
                        quarantine_entries = rd.flatten().count() as u64;
                    }
                }
            }
        }

        Ok(StoreStats {
            root: self.root.to_string_lossy().into_owned(),
            backend: platform::backend_kind(&self.root).as_str().to_string(),
            rust_units,
            native_objects,
            blobs,
            total_logical_bytes: total_bytes,
            total_logical_mib: (total_bytes as f64 / (1024.0 * 1024.0) * 100.0).round() / 100.0,
            quarantine_entries,
        })
    }

    /// Verify that store root and top-level subdirectories are real directories (not symlinks).
    /// Propagates unexpected metadata errors (e.g. `PermissionDenied`) rather than treating them
    /// as absent directories.
    fn check_root_dirs_not_symlinks(&self) -> io::Result<()> {
        for d in [
            self.root.clone(),
            self.blobs_dir(),
            self.units_dir(),
            self.native_dir(),
            self.quarantine_dir(),
            self.staging_dir(),
        ] {
            match fs::symlink_metadata(&d) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "refusing symlink or non-directory store path: {}",
                                d.display()
                            ),
                        ));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Rehash every blob and validate every manifest; move damaged/stray/symlinked items to
    /// `quarantine/` unless `dry_run` is true.
    pub fn verify(&self, dry_run: bool) -> io::Result<VerifyReport> {
        self.check_root_dirs_not_symlinks()?;
        let mut blobs_checked = 0u64;
        let mut manifests_checked = 0u64;
        let mut issues = Vec::new();
        let mut quarantined = 0u64;
        let mut valid_blobs: HashMap<String, u64> = HashMap::new();

        // 1. Verify blobs
        for p in walk_entries(&self.blobs_dir()) {
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with(".blob-") || name.starts_with(".tmp-") {
                continue;
            }
            if meta.file_type().is_symlink() {
                issues.push(format!("symlink in blobs: {}", p.display()));
                if !dry_run && self.quarantine_path(&p).is_ok() {
                    quarantined += 1;
                }
                continue;
            }
            if meta.is_dir() {
                let is_shard = p.parent() == Some(self.blobs_dir().as_path())
                    && name.len() == 2
                    && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
                if !is_shard {
                    issues.push(format!("stray dir in blobs: {}", p.display()));
                    if !dry_run && self.quarantine_path(&p).is_ok() {
                        quarantined += 1;
                    }
                }
                continue;
            }
            if !is_valid_sha256_hex(name) {
                issues.push(format!("stray file in blobs: {}", p.display()));
                if !dry_run && self.quarantine_path(&p).is_ok() {
                    quarantined += 1;
                }
                continue;
            }
            blobs_checked += 1;
            match self
                .open_store_file_nofollow(&p)
                .and_then(sha256_open_file)
            {
                Ok((actual, sz)) if actual == name => {
                    valid_blobs.insert(actual, sz);
                }
                Ok((actual, _)) => {
                    issues.push(format!(
                        "corrupt blob {}: hash mismatch (got {actual})",
                        p.display()
                    ));
                    if !dry_run && self.quarantine_path(&p).is_ok() {
                        quarantined += 1;
                    }
                }
                Err(e) => {
                    issues.push(format!("unreadable blob {}: {e}", p.display()));
                    if !dry_run && self.quarantine_path(&p).is_ok() {
                        quarantined += 1;
                    }
                }
            }
        }

        // 2. Verify Rust unit manifests
        for p in walk_entries(&self.units_dir()) {
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with(".tmp-") {
                continue;
            }
            if meta.file_type().is_symlink() {
                issues.push(format!("symlink in units: {}", p.display()));
                if !dry_run && self.quarantine_path(&p).is_ok() {
                    quarantined += 1;
                }
                continue;
            }
            if meta.is_dir() {
                continue;
            }
            if name.ends_with(".deps.json") {
                manifests_checked += 1;
                let ok = self
                    .open_store_file_nofollow(&p)
                    .ok()
                    .and_then(|mut f| {
                        let mut s = String::new();
                        f.read_to_string(&mut s).ok()?;
                        serde_json::from_str::<BaseKeyDepsIndex>(&s).ok()
                    })
                    .is_some();
                if !ok {
                    issues.push(format!("corrupt deps index: {}", p.display()));
                    if !dry_run && self.quarantine_path(&p).is_ok() {
                        quarantined += 1;
                    }
                }
                continue;
            }
            if !name.ends_with(".json") {
                issues.push(format!("stray file in units: {}", p.display()));
                if !dry_run && self.quarantine_path(&p).is_ok() {
                    quarantined += 1;
                }
                continue;
            }
            manifests_checked += 1;
            let parsed = self.open_store_file_nofollow(&p).ok().and_then(|mut f| {
                let mut s = String::new();
                f.read_to_string(&mut s).ok()?;
                serde_json::from_str::<RustUnitManifest>(&s).ok()
            });
            let Some(m) = parsed else {
                issues.push(format!("corrupt unit manifest: {}", p.display()));
                if !dry_run && self.quarantine_path(&p).is_ok() {
                    quarantined += 1;
                }
                continue;
            };
            let missing_blob = m
                .outputs
                .iter()
                .any(|o| valid_blobs.get(&o.sha256).copied() != Some(o.size));
            if missing_blob {
                issues.push(format!(
                    "unit manifest references missing/corrupt blob: {}",
                    p.display()
                ));
                if !dry_run && self.quarantine_path(&p).is_ok() {
                    quarantined += 1;
                }
            }
        }

        // 3. Verify native C/C++ manifests
        for p in walk_entries(&self.native_dir()) {
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with(".tmp-") || meta.is_dir() {
                continue;
            }
            if meta.file_type().is_symlink() || !name.ends_with(".json") {
                issues.push(format!("invalid entry in native: {}", p.display()));
                if !dry_run && self.quarantine_path(&p).is_ok() {
                    quarantined += 1;
                }
                continue;
            }
            manifests_checked += 1;
            let parsed = self.open_store_file_nofollow(&p).ok().and_then(|mut f| {
                let mut s = String::new();
                f.read_to_string(&mut s).ok()?;
                serde_json::from_str::<NativeObjManifest>(&s).ok()
            });
            let valid = parsed.is_some_and(|m| valid_blobs.get(&m.blob_sha256).copied() == Some(m.size));
            if !valid {
                issues.push(format!("invalid native manifest: {}", p.display()));
                if !dry_run && self.quarantine_path(&p).is_ok() {
                    quarantined += 1;
                }
            }
        }

        let issues_found = issues.len() as u64;
        Ok(VerifyReport {
            root: self.root.to_string_lossy().into_owned(),
            dry_run,
            blobs_checked,
            manifests_checked,
            issues_found,
            quarantined,
            details: issues,
        })
    }

    /// Garbage-collect manifests older than `max_age_days`, then LRU-evict manifests if total
    /// retained store bytes exceed `max_size_bytes`, then delete unreferenced blobs, orphan
    /// `.deps.json` indexes, abandoned temp files, and aged (or over-budget) quarantine files.
    pub fn gc(
        &self,
        max_age_days: u64,
        max_size_bytes: Option<u64>,
        dry_run: bool,
    ) -> io::Result<GcReport> {
        self.check_root_dirs_not_symlinks()?;
        // If the store root is absent (`NotFound`), return immediately so we never scan without a
        // lock while a concurrent first publisher creates the store. Propagate any other error
        // (such as `PermissionDenied`).
        match fs::symlink_metadata(&self.root) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(GcReport {
                    root: self.root.to_string_lossy().into_owned(),
                    dry_run,
                    max_age_days,
                    max_size_bytes,
                    manifests_removed: 0,
                    blobs_removed: 0,
                    quarantine_removed: 0,
                    bytes_freed: 0,
                    bytes_remaining: 0,
                });
            }
            Err(e) => return Err(e),
        }
        let _guard = if !dry_run {
            Some(self.lock_exclusive()?)
        } else {
            None
        };

        let cutoff = SystemTime::now()
            .checked_sub(Duration::from_secs(max_age_days.saturating_mul(86400)))
            .unwrap_or(UNIX_EPOCH);

        struct ManifestEntry {
            path: PathBuf,
            base_key: Option<String>,
            mtime: SystemTime,
            blobs: Vec<(String, u64)>,
            manifest_size: u64,
        }

        let mut entries: Vec<ManifestEntry> = Vec::new();
        let mut deps_indexes: Vec<(PathBuf, String, u64)> = Vec::new();
        let mut temp_files: Vec<(PathBuf, u64)> = Vec::new();

        for p in walk_files(&self.units_dir()) {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if name.starts_with(".tmp-") || name.starts_with(".blob-") {
                temp_files.push((p, meta.len()));
                continue;
            }
            if let Some(base) = name.strip_suffix(".deps.json") {
                let base_owned = base.to_string();
                deps_indexes.push((p, base_owned, meta.len()));
                continue;
            }
            if !name.ends_with(".json") {
                continue;
            }
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            let parsed = self.open_store_file_nofollow(&p).ok().and_then(|mut f| {
                let mut s = String::new();
                f.read_to_string(&mut s).ok()?;
                serde_json::from_str::<RustUnitManifest>(&s).ok()
            });
            let (base_key, blobs) = match parsed {
                Some(m) => (
                    Some(m.base_key),
                    m.outputs.into_iter().map(|o| (o.sha256, o.size)).collect(),
                ),
                None => (None, Vec::new()),
            };
            entries.push(ManifestEntry {
                path: p,
                base_key,
                mtime,
                blobs,
                manifest_size: meta.len(),
            });
        }
        for p in walk_files(&self.native_dir()) {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if name.starts_with(".tmp-") || name.starts_with(".blob-") {
                temp_files.push((p, meta.len()));
                continue;
            }
            if !name.ends_with(".json") {
                continue;
            }
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            let blobs = self
                .open_store_file_nofollow(&p)
                .ok()
                .and_then(|mut f| {
                    let mut s = String::new();
                    f.read_to_string(&mut s).ok()?;
                    let m: NativeObjManifest = serde_json::from_str(&s).ok()?;
                    Some(vec![(m.blob_sha256, m.size)])
                })
                .unwrap_or_default();
            entries.push(ManifestEntry {
                path: p,
                base_key: None,
                mtime,
                blobs,
                manifest_size: meta.len(),
            });
        }
        for p in walk_files(&self.blobs_dir()) {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with(".tmp-") || name.starts_with(".blob-") {
                if let Ok(meta) = fs::symlink_metadata(&p) {
                    temp_files.push((p, meta.len()));
                }
            }
        }
        for p in walk_files(&self.staging_dir()) {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with(".cow-") {
                if let Ok(meta) = fs::symlink_metadata(&p) {
                    temp_files.push((p, meta.len()));
                }
            }
        }

        // Sweep abandoned temporary files (safe under exclusive store lock).
        let mut bytes_freed = 0u64;
        let mut failed_temp_bytes = 0u64;
        for (tp, sz) in temp_files {
            if dry_run || fs::remove_file(&tp).is_ok() {
                bytes_freed += sz;
            } else {
                failed_temp_bytes += sz;
            }
        }

        // Sort oldest-first for age and LRU eviction.
        entries.sort_by_key(|e| e.mtime);

        let mut manifests_removed = 0u64;
        let mut kept: Vec<ManifestEntry> = Vec::new();

        for entry in entries {
            if entry.mtime < cutoff {
                let removed_ok = dry_run || fs::remove_file(&entry.path).is_ok();
                if removed_ok {
                    manifests_removed += 1;
                    bytes_freed += entry.manifest_size;
                } else {
                    kept.push(entry);
                }
            } else {
                kept.push(entry);
            }
        }

        // First sweep only aged quarantine items; non-aged quarantine entries are only evicted
        // below if the retained store actually exceeds `max_size_bytes`.
        let mut quarantine_removed = 0u64;
        let mut q_entries: Vec<(PathBuf, SystemTime, u64)> = Vec::new();
        if let Ok(meta) = fs::symlink_metadata(self.quarantine_dir()) {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                if let Ok(rd) = fs::read_dir(self.quarantine_dir()) {
                    for item in rd.flatten() {
                        let p = item.path();
                        let mtime = fs::symlink_metadata(&p)
                            .ok()
                            .and_then(|x| x.modified().ok())
                            .unwrap_or(UNIX_EPOCH);
                        let sz = entry_tree_bytes(&p);
                        q_entries.push((p, mtime, sz));
                    }
                }
            }
        }
        q_entries.sort_by_key(|e| e.1);
        let mut q_surviving: Vec<(PathBuf, u64)> = Vec::new();
        for (p, mtime, sz) in q_entries {
            if mtime < cutoff {
                if dry_run {
                    quarantine_removed += 1;
                    bytes_freed += sz;
                } else {
                    platform::remove_subvol_or_tree(&p);
                    if fs::symlink_metadata(&p).is_err() {
                        quarantine_removed += 1;
                        bytes_freed += sz;
                    } else {
                        q_surviving.push((p, sz));
                    }
                }
            } else {
                q_surviving.push((p, sz));
            }
        }

        // Enforce optional max_size_bytes: account for failed temp files, quarantine items,
        // manifests, referenced blobs, and retained `.deps.json` indexes. Only evict quarantine
        // and LRU manifests when total retained bytes exceed `limit`. When the last manifest for
        // a `base_key` is evicted, remove its `.deps.json` immediately and only decrement
        // `active_bytes` for index files whose deletion actually succeeded.
        let mut deps_already_deleted: HashSet<PathBuf> = HashSet::new();
        if let Some(limit) = max_size_bytes {
            let mut blob_refcount: HashMap<String, (usize, u64)> = HashMap::new();
            let mut base_refcount: HashMap<String, usize> = HashMap::new();
            let mut deps_by_base: HashMap<String, Vec<(PathBuf, u64)>> = HashMap::new();
            for (dp, base, sz) in &deps_indexes {
                deps_by_base
                    .entry(base.clone())
                    .or_default()
                    .push((dp.clone(), *sz));
            }

            let mut active_bytes = failed_temp_bytes;
            for (_, sz) in &q_surviving {
                active_bytes += *sz;
            }
            for e in &kept {
                active_bytes += e.manifest_size;
                if let Some(bk) = &e.base_key {
                    let bc = base_refcount.entry(bk.clone()).or_insert(0);
                    if *bc == 0 {
                        if let Some(list) = deps_by_base.get(bk) {
                            for (_, dsz) in list {
                                active_bytes += *dsz;
                            }
                        }
                    }
                    *bc += 1;
                }
                for (sha, sz) in &e.blobs {
                    let rc = blob_refcount.entry(sha.clone()).or_insert((0, *sz));
                    if rc.0 == 0 {
                        active_bytes += *sz;
                    }
                    rc.0 += 1;
                }
            }

            // Evict non-aged quarantine entries oldest-first only while over budget.
            if active_bytes > limit {
                let mut q_after: Vec<(PathBuf, u64)> = Vec::with_capacity(q_surviving.len());
                for (p, sz) in q_surviving {
                    if active_bytes > limit {
                        if dry_run {
                            quarantine_removed += 1;
                            bytes_freed += sz;
                            active_bytes = active_bytes.saturating_sub(sz);
                            continue;
                        }
                        platform::remove_subvol_or_tree(&p);
                        if fs::symlink_metadata(&p).is_err() {
                            quarantine_removed += 1;
                            bytes_freed += sz;
                            active_bytes = active_bytes.saturating_sub(sz);
                            continue;
                        }
                    }
                    q_after.push((p, sz));
                }
                q_surviving = q_after;
            }

            // Evict oldest surviving manifests while still over budget.
            if active_bytes > limit {
                let mut survivors: Vec<ManifestEntry> = Vec::with_capacity(kept.len());
                for e in kept {
                    if active_bytes > limit {
                        let removed_ok = dry_run || fs::remove_file(&e.path).is_ok();
                        if removed_ok {
                            manifests_removed += 1;
                            bytes_freed += e.manifest_size;
                            active_bytes = active_bytes.saturating_sub(e.manifest_size);
                            if let Some(bk) = &e.base_key {
                                if let Some(bc) = base_refcount.get_mut(bk) {
                                    *bc = bc.saturating_sub(1);
                                    if *bc == 0 {
                                        if let Some(list) = deps_by_base.get(bk) {
                                            for (dp, dsz) in list {
                                                if dry_run || fs::remove_file(dp).is_ok() {
                                                    deps_already_deleted.insert(dp.clone());
                                                    bytes_freed += *dsz;
                                                    active_bytes = active_bytes.saturating_sub(*dsz);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            for (sha, sz) in &e.blobs {
                                if let Some(rc) = blob_refcount.get_mut(sha) {
                                    rc.0 = rc.0.saturating_sub(1);
                                    if rc.0 == 0 {
                                        active_bytes = active_bytes.saturating_sub(*sz);
                                    }
                                }
                            }
                            continue;
                        }
                    }
                    survivors.push(e);
                }
                kept = survivors;
            }
        }

        let quarantine_kept_bytes: u64 = q_surviving.iter().map(|(_, sz)| *sz).sum();

        // Collect all blobs and base_keys referenced by surviving manifests.
        let mut referenced_blobs: HashSet<String> = HashSet::new();
        let mut referenced_bases: HashSet<String> = HashSet::new();
        for e in &kept {
            if let Some(bk) = &e.base_key {
                referenced_bases.insert(bk.clone());
            }
            for (sha, _) in &e.blobs {
                referenced_blobs.insert(sha.clone());
            }
        }

        // Sweep orphan `.deps.json` indexes and include retained indexes + failed temps in bytes_remaining.
        let mut bytes_remaining = failed_temp_bytes + quarantine_kept_bytes;
        for (dp, base, sz) in deps_indexes {
            if deps_already_deleted.contains(&dp) {
                continue;
            }
            if !referenced_bases.contains(&base) {
                if dry_run || fs::remove_file(&dp).is_ok() {
                    bytes_freed += sz;
                } else {
                    bytes_remaining += sz;
                }
            } else {
                bytes_remaining += sz;
            }
        }

        for e in &kept {
            bytes_remaining += e.manifest_size;
        }

        // Sweep unreferenced blobs.
        let mut blobs_removed = 0u64;
        for p in walk_files(&self.blobs_dir()) {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !is_valid_sha256_hex(name) {
                continue;
            }
            let sz = fs::symlink_metadata(&p).map(|m| m.len()).unwrap_or(0);
            if !referenced_blobs.contains(name) {
                if dry_run || fs::remove_file(&p).is_ok() {
                    blobs_removed += 1;
                    bytes_freed += sz;
                } else {
                    bytes_remaining += sz;
                }
            } else {
                bytes_remaining += sz;
            }
        }

        Ok(GcReport {
            root: self.root.to_string_lossy().into_owned(),
            dry_run,
            max_age_days,
            max_size_bytes,
            manifests_removed,
            blobs_removed,
            quarantine_removed,
            bytes_freed,
            bytes_remaining,
        })
    }
}

fn entry_tree_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() || meta.is_file() {
        return meta.len();
    }
    if meta.is_dir() {
        let mut total = 0u64;
        for p in walk_files(path) {
            if let Ok(m) = fs::symlink_metadata(&p) {
                if !m.file_type().is_symlink() && m.is_file() {
                    total = total.saturating_add(m.len());
                }
            }
        }
        return total;
    }
    0
}

fn walk_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(root_meta) = fs::symlink_metadata(root) else {
        return out;
    };
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return out;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(p);
            } else if meta.is_file() {
                out.push(p);
            }
        }
    }
    out
}

fn walk_entries(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(root_meta) = fs::symlink_metadata(root) else {
        return out;
    };
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return out;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            out.push(p.clone());
            if !meta.file_type().is_symlink() && meta.is_dir() {
                stack.push(p);
            }
        }
    }
    out
}
