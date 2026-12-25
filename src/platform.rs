//! Cross-platform copy-on-write filesystem primitives:
//! - Linux Btrfs: `libbtrfsutil` O(1) subvolume snapshots + kernel `FIDEDUPERANGE`
//! - macOS APFS: `clonefile(2)` in-kernel directory cloning + `statfs`
//! - Windows ReFS 3.14+: `GetVolumePathNameW`/`GetVolumeInformationW` (`FILE_SUPPORTS_BLOCK_REFCOUNTING`)
//!   + parallel `reflink-copy` (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`)

use std::env;
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    Btrfs,
    Apfs,
    Refs,
    Unsupported,
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BackendKind::Btrfs => "btrfs",
            BackendKind::Apfs => "apfs",
            BackendKind::Refs => "refs",
            BackendKind::Unsupported => "unsupported",
        }
    }

    /// True on filesystems where cloning is O(N) in file count (APFS `clonefile`, ReFS per-file
    /// block cloning) so a same-volume pre-cloned ready pool enables O(1) atomic `rename` checkout.
    pub fn uses_pool(self) -> bool {
        matches!(self, BackendKind::Apfs | BackendKind::Refs)
    }

    /// True on filesystems where cloning preserves exact file inodes/mtimes/ctimes and only
    /// changes `st_dev` (Linux Btrfs subvolume snapshots).
    pub fn uses_dev_only_patch(self) -> bool {
        matches!(self, BackendKind::Btrfs)
    }
}

pub fn user_home_dir() -> PathBuf {
    if let Ok(h) = env::var("HOME") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    if let Ok(h) = env::var("USERPROFILE") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    PathBuf::from(".")
}

/// Canonicalize a path and strip Windows `\\?\` verbatim prefixes so Git for Windows accepts it.
pub fn clean_canonicalize(path: &Path) -> PathBuf {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        if let Some(s) = canon.to_str() {
            if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{unc}"));
            }
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                return PathBuf::from(rest);
            }
        }
    }
    canon
}

pub fn nearest_existing_ancestor(path: &Path) -> PathBuf {
    let mut cur = if path.exists() {
        path.to_path_buf()
    } else {
        path.parent().unwrap_or(path).to_path_buf()
    };
    while !cur.exists() {
        let Some(p) = cur.parent() else { break };
        if p == cur {
            break;
        }
        cur = p.to_path_buf();
    }
    cur
}

pub fn real_git_bin() -> String {
    if let Ok(v) = env::var("GIT_COW_REAL_GIT") {
        if !v.is_empty() {
            return v;
        }
    }
    #[cfg(target_os = "macos")]
    {
        for candidate in ["/opt/homebrew/bin/git", "/usr/local/bin/git", "/usr/bin/git"] {
            if Path::new(candidate).exists() {
                return candidate.to_string();
            }
        }
        return "git".to_string();
    }
    #[cfg(target_os = "linux")]
    {
        if Path::new("/usr/bin/git").exists() {
            return "/usr/bin/git".to_string();
        }
        return "git".to_string();
    }
    #[cfg(windows)]
    {
        "git".to_string()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        "git".to_string()
    }
}

pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Configure a child command for hidden, detached background execution.
/// On Unix this moves the child into its own process group so parent process-group teardown
/// (e.g. after `cow-wt t3-create` exits) does not kill background `refill-pool` / `warm-one`.
/// On Windows this sets `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP` and redirects stdio to null.
pub fn configure_background_cmd(cmd: &mut Command) {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
}

/// Configure a foreground helper command (e.g. `git`) so it never flashes a console on Windows.
pub fn configure_quiet_cmd(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

pub fn touch_mtime_now(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if let Ok(f) = fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
        {
            if f.metadata().is_ok_and(|m| m.is_file()) {
                let _ = f.set_modified(SystemTime::now());
            }
        }
    }
    #[cfg(not(unix))]
    {
        if let Ok(meta) = fs::symlink_metadata(path) {
            if !meta.file_type().is_symlink() && meta.is_file() {
                if let Ok(f) = fs::OpenOptions::new().write(true).open(path) {
                    let _ = f.set_modified(SystemTime::now());
                }
            }
        }
    }
}

/// Update mtime of an existing regular file strictly beneath `root`, verifying every directory
/// component from `root` to `path` via open directory handles (`O_DIRECTORY | O_NOFOLLOW` on Unix)
/// so symlinked parents are never followed.
pub fn touch_mtime_under_root(root: &Path, path: &Path) {
    if let Ok((parent, leaf)) = SafeParentDir::open_existing(root, path) {
        let _ = parent.touch_leaf_mtime(&leaf);
    }
}

/// Resolve the cache directory for a given target worktree path (or default).
///
/// On Windows, when `GIT_COW_CACHE_DIR` is not set, places `.cow-wt-cache` on the target's own
/// ReFS volume mount point (e.g. `%USERPROFILE%\.t3\worktrees\.cow-wt-cache`) so seeds, pool
/// slots, and worktrees always live on the exact same ReFS volume.
pub fn cache_root_for_target(target_hint: Option<&Path>) -> PathBuf {
    if let Ok(v) = env::var("GIT_COW_CACHE_DIR") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    #[cfg(windows)]
    {
        if let Some(hint) = target_hint {
            let probe = nearest_existing_ancestor(hint);
            if let Some(mount) = win::volume_mount_point(&probe) {
                if win::volume_supports_block_cloning(&mount) {
                    return mount.join(".cow-wt-cache");
                }
            }
        }
        // Default on Windows: prefer `%USERPROFILE%\.t3\worktrees` if mounted on ReFS.
        let t3_wt = user_home_dir().join(".t3").join("worktrees");
        if t3_wt.exists() {
            if let Some(mount) = win::volume_mount_point(&t3_wt) {
                if win::volume_supports_block_cloning(&mount) {
                    return mount.join(".cow-wt-cache");
                }
            }
        }
        if let Ok(local) = env::var("LOCALAPPDATA") {
            if !local.is_empty() {
                return PathBuf::from(local).join("cow-wt").join("cache");
            }
        }
        return user_home_dir().join(".cache").join("git-cow-worktree");
    }
    #[cfg(target_os = "macos")]
    {
        let default_root = if let Ok(xdg) = env::var("XDG_CACHE_HOME") {
            if !xdg.is_empty() {
                PathBuf::from(xdg).join("git-cow-worktree")
            } else {
                user_home_dir().join(".cache").join("git-cow-worktree")
            }
        } else {
            user_home_dir().join(".cache").join("git-cow-worktree")
        };
        // If the target worktree (or ~/.t3/worktrees, following symlinks) lives on a different
        // APFS volume than ~/.cache (e.g. a dedicated ~/git APFS volume), place `.cow-wt-cache`
        // on that volume's mount point so APFS clonefile + rename stay same-volume.
        let probe_hint = target_hint
            .map(nearest_existing_ancestor)
            .or_else(|| {
                let t3_wt = user_home_dir().join(".t3").join("worktrees");
                t3_wt.exists().then_some(t3_wt)
            });
        if let Some(hint) = probe_hint {
            let real_hint = clean_canonicalize(&hint);
            let default_probe = nearest_existing_ancestor(&default_root);
            if macos::is_apfs(&real_hint) && !macos::same_apfs_volume(&real_hint, &default_probe) {
                if let Some(mnt) = macos::apfs_mount_point(&real_hint) {
                    let vol_cache = mnt.join(".cow-wt-cache");
                    if vol_cache.exists() || fs::create_dir_all(&vol_cache).is_ok() {
                        return vol_cache;
                    }
                }
            }
        }
        return default_root;
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let default_root = if let Ok(xdg) = env::var("XDG_CACHE_HOME") {
            if !xdg.is_empty() {
                PathBuf::from(xdg).join("git-cow-worktree")
            } else {
                user_home_dir().join(".cache").join("git-cow-worktree")
            }
        } else {
            user_home_dir().join(".cache").join("git-cow-worktree")
        };
        #[cfg(target_os = "linux")]
        if let Some(hint) = target_hint {
            let real_hint = clean_canonicalize(&nearest_existing_ancestor(hint));
            let default_probe = nearest_existing_ancestor(&default_root);
            if linux::is_btrfs(&real_hint) && !linux::same_btrfs_fs(&real_hint, &default_probe) {
                if let Some(mnt) = linux::btrfs_mount_point(&real_hint) {
                    let vol_cache = mnt.join(".cow-wt-cache");
                    if vol_cache.exists() || fs::create_dir_all(&vol_cache).is_ok() {
                        return vol_cache;
                    }
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = target_hint;
        default_root
    }
}

/// Exclusive/shared advisory file lock backed by `std::fs::File::lock` / `try_lock`
/// (cross-platform), refusing symlinks on both the lock file and its parent directory.
pub struct FileLock {
    file: File,
}

impl FileLock {
    fn open_lock_nofollow(path: &Path) -> io::Result<File> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                if let Ok(pm) = fs::symlink_metadata(parent) {
                    if pm.file_type().is_symlink() || !pm.is_dir() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "refusing symlink or non-directory lock parent: {}",
                                parent.display()
                            ),
                        ));
                    }
                } else {
                    create_private_dir_all(parent)?;
                }
            }
        }
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let leaf = path.file_name().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "lock path missing file name")
            })?;
            let c_parent = CString::new(parent.as_os_str().as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte")
            })?;
            let c_leaf = CString::new(leaf.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "leaf contains NUL byte")
            })?;

            let dir_raw = unsafe {
                libc::open(
                    c_parent.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if dir_raw < 0 {
                return Err(io::Error::last_os_error());
            }
            let dir_fd = unsafe { OwnedFd::from_raw_fd(dir_raw) };

            let file_raw = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    c_leaf.as_ptr(),
                    libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if file_raw < 0 {
                return Err(io::Error::last_os_error());
            }
            let file = unsafe { File::from_raw_fd(file_raw) };
            let meta = file.metadata()?;
            if !meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("lock path is not a regular file: {}", path.display()),
                ));
            }
            Ok(file)
        }
        #[cfg(not(unix))]
        {
            if let Ok(meta) = fs::symlink_metadata(path) {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing symlink or non-regular lock file: {}",
                            path.display()
                        ),
                    ));
                }
            }
            let file = fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .open(path)?;
            let meta = fs::symlink_metadata(path)?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing symlink lock file: {}", path.display()),
                ));
            }
            Ok(file)
        }
    }

    pub fn lock(path: &Path, nonblocking: bool) -> io::Result<Option<Self>> {
        let file = Self::open_lock_nofollow(path)?;
        if nonblocking {
            match file.try_lock() {
                Ok(()) => Ok(Some(Self { file })),
                Err(TryLockError::WouldBlock) => Ok(None),
                Err(TryLockError::Error(e)) => Err(e),
            }
        } else {
            file.lock()?;
            Ok(Some(Self { file }))
        }
    }

    pub fn lock_shared(path: &Path) -> io::Result<Self> {
        let file = Self::open_lock_nofollow(path)?;
        file.lock_shared()?;
        Ok(Self { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

// ---------------------------------------------------------------------------
// Linux Btrfs backend
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::{CStr, CString, c_char, c_int};
    use std::fs::{self, File};
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::AsRawFd;
    use std::path::Path;

    pub const BTRFS_SUPER_MAGIC: i64 = 0x9123_683e;
    /// Linux `BTRFS_IOC_FS_INFO` (`_IOR(0x94, 31, struct btrfs_ioctl_fs_info_args)` = 1024 bytes).
    /// Returns the 16-byte filesystem UUID at offset `16..32`, which is identical across all
    /// subvolumes of the same Btrfs filesystem (unlike `statfs().f_fsid`, which Btrfs XORs with
    /// each subvolume's `root_id`, and unlike `st_dev`, which is anonymous per subvolume).
    const BTRFS_IOC_FS_INFO: libc::c_ulong = 0x8400_941f;

    #[repr(C, align(8))]
    struct BtrfsFsInfoArgs {
        raw: [u8; 1024],
    }

    pub fn btrfs_fs_uuid_fd(fd: libc::c_int) -> Option<[u8; 16]> {
        let mut args = BtrfsFsInfoArgs { raw: [0u8; 1024] };
        let rc = unsafe { libc::ioctl(fd, BTRFS_IOC_FS_INFO as _, &mut args) };
        if rc != 0 {
            return None;
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&args.raw[16..32]);
        Some(uuid)
    }

    pub fn btrfs_fs_uuid(path: &Path) -> Option<[u8; 16]> {
        use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

        let c = c_path(path).ok()?;
        let raw = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return None;
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
            return None;
        }
        let ftype = st.st_mode & libc::S_IFMT;
        if ftype != libc::S_IFREG && ftype != libc::S_IFDIR {
            return None;
        }
        btrfs_fs_uuid_fd(fd.as_raw_fd())
    }

    pub fn extent_device_for_fd(
        fd: libc::c_int,
        st_dev: u64,
        cache: Option<&super::ExtentDeviceCache>,
    ) -> super::ExtentDevice {
        if let Some(c) = cache {
            if let Ok(guard) = c.btrfs_uuids.read() {
                if let Some(&uuid) = guard.get(&st_dev) {
                    return super::ExtentDevice::BtrfsUuid(uuid);
                }
            }
        }
        match btrfs_fs_uuid_fd(fd) {
            Some(uuid) => {
                if let Some(c) = cache {
                    if let Ok(mut guard) = c.btrfs_uuids.write() {
                        guard.insert(st_dev, uuid);
                    }
                }
                super::ExtentDevice::BtrfsUuid(uuid)
            }
            None => super::ExtentDevice::OsDev(st_dev),
        }
    }

    #[repr(C)]
    struct QgroupInherit {
        _private: [u8; 0],
    }

    unsafe extern "C" {
        fn btrfs_util_strerror(err: c_int) -> *const c_char;
        fn btrfs_util_subvolume_is_valid(path: *const c_char) -> c_int;
        fn btrfs_util_subvolume_set_read_only(path: *const c_char, read_only: bool) -> c_int;
        fn btrfs_util_subvolume_create(
            path: *const c_char,
            flags: c_int,
            unused: *mut u64,
            qgroup_inherit: *mut QgroupInherit,
        ) -> c_int;
        fn btrfs_util_subvolume_snapshot(
            source: *const c_char,
            path: *const c_char,
            flags: c_int,
            unused: *mut u64,
            qgroup_inherit: *mut QgroupInherit,
        ) -> c_int;
    }

    fn err_msg(code: c_int) -> String {
        unsafe {
            let ptr = btrfs_util_strerror(code);
            if ptr.is_null() {
                format!("btrfsutil error {code}")
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        }
    }

    fn c_path(path: &Path) -> io::Result<CString> {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FsId {
        pub f_type: i64,
        pub fsid: u64,
    }

    pub fn statfs_id(path: &Path) -> io::Result<FsId> {
        let st = rustix::fs::statfs(path).map_err(io::Error::from)?;
        let vfs = rustix::fs::statvfs(path).map_err(io::Error::from)?;
        Ok(FsId {
            f_type: st.f_type as i64,
            fsid: vfs.f_fsid,
        })
    }

    pub fn is_btrfs(path: &Path) -> bool {
        statfs_id(path).is_ok_and(|id| id.f_type == BTRFS_SUPER_MAGIC)
    }

    pub fn same_btrfs_fs(a: &Path, b: &Path) -> bool {
        match (statfs_id(a), statfs_id(b)) {
            (Ok(ia), Ok(ib))
                if ia.f_type == BTRFS_SUPER_MAGIC && ib.f_type == BTRFS_SUPER_MAGIC =>
            {
                if let (Some(ua), Some(ub)) = (btrfs_fs_uuid(a), btrfs_fs_uuid(b)) {
                    ua == ub
                } else {
                    ia.fsid == ib.fsid
                }
            }
            _ => false,
        }
    }

    /// Find the mount root of the Btrfs filesystem containing `path` by walking ancestors while
    /// they belong to the same Btrfs filesystem UUID (never stopping at nested subvolume roots).
    pub fn btrfs_mount_point(path: &Path) -> Option<std::path::PathBuf> {
        let base = statfs_id(path).ok()?;
        if base.f_type != BTRFS_SUPER_MAGIC {
            return None;
        }
        let base_uuid = btrfs_fs_uuid(path);
        let mut cur = path.to_path_buf();
        while let Some(parent) = cur.parent() {
            if parent == cur {
                break;
            }
            match statfs_id(parent) {
                Ok(pid) if pid.f_type == BTRFS_SUPER_MAGIC => {
                    let same = match (base_uuid, btrfs_fs_uuid(parent)) {
                        (Some(u1), Some(u2)) => u1 == u2,
                        _ => pid.fsid == base.fsid,
                    };
                    if same {
                        cur = parent.to_path_buf();
                    } else {
                        break;
                    }
                }
                _ => break,
            }
        }
        Some(cur)
    }

    pub fn create_subvolume(path: &Path) -> io::Result<()> {
        let c = c_path(path)?;
        let rc = unsafe {
            btrfs_util_subvolume_create(c.as_ptr(), 0, std::ptr::null_mut(), std::ptr::null_mut())
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "create_subvolume({}): {}",
                path.display(),
                err_msg(rc)
            )))
        }
    }

    pub fn create_snapshot(source: &Path, dest: &Path) -> io::Result<()> {
        let cs = c_path(source)?;
        let cd = c_path(dest)?;
        let rc = unsafe {
            btrfs_util_subvolume_snapshot(
                cs.as_ptr(),
                cd.as_ptr(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "create_snapshot({} -> {}): {}",
                source.display(),
                dest.display(),
                err_msg(rc)
            )))
        }
    }

    pub fn set_subvolume_read_only(path: &Path, read_only: bool) -> io::Result<()> {
        let c = c_path(path)?;
        let rc = unsafe { btrfs_util_subvolume_set_read_only(c.as_ptr(), read_only) };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "set_subvolume_read_only({}, {}): {}",
                path.display(),
                read_only,
                err_msg(rc)
            )))
        }
    }

    pub fn is_subvolume(path: &Path) -> bool {
        c_path(path)
            .map(|c| unsafe { btrfs_util_subvolume_is_valid(c.as_ptr()) == 0 })
            .unwrap_or(false)
    }

    /// Linux `FS_IOC_FIEMAP` ioctl (`_IOWR('f', 11, struct fiemap)` = `0xc020660b`).
    /// Distinguishes uncompressed physical ranges, compressed/encoded extents (`FIEMAP_EXTENT_ENCODED`,
    /// where `fe_length` is uncompressed logical length and must not be interval-merged with neighbors),
    /// and inode-private inline/delalloc extents.
    pub fn file_physical_extents(
        path: &Path,
        cache: Option<&super::ExtentDeviceCache>,
    ) -> Option<Vec<super::PhysicalExtent>> {
        use std::os::unix::fs::MetadataExt;

        const FS_IOC_FIEMAP: libc::c_ulong = 0xc020_660b;
        const FIEMAP_EXTENT_LAST: u32 = 0x0000_0001;
        const FIEMAP_EXTENT_UNKNOWN: u32 = 0x0000_0002;
        const FIEMAP_EXTENT_DELALLOC: u32 = 0x0000_0004;
        const FIEMAP_EXTENT_ENCODED: u32 = 0x0000_0008;
        const FIEMAP_EXTENT_DATA_INLINE: u32 = 0x0000_0200;
        const BATCH: usize = 64;

        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        struct FiemapExtent {
            fe_logical: u64,
            fe_physical: u64,
            fe_length: u64,
            fe_reserved64: [u64; 2],
            fe_flags: u32,
            fe_reserved: [u32; 3],
        }

        #[repr(C)]
        struct FiemapReq {
            fm_start: u64,
            fm_length: u64,
            fm_flags: u32,
            fm_mapped_extents: u32,
            fm_extent_count: u32,
            fm_reserved: u32,
            fm_extents: [FiemapExtent; BATCH],
        }

        let file = File::open(path).ok()?;
        let meta = file.metadata().ok()?;
        let file_len = meta.len();
        if file_len == 0 {
            return Some(Vec::new());
        }
        let dev = meta.dev();
        let ino = meta.ino();
        let extent_dev = extent_device_for_fd(file.as_raw_fd(), dev, cache);

        let mut out = Vec::new();
        let mut start = 0u64;
        loop {
            let mut req = FiemapReq {
                fm_start: start,
                fm_length: u64::MAX.saturating_sub(start),
                fm_flags: 0,
                fm_mapped_extents: 0,
                fm_extent_count: BATCH as u32,
                fm_reserved: 0,
                fm_extents: [FiemapExtent::default(); BATCH],
            };
            let rc = unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP as _, &mut req) };
            if rc != 0 {
                return None;
            }
            let count = (req.fm_mapped_extents as usize).min(BATCH);
            if count == 0 {
                break;
            }
            let mut saw_last = false;
            for ext in &req.fm_extents[..count] {
                if (ext.fe_flags & FIEMAP_EXTENT_LAST) != 0 {
                    saw_last = true;
                }
                let is_private = (ext.fe_flags
                    & (FIEMAP_EXTENT_UNKNOWN | FIEMAP_EXTENT_DELALLOC | FIEMAP_EXTENT_DATA_INLINE))
                    != 0
                    || ext.fe_physical == 0;
                if is_private {
                    out.push(super::PhysicalExtent::Private {
                        dev,
                        ino,
                        logical: ext.fe_logical,
                        len: ext.fe_length,
                    });
                } else if (ext.fe_flags & FIEMAP_EXTENT_ENCODED) != 0 {
                    out.push(super::PhysicalExtent::Encoded {
                        dev: extent_dev,
                        phys: ext.fe_physical,
                        len: ext.fe_length,
                    });
                } else {
                    out.push(super::PhysicalExtent::Range {
                        dev: extent_dev,
                        start: ext.fe_physical,
                        len: ext.fe_length,
                    });
                }
                start = ext.fe_logical.saturating_add(ext.fe_length);
            }
            if saw_last || start >= file_len {
                break;
            }
        }
        Some(out)
    }

    /// Linux `FIDEDUPERANGE` ioctl (`_IOWR(0x94, 54, struct file_dedupe_range)`).
    ///
    /// Share `dst`'s blocks with `src` where the kernel finds the bytes equal. `admit` is asked
    /// before each chunk with the bytes about to be read; false stops early.
    pub fn dedupe_file_pair(
        src_file: &fs::File,
        dst: &Path,
        file_len: u64,
        admit: &dyn Fn(u64) -> bool,
    ) -> io::Result<u64> {
        const FIDEDUPERANGE: libc::c_ulong = 0xc018_9436;
        const CHUNK_LEN: u64 = 16 * 1024 * 1024;

        #[repr(C)]
        struct FileDedupeRangeInfo {
            dest_fd: i64,
            dest_offset: u64,
            bytes_deduped: u64,
            status: i32,
            reserved: u32,
        }

        #[repr(C)]
        struct FileDedupeRangeOne {
            src_offset: u64,
            src_length: u64,
            dest_count: u16,
            reserved1: u16,
            reserved2: u32,
            info: [FileDedupeRangeInfo; 1],
        }

        let dst_file = File::open(dst)
            .or_else(|_| fs::OpenOptions::new().read(true).write(true).open(dst))?;

        let mut total_deduped = 0u64;
        let mut offset = 0u64;
        while offset < file_len {
            let chunk = (file_len - offset).min(CHUNK_LEN);
            // The kernel reads both copies to compare them.
            if !admit(chunk * 2) {
                break;
            }
            let mut req = FileDedupeRangeOne {
                src_offset: offset,
                src_length: chunk,
                dest_count: 1,
                reserved1: 0,
                reserved2: 0,
                info: [FileDedupeRangeInfo {
                    dest_fd: dst_file.as_raw_fd() as i64,
                    dest_offset: offset,
                    bytes_deduped: 0,
                    status: 0,
                    reserved: 0,
                }],
            };
            let rc = unsafe { libc::ioctl(src_file.as_raw_fd(), FIDEDUPERANGE as _, &mut req) };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
            let info = &req.info[0];
            if info.status < 0 {
                return Err(io::Error::from_raw_os_error(-info.status));
            }
            if info.status == 1 {
                break;
            }
            total_deduped += info.bytes_deduped;
            if info.bytes_deduped == 0 {
                break;
            }
            offset += info.bytes_deduped;
        }
        Ok(total_deduped)
    }
}

// ---------------------------------------------------------------------------
// macOS APFS backend
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{CStr, CString};
    use std::fs;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    const CLONE_NOFOLLOW: libc::c_uint = 0x0001;
    const CLONE_NOOWNERCOPY: libc::c_uint = 0x0002;

    fn c_path(path: &Path) -> io::Result<CString> {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))
    }

    pub fn is_apfs(path: &Path) -> bool {
        let Ok(c) = c_path(path) else { return false };
        let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statfs(c.as_ptr(), &mut buf) };
        if rc != 0 {
            return false;
        }
        let fs_type = unsafe { CStr::from_ptr(buf.f_fstypename.as_ptr()) };
        fs_type.to_bytes() == b"apfs"
    }

    pub fn apfs_mount_point(path: &Path) -> Option<std::path::PathBuf> {
        let c = c_path(path).ok()?;
        let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statfs(c.as_ptr(), &mut buf) };
        if rc != 0 {
            return None;
        }
        let fs_type = unsafe { CStr::from_ptr(buf.f_fstypename.as_ptr()) };
        if fs_type.to_bytes() != b"apfs" {
            return None;
        }
        let mnt = unsafe { CStr::from_ptr(buf.f_mntonname.as_ptr()) };
        let s = std::ffi::OsStr::from_bytes(mnt.to_bytes());
        if s.is_empty() {
            None
        } else {
            Some(std::path::PathBuf::from(s))
        }
    }

    pub fn same_apfs_volume(a: &Path, b: &Path) -> bool {
        if !is_apfs(a) || !is_apfs(b) {
            return false;
        }
        match (fs::metadata(a), fs::metadata(b)) {
            (Ok(ma), Ok(mb)) => ma.dev() == mb.dev(),
            _ => false,
        }
    }

    /// In-kernel APFS directory or file clone via `clonefile(2)`.
    pub fn clone_dir_apfs(src: &Path, dst: &Path) -> io::Result<()> {
        let cs = c_path(src)?;
        let cd = c_path(dst)?;
        let rc = unsafe { libc::clonefile(cs.as_ptr(), cd.as_ptr(), CLONE_NOFOLLOW | CLONE_NOOWNERCOPY) };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Query physical extents on APFS via `fcntl(F_LOG2PHYS_EXT)` using `libc::log2phys`
    /// (which matches Darwin's `#pragma pack(4)` ABI layout) so shared `clonefile` blocks are
    /// counted once.
    pub fn file_physical_extents(path: &Path) -> Option<Vec<super::PhysicalExtent>> {
        use std::os::unix::io::AsRawFd;

        let file = fs::File::open(path).ok()?;
        let meta = file.metadata().ok()?;
        let file_len = meta.len();
        if file_len == 0 {
            return Some(Vec::new());
        }
        let dev = meta.dev();
        let mut out = Vec::new();
        let mut offset = 0i64;
        let len_i64 = i64::try_from(file_len).ok()?;
        while offset < len_i64 {
            let mut l2p = libc::log2phys {
                l2p_flags: 0,
                l2p_contigbytes: len_i64 - offset,
                l2p_devoffset: offset,
            };
            let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_LOG2PHYS_EXT, &mut l2p) };
            if rc != 0 || l2p.l2p_contigbytes <= 0 {
                return None;
            }
            let contig = l2p.l2p_contigbytes as u64;
            if l2p.l2p_devoffset >= 0 {
                out.push(super::PhysicalExtent::Range {
                    dev: super::ExtentDevice::OsDev(dev),
                    start: l2p.l2p_devoffset as u64,
                    len: contig,
                });
            }
            offset = offset.saturating_add(l2p.l2p_contigbytes);
        }
        Some(out)
    }
}

// ---------------------------------------------------------------------------
// Windows ReFS backend
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod win {
    use rayon::prelude::*;
    use std::ffi::OsString;
    use std::fs;
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use std::ptr;
    use windows_sys::Win32::Storage::FileSystem::{
        GetVolumeInformationW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    };
    use windows_sys::Win32::System::SystemServices::FILE_SUPPORTS_BLOCK_REFCOUNTING;

    fn to_wide_nul(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    fn trim_nul(buf: &[u16]) -> &[u16] {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        &buf[..len]
    }

    pub fn volume_mount_point(path: &Path) -> Option<PathBuf> {
        let wide = to_wide_nul(path);
        let mut out = vec![0u16; 1024];
        let ok = unsafe { GetVolumePathNameW(wide.as_ptr(), out.as_mut_ptr(), out.len() as u32) };
        if ok == 0 {
            return None;
        }
        let s = OsString::from_wide(trim_nul(&out));
        let p = PathBuf::from(s);
        if p.as_os_str().is_empty() {
            None
        } else {
            Some(p)
        }
    }

    pub fn volume_guid(mount_point: &Path) -> Option<String> {
        let mut s = mount_point.as_os_str().encode_wide().collect::<Vec<u16>>();
        if s.last().copied() != Some(b'\\' as u16) {
            s.push(b'\\' as u16);
        }
        s.push(0);
        let mut out = vec![0u16; 128];
        let ok = unsafe {
            GetVolumeNameForVolumeMountPointW(s.as_ptr(), out.as_mut_ptr(), out.len() as u32)
        };
        if ok == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(trim_nul(&out)))
    }

    pub fn volume_supports_block_cloning(mount_point: &Path) -> bool {
        let mut s = mount_point.as_os_str().encode_wide().collect::<Vec<u16>>();
        if s.last().copied() != Some(b'\\' as u16) {
            s.push(b'\\' as u16);
        }
        s.push(0);
        let mut flags = 0u32;
        let ok = unsafe {
            GetVolumeInformationW(
                s.as_ptr(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut flags,
                ptr::null_mut(),
                0,
            )
        };
        ok != 0 && (flags & FILE_SUPPORTS_BLOCK_REFCOUNTING) != 0
    }

    pub fn is_refs_block_cloning(path: &Path) -> bool {
        volume_mount_point(path).is_some_and(|m| volume_supports_block_cloning(&m))
    }

    pub fn same_refs_volume(a: &Path, b: &Path) -> bool {
        let (Some(ma), Some(mb)) = (volume_mount_point(a), volume_mount_point(b)) else {
            return false;
        };
        if !volume_supports_block_cloning(&ma) {
            return false;
        }
        match (volume_guid(&ma), volume_guid(&mb)) {
            (Some(ga), Some(gb)) => ga == gb,
            _ => false,
        }
    }

    enum EntryKind {
        File,
        SymlinkFile,
        SymlinkDir,
    }

    /// Clone a directory tree in parallel on Windows ReFS using `FSCTL_DUPLICATE_EXTENTS_TO_FILE`
    /// (`reflink_copy::reflink`) with safe per-file copy fallback for tiny/empty edge cases.
    pub fn clone_dir_refs(src: &Path, dst: &Path) -> io::Result<()> {
        fs::create_dir_all(dst)?;

        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut items: Vec<(PathBuf, PathBuf, EntryKind)> = Vec::new();
        let mut stack: Vec<(PathBuf, PathBuf)> = vec![(src.to_path_buf(), dst.to_path_buf())];

        while let Some((cur_src, cur_dst)) = stack.pop() {
            for entry in fs::read_dir(&cur_src)? {
                let entry = entry?;
                let name = entry.file_name();
                let s = entry.path();
                let d = cur_dst.join(name);
                let meta = fs::symlink_metadata(&s)?;
                if meta.file_type().is_symlink() {
                    let is_dir_link = fs::metadata(&s).map(|m| m.is_dir()).unwrap_or(false);
                    items.push((
                        s,
                        d,
                        if is_dir_link {
                            EntryKind::SymlinkDir
                        } else {
                            EntryKind::SymlinkFile
                        },
                    ));
                } else if meta.is_dir() {
                    dirs.push(d.clone());
                    stack.push((s, d));
                } else if meta.is_file() {
                    items.push((s, d, EntryKind::File));
                }
            }
        }

        // Create all destination directories first so parallel file cloning needs no mkdir races.
        for d in dirs {
            fs::create_dir_all(&d)?;
        }

        items.par_iter().try_for_each(|(s, d, kind)| -> io::Result<()> {
            match kind {
                EntryKind::File => {
                    if reflink_copy::reflink(s, d).is_err() {
                        // Clean any partial file and fall back to standard copy for this entry.
                        let _ = fs::remove_file(d);
                        fs::copy(s, d)?;
                    }
                    Ok(())
                }
                EntryKind::SymlinkFile => {
                    let target = fs::read_link(s)?;
                    std::os::windows::fs::symlink_file(target, d)
                }
                EntryKind::SymlinkDir => {
                    let target = fs::read_link(s)?;
                    std::os::windows::fs::symlink_dir(target, d)
                }
            }
        })?;

        Ok(())
    }

    pub fn clear_readonly_recursive(path: &Path) {
        let mut stack = vec![path.to_path_buf()];
        while let Some(cur) = stack.pop() {
            if let Ok(meta) = fs::symlink_metadata(&cur) {
                let mut perms = meta.permissions();
                if perms.readonly() {
                    perms.set_readonly(false);
                    let _ = fs::set_permissions(&cur, perms);
                }
                if meta.is_dir() && !meta.file_type().is_symlink() {
                    if let Ok(rd) = fs::read_dir(&cur) {
                        for entry in rd.flatten() {
                            stack.push(entry.path());
                        }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Public cross-platform dispatch
// ---------------------------------------------------------------------------

pub fn backend_kind(path: &Path) -> BackendKind {
    let probe = nearest_existing_ancestor(path);
    #[cfg(target_os = "linux")]
    {
        if linux::is_btrfs(&probe) {
            return BackendKind::Btrfs;
        }
    }
    #[cfg(target_os = "macos")]
    {
        if macos::is_apfs(&probe) {
            return BackendKind::Apfs;
        }
    }
    #[cfg(windows)]
    {
        if win::is_refs_block_cloning(&probe) {
            return BackendKind::Refs;
        }
    }
    BackendKind::Unsupported
}

#[cfg(target_os = "linux")]
pub fn is_btrfs(path: &Path) -> bool {
    backend_kind(path) == BackendKind::Btrfs
}

pub fn same_cow_volume(a: &Path, b: &Path) -> Option<BackendKind> {
    let pa = nearest_existing_ancestor(a);
    let pb = nearest_existing_ancestor(b);
    #[cfg(target_os = "linux")]
    {
        if linux::same_btrfs_fs(&pa, &pb) {
            return Some(BackendKind::Btrfs);
        }
    }
    #[cfg(target_os = "macos")]
    {
        if macos::same_apfs_volume(&pa, &pb) {
            return Some(BackendKind::Apfs);
        }
    }
    #[cfg(windows)]
    {
        if win::same_refs_volume(&pa, &pb) {
            return Some(BackendKind::Refs);
        }
    }
    None
}

pub fn prepare_seed_dir(path: &Path, kind: BackendKind) -> io::Result<()> {
    match kind {
        #[cfg(target_os = "linux")]
        BackendKind::Btrfs => linux::create_subvolume(path),
        BackendKind::Apfs | BackendKind::Refs => fs::create_dir_all(path),
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported CoW filesystem backend",
        )),
    }
}

#[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
pub fn finalize_seed_dir(path: &Path, kind: BackendKind) -> io::Result<()> {
    match kind {
        #[cfg(target_os = "linux")]
        BackendKind::Btrfs => linux::set_subvolume_read_only(path, true),
        BackendKind::Apfs | BackendKind::Refs => Ok(()),
        _ => Ok(()),
    }
}

pub fn clone_tree_cow(src: &Path, dst: &Path, kind: BackendKind) -> io::Result<()> {
    match kind {
        #[cfg(target_os = "linux")]
        BackendKind::Btrfs => linux::create_snapshot(src, dst),
        #[cfg(target_os = "macos")]
        BackendKind::Apfs => macos::clone_dir_apfs(src, dst),
        #[cfg(windows)]
        BackendKind::Refs => win::clone_dir_refs(src, dst),
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported CoW filesystem backend",
        )),
    }
}

#[cfg(target_os = "linux")]
pub fn stat_dev(path: &Path) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(fs::metadata(path)?.dev())
}

#[cfg(not(target_os = "linux"))]
pub fn stat_dev(_path: &Path) -> io::Result<u64> {
    Ok(0)
}

#[cfg(target_os = "linux")]
pub fn dedupe_file_pair(
    src: &fs::File,
    dst: &Path,
    file_len: u64,
    admit: &dyn Fn(u64) -> bool,
) -> io::Result<u64> {
    linux::dedupe_file_pair(src, dst, file_len, admit)
}

/// Remove a directory or (possibly read-only) Btrfs subvolume unprivileged.
pub fn remove_subvol_or_tree(path: &Path) {
    if !path.exists() && fs::symlink_metadata(path).is_err() {
        return;
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || meta.is_file() {
            let _ = fs::remove_file(path);
            return;
        }
    }
    #[cfg(target_os = "linux")]
    {
        let files_sub = path.join("files");
        if files_sub.is_dir() && linux::is_subvolume(&files_sub) {
            let _ = linux::set_subvolume_read_only(&files_sub, false);
        }
        if linux::is_subvolume(path) {
            let _ = linux::set_subvolume_read_only(path, false);
        }
    }
    if fs::remove_dir_all(path).is_err() {
        #[cfg(windows)]
        {
            win::clear_readonly_recursive(path);
            let _ = fs::remove_dir_all(path);
        }
    }
}

/// Atomically rename `path` to a sibling `.trash-<uuid>` name without recursively deleting it yet.
/// Returns `Some(trashed_path)` when renamed, or `None` if `path` does not exist or rename failed.
pub fn rename_to_trash(path: &Path) -> Option<PathBuf> {
    if !path.exists() {
        return None;
    }
    let name = path.file_name().and_then(|n| n.to_str())?;
    let trashed = path.with_file_name(format!(
        "{name}.trash-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..10]
    ));
    if fs::rename(path, &trashed).is_ok() {
        Some(trashed)
    } else {
        None
    }
}

pub fn discard_atomic(path: &Path) {
    if !path.exists() {
        return;
    }
    if let Some(trashed) = rename_to_trash(path) {
        remove_subvol_or_tree(&trashed);
    } else {
        remove_subvol_or_tree(path);
    }
}

/// Try a single-syscall whole-directory CoW clone (macOS APFS `clonefile(2)`).
/// Returns `Ok(true)` when the whole directory was cloned in-kernel, or `Ok(false)` when the
/// caller should fall back to recursive per-file cloning.
pub fn try_clone_dir_fast(src: &Path, dst: &Path) -> io::Result<bool> {
    #[cfg(target_os = "macos")]
    {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
            if macos::same_apfs_volume(src, parent) && macos::clone_dir_apfs(src, dst).is_ok() {
                return Ok(true);
            }
        }
        Ok(false)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (src, dst);
        Ok(false)
    }
}

/// CoW-clone a single regular file using the fastest native primitive (APFS `clonefile`,
/// Btrfs/XFS `FICLONE`, Windows ReFS `FSCTL_DUPLICATE_EXTENTS_TO_FILE`), falling back to
/// `fs::copy` across volumes or unsupported filesystems.
/// Returns `Ok(true)` if cloned copy-on-write, `Ok(false)` if copied.
pub fn cow_clone_file(src: &Path, dst: &Path) -> io::Result<bool> {
    #[cfg(target_os = "macos")]
    {
        if macos::clone_dir_apfs(src, dst).is_ok() {
            return Ok(true);
        }
        let _ = fs::remove_file(dst);
        fs::copy(src, dst)?;
        Ok(false)
    }
    #[cfg(not(target_os = "macos"))]
    {
        if reflink_copy::reflink(src, dst).is_ok() {
            return Ok(true);
        }
        let _ = fs::remove_file(dst);
        fs::copy(src, dst)?;
        Ok(false)
    }
}

/// Open a regular file for reading without following symlinks.
pub fn open_file_nofollow(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        let meta = fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        File::open(path)
    }
}

/// Create a directory tree with owner-only (`0700`) permissions on Unix, refusing symlink
/// directories and failing if private permissions cannot be applied.
pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing non-directory or symlink path: {}", path.display()),
            ));
        }
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::DirBuilderExt;
        use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

        if fs::symlink_metadata(path).is_err() {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(path)?;
        }
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))?;
        let raw = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let euid = unsafe { libc::geteuid() };
        if st.st_uid != euid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("store directory not owned by current user: {}", path.display()),
            ));
        }
        if (st.st_mode & 0o077) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "refusing non-private store directory (mode {:04o}): {}",
                    st.st_mode & 0o777,
                    path.display()
                ),
            ));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)?;
        let meta = fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing symlink directory: {}", path.display()),
            ));
        }
        Ok(())
    }
}

/// Create (if absent) and validate a direct child private directory strictly relative to an
/// already-validated owner-only `root` directory descriptor (`mkdirat` + `openat(..., O_NOFOLLOW)`
/// + `fstat` mode check, never mutating permissions of existing directories).
pub fn create_private_child_dir(root: &Path, child_name: &str) -> io::Result<()> {
    if child_name.is_empty()
        || child_name.contains('/')
        || child_name.contains('\\')
        || child_name == "."
        || child_name == ".."
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid child directory name: {child_name}"),
        ));
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

        let c_root = CString::new(root.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "root contains NUL byte"))?;
        let c_child = CString::new(child_name.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "child contains NUL byte"))?;
        let root_raw = unsafe {
            libc::open(
                c_root.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if root_raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let root_fd = unsafe { OwnedFd::from_raw_fd(root_raw) };
        let mut root_st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(root_fd.as_raw_fd(), &mut root_st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let euid = unsafe { libc::geteuid() };
        if root_st.st_uid != euid || (root_st.st_mode & 0o077) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing non-private store root: {}", root.display()),
            ));
        }

        let mrc = unsafe { libc::mkdirat(root_fd.as_raw_fd(), c_child.as_ptr(), 0o700) };
        if mrc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(err);
            }
        }
        let child_raw = unsafe {
            libc::openat(
                root_fd.as_raw_fd(),
                c_child.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if child_raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let child_fd = unsafe { OwnedFd::from_raw_fd(child_raw) };
        let mut child_st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(child_fd.as_raw_fd(), &mut child_st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if child_st.st_uid != euid || (child_st.st_mode & 0o077) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "refusing non-private store subdirectory: {}/{}",
                    root.display(),
                    child_name
                ),
            ));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        create_private_dir_all(&root.join(child_name))
    }
}

/// Apply owner-only file permissions on Unix (`0600` or `0700`), rejecting symlinks.
pub fn set_private_file_perms(path: &Path, executable: bool) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing non-regular file: {}", path.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if executable { 0o700 } else { 0o600 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    Ok(())
}

/// Validated handle to a parent directory strictly beneath a trusted `root` directory.
/// On Unix, holds an open `O_DIRECTORY | O_NOFOLLOW` file descriptor so staging, verification,
/// atomic publication (`renameat`), mtime updates, and rollback cleanup (`unlinkat`) operate
/// relative to the open directory handle without ever re-resolving parent path components.
pub struct SafeParentDir {
    #[cfg(unix)]
    dir_fd: std::os::unix::io::OwnedFd,
    #[cfg(not(unix))]
    dir_path: PathBuf,
}

/// Read the process umask safely on Unix (via `/proc/self/status` on Linux to avoid mutating
/// process state; via a mutex-guarded `umask(0o777)` probe elsewhere so no permission bit is
/// ever relaxed during the probe).
#[cfg(unix)]
fn current_process_umask() -> libc::mode_t {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("Umask:") {
                    if let Ok(val) = u32::from_str_radix(rest.trim(), 8) {
                        return (val & 0o777) as libc::mode_t;
                    }
                }
            }
        }
    }
    static UMASK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = UMASK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        let prev = libc::umask(0o777);
        libc::umask(prev);
        prev & 0o777
    }
}

/// A staged, verified temporary file inside a validated `SafeParentDir` (optionally staged inside
/// an existing owner-only `0700` same-filesystem directory such as the build store's `staging/`),
/// keeping its open file descriptor pinned and mode private (`0600`) until `publish()` completes.
/// Dropping an unpublished `StagedFile` removes only its own private temp file (never touching
/// any destination leaf or creating/removing subdirectories in an untrusted parent).
pub struct StagedFile {
    parent: SafeParentDir,
    #[cfg(unix)]
    stage_dir_fd: Option<std::os::unix::io::OwnedFd>,
    tmp_name: String,
    leaf: String,
    #[cfg(unix)]
    file: Option<File>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    final_mode: libc::mode_t,
    published: bool,
}

impl StagedFile {
    #[cfg(unix)]
    fn stage_dir_raw_fd(&self) -> libc::c_int {
        use std::os::unix::io::AsRawFd;
        match &self.stage_dir_fd {
            Some(fd) => fd.as_raw_fd(),
            None => self.parent.dir_fd.as_raw_fd(),
        }
    }

    /// Atomically rename the private (`0600`) staged file into `leaf` while keeping its descriptor
    /// open so the inode stays pinned, verifying `nlink == 1` and `(dev, ino)` both before and
    /// after `renameat`, then applying `final_mode` (already capped at `0644`/`0755` intersected
    /// with `!umask`) via `fchmod` (propagating any `fchmod` error). Returns `Ok(true)` only when
    /// the verified inode is confirmed at `leaf` with the requested permissions applied.
    pub fn publish(mut self) -> io::Result<bool> {
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::fs::MetadataExt;
            use std::os::unix::io::AsRawFd;

            let c_tmp = CString::new(self.tmp_name.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "tmp name contains NUL")
            })?;
            let c_leaf = CString::new(self.leaf.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "leaf contains NUL")
            })?;
            let src_dir_fd = self.stage_dir_raw_fd();

            let Some(f) = self.file.as_ref() else {
                return Ok(false);
            };
            let pre_meta = f.metadata()?;
            if pre_meta.nlink() != 1
                || stat_fd_leaf_identity(src_dir_fd, &self.tmp_name).ok()
                    != Some((self.dev, self.ino))
            {
                return Ok(false);
            }

            let rc = unsafe {
                libc::renameat(
                    src_dir_fd,
                    c_tmp.as_ptr(),
                    self.parent.dir_fd.as_raw_fd(),
                    c_leaf.as_ptr(),
                )
            };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
            // Temp entry is now moved; never unlink `leaf` on drop.
            self.published = true;

            let post_meta = f.metadata()?;
            let ok = post_meta.nlink() == 1
                && self.parent.stat_leaf_identity(&self.leaf).ok() == Some((self.dev, self.ino));
            if ok {
                let frc = unsafe { libc::fchmod(f.as_raw_fd(), self.final_mode) };
                if frc != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(ok)
        }

        #[cfg(not(unix))]
        {
            let tmp_path = self.parent.dir_path.join(&self.tmp_name);
            let dst_path = self.parent.dir_path.join(&self.leaf);
            if fs::rename(&tmp_path, &dst_path).is_err() {
                let _ = fs::remove_file(&dst_path);
                fs::rename(&tmp_path, &dst_path)?;
            }
            self.published = true;
            Ok(true)
        }
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if !self.published {
            #[cfg(unix)]
            {
                // Keep `self.file` open while verifying & unlinking our own temp entry so the
                // inode cannot be recycled during cleanup.
                let src_dir_fd = self.stage_dir_raw_fd();
                unlink_fd_leaf_if_identity(src_dir_fd, &self.tmp_name, self.dev, self.ino);
                self.file = None;
            }
            #[cfg(not(unix))]
            {
                self.parent.unlink_leaf(&self.tmp_name);
            }
        }
    }
}

#[cfg(unix)]
fn stat_fd_leaf_identity(dir_fd: libc::c_int, leaf: &str) -> io::Result<(u64, u64)> {
    use std::ffi::CString;

    let c_leaf = CString::new(leaf.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "leaf contains NUL byte"))?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstatat(dir_fd, c_leaf.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((st.st_dev as u64, st.st_ino as u64))
}

#[cfg(unix)]
fn unlink_fd_leaf_if_identity(
    dir_fd: libc::c_int,
    leaf: &str,
    expected_dev: u64,
    expected_ino: u64,
) {
    use std::ffi::CString;

    if let Ok((dev, ino)) = stat_fd_leaf_identity(dir_fd, leaf) {
        if dev == expected_dev && ino == expected_ino {
            if let Ok(c_leaf) = CString::new(leaf.as_bytes()) {
                unsafe {
                    libc::unlinkat(dir_fd, c_leaf.as_ptr(), 0);
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn fclonefileat(
        srcfd: libc::c_int,
        dst_dirfd: libc::c_int,
        dst: *const libc::c_char,
        flags: libc::c_uint,
    ) -> libc::c_int;
    fn acl_init(count: libc::c_int) -> *mut libc::c_void;
    fn acl_get_fd_np(fd: libc::c_int, acl_type: libc::c_uint) -> *mut libc::c_void;
    fn acl_set_fd_np(
        fd: libc::c_int,
        acl: *mut libc::c_void,
        acl_type: libc::c_uint,
    ) -> libc::c_int;
    fn acl_free(obj: *mut libc::c_void) -> libc::c_int;
}

/// Check that a directory fd is owned by the current effective UID, not group- or world-writable,
/// and (on macOS) has no extended ACL attached, so untrusted users cannot rename/substitute
/// entries or inject inherited write ACLs into files staged inside it.
#[cfg(unix)]
fn is_dir_fd_protected_from_untrusted_writes(fd: libc::c_int) -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return false;
    }
    let euid = unsafe { libc::geteuid() };
    if st.st_uid != euid || (st.st_mode & 0o022) != 0 {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        const ACL_TYPE_EXTENDED: libc::c_uint = 0x0000_0100;
        let acl = unsafe { acl_get_fd_np(fd, ACL_TYPE_EXTENDED) };
        if !acl.is_null() {
            unsafe {
                acl_free(acl);
            }
            return false;
        }
        let err = io::Error::last_os_error().raw_os_error();
        if err != Some(libc::ENOENT)
            && err != Some(libc::ENOTSUP)
            && err != Some(libc::EOPNOTSUPP)
        {
            return false;
        }
    }
    true
}

/// Open an existing trusted `0700` staging directory beneath `store_root` (if present on the
/// exact same device as `target_dir_fd`), verifying owner-only mode and clearing any extended ACL.
#[cfg(unix)]
fn open_same_dev_private_stage_dir(
    store_root: &Path,
    stage_dir: &Path,
    target_dir_fd: libc::c_int,
) -> Option<std::os::unix::io::OwnedFd> {
    use std::ffi::CString;
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

    let mut target_st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(target_dir_fd, &mut target_st) } != 0 {
        return None;
    }
    let (parent, leaf) = SafeParentDir::open_existing(store_root, stage_dir).ok()?;
    let mut parent_st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(parent.dir_fd.as_raw_fd(), &mut parent_st) } != 0 {
        return None;
    }
    let euid = unsafe { libc::geteuid() };
    if parent_st.st_uid != euid || (parent_st.st_mode & 0o077) != 0 {
        return None;
    }
    if !is_dir_fd_protected_from_untrusted_writes(parent.dir_fd.as_raw_fd()) {
        return None;
    }
    let c_leaf = CString::new(leaf.as_bytes()).ok()?;
    let mut raw = unsafe {
        libc::openat(
            parent.dir_fd.as_raw_fd(),
            c_leaf.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw < 0 && io::Error::last_os_error().kind() == io::ErrorKind::NotFound {
        // `parent.dir_fd` is already validated owner-only `0700` with no extended ACL, so
        // creating `staging` via `mkdirat` relative to it cannot race an untrusted user.
        let mrc = unsafe { libc::mkdirat(parent.dir_fd.as_raw_fd(), c_leaf.as_ptr(), 0o700) };
        if mrc == 0 || io::Error::last_os_error().kind() == io::ErrorKind::AlreadyExists {
            raw = unsafe {
                libc::openat(
                    parent.dir_fd.as_raw_fd(),
                    c_leaf.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
        }
    }
    if raw < 0 {
        return None;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return None;
    }
    if st.st_dev != target_st.st_dev || st.st_uid != euid || (st.st_mode & 0o077) != 0 {
        return None;
    }
    if !is_dir_fd_protected_from_untrusted_writes(fd.as_raw_fd()) {
        return None;
    }
    Some(fd)
}

/// Strip inherited ACLs and enforce strictly private owner-only mode (`0700` for staging dirs,
/// `0600` for staged files) on an open Unix descriptor before verification.
/// - On macOS, clears Darwin `ACL_TYPE_EXTENDED` entries via `acl_set_fd_np` (allowing only
///   `ENOTSUP`/`EOPNOTSUPP` on filesystems without ACLs) and applies `fchmod`.
/// - On Linux, `fchmod` to `0600`/`0700` also sets the POSIX `ACL_MASK` to `---`, denying all
///   effective permissions to any inherited named-user/group ACL entries.
#[cfg(unix)]
fn enforce_private_fd(fd: libc::c_int, mode: libc::mode_t) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        const ACL_TYPE_EXTENDED: libc::c_uint = 0x0000_0100;
        let empty = unsafe { acl_init(0) };
        if empty.is_null() {
            return Err(io::Error::last_os_error());
        }
        let rc = unsafe { acl_set_fd_np(fd, empty, ACL_TYPE_EXTENDED) };
        let err = if rc != 0 {
            Some(io::Error::last_os_error())
        } else {
            None
        };
        unsafe {
            acl_free(empty);
        }
        if let Some(e) = err {
            let raw = e.raw_os_error();
            if raw != Some(libc::ENOTSUP) && raw != Some(libc::EOPNOTSUPP) {
                return Err(e);
            }
        }
    }
    if unsafe { libc::fchmod(fd, mode) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl SafeParentDir {
    fn split_relative_under_root<'a>(
        root: &Path,
        dst: &'a Path,
    ) -> io::Result<(Vec<&'a std::ffi::OsStr>, String)> {
        let rel = dst.strip_prefix(root).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "destination {} escapes root {}",
                    dst.display(),
                    root.display()
                ),
            )
        })?;
        let mut comps: Vec<&std::ffi::OsStr> = Vec::new();
        for c in rel.components() {
            match c {
                std::path::Component::Normal(seg) => comps.push(seg),
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("unsafe relative destination path: {}", dst.display()),
                    ));
                }
            }
        }
        if comps.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("destination equals root: {}", dst.display()),
            ));
        }
        let leaf = comps
            .pop()
            .and_then(|s| s.to_str())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "non-UTF-8 leaf file name")
            })?
            .to_string();
        Ok((comps, leaf))
    }

    /// Walk `root` down to `dst.parent()` without creating missing directories, refusing any
    /// symlink component along the way.
    pub fn open_existing(root: &Path, dst: &Path) -> io::Result<(Self, String)> {
        Self::open_internal(root, dst, false)
    }

    /// Walk `root` down to `dst.parent()`, creating missing subdirectories step-by-step via
    /// `mkdirat` (Unix) / `create_dir` (Windows) and refusing any symlink component along the way.
    pub fn open_or_create(root: &Path, dst: &Path) -> io::Result<(Self, String)> {
        Self::open_internal(root, dst, true)
    }

    fn open_internal(root: &Path, dst: &Path, create_missing: bool) -> io::Result<(Self, String)> {
        let (parent_segs, leaf) = Self::split_relative_under_root(root, dst)?;

        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

            let c_root = CString::new(root.as_os_str().as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "root path contains NUL byte")
            })?;
            let raw = unsafe {
                libc::open(
                    c_root.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if raw < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut cur_fd = unsafe { OwnedFd::from_raw_fd(raw) };

            for seg in parent_segs {
                let c_seg = CString::new(seg.as_bytes()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "path segment contains NUL")
                })?;
                let mut next = unsafe {
                    libc::openat(
                        cur_fd.as_raw_fd(),
                        c_seg.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if next < 0 {
                    let err = io::Error::last_os_error();
                    if create_missing && err.kind() == io::ErrorKind::NotFound {
                        let mrc = unsafe { libc::mkdirat(cur_fd.as_raw_fd(), c_seg.as_ptr(), 0o755) };
                        if mrc != 0 {
                            let merr = io::Error::last_os_error();
                            if merr.kind() != io::ErrorKind::AlreadyExists {
                                return Err(merr);
                            }
                        }
                        next = unsafe {
                            libc::openat(
                                cur_fd.as_raw_fd(),
                                c_seg.as_ptr(),
                                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                            )
                        };
                        if next < 0 {
                            return Err(io::Error::last_os_error());
                        }
                    } else {
                        return Err(err);
                    }
                }
                cur_fd = unsafe { OwnedFd::from_raw_fd(next) };
            }
            Ok((Self { dir_fd: cur_fd }, leaf))
        }

        #[cfg(not(unix))]
        {
            let root_meta = fs::symlink_metadata(root)?;
            if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing symlink or non-directory root: {}", root.display()),
                ));
            }
            let mut cur = root.to_path_buf();
            for seg in parent_segs {
                cur.push(seg);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() || !meta.is_dir() {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!("refusing symlink or non-directory component: {}", cur.display()),
                            ));
                        }
                    }
                    Err(e) if create_missing && e.kind() == io::ErrorKind::NotFound => {
                        fs::create_dir(&cur)?;
                        let meta = fs::symlink_metadata(&cur)?;
                        if meta.file_type().is_symlink() || !meta.is_dir() {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!("refusing symlink component after create: {}", cur.display()),
                            ));
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok((Self { dir_path: cur }, leaf))
        }
    }

    fn reject_symlink_or_dir_leaf(&self, leaf: &str) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::io::AsRawFd;

            let c_leaf = CString::new(leaf.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "leaf contains NUL byte")
            })?;
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let rc = unsafe {
                libc::fstatat(
                    self.dir_fd.as_raw_fd(),
                    c_leaf.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if rc == 0 {
                let kind = st.st_mode & libc::S_IFMT;
                if kind == libc::S_IFLNK || kind == libc::S_IFDIR {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("refusing symlink or directory destination: {leaf}"),
                    ));
                }
            } else {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::NotFound {
                    return Err(err);
                }
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let p = self.dir_path.join(leaf);
            if let Ok(meta) = fs::symlink_metadata(&p) {
                if meta.file_type().is_symlink() || meta.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("refusing symlink or directory destination: {}", p.display()),
                    ));
                }
            }
            Ok(())
        }
    }

    /// Open an existing regular leaf file for reading relative to this validated directory handle.
    pub fn open_leaf_readonly(&self, leaf: &str) -> io::Result<File> {
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::io::{AsRawFd, FromRawFd};

            let c_leaf = CString::new(leaf.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "leaf contains NUL byte")
            })?;
            let fd = unsafe {
                libc::openat(
                    self.dir_fd.as_raw_fd(),
                    c_leaf.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let file = unsafe { File::from_raw_fd(fd) };
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not a regular file",
                ));
            }
            Ok(file)
        }
        #[cfg(not(unix))]
        {
            open_file_nofollow(&self.dir_path.join(leaf))
        }
    }

    /// Update mtime of an existing regular leaf file relative to this validated directory handle.
    pub fn touch_leaf_mtime(&self, leaf: &str) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::io::{AsRawFd, FromRawFd};

            let c_leaf = CString::new(leaf.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "leaf contains NUL byte")
            })?;
            let fd = unsafe {
                libc::openat(
                    self.dir_fd.as_raw_fd(),
                    c_leaf.as_ptr(),
                    libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let file = unsafe { File::from_raw_fd(fd) };
            if file.metadata()?.is_file() {
                file.set_modified(SystemTime::now())?;
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let p = self.dir_path.join(leaf);
            let meta = fs::symlink_metadata(&p)?;
            if !meta.file_type().is_symlink() && meta.is_file() {
                let f = fs::OpenOptions::new().write(true).open(&p)?;
                f.set_modified(SystemTime::now())?;
            }
            Ok(())
        }
    }

    #[cfg(not(unix))]
    pub fn unlink_leaf(&self, leaf: &str) {
        let _ = fs::remove_file(self.dir_path.join(leaf));
    }

    #[cfg(unix)]
    fn stat_leaf_identity(&self, leaf: &str) -> io::Result<(u64, u64)> {
        use std::os::unix::io::AsRawFd;
        stat_fd_leaf_identity(self.dir_fd.as_raw_fd(), leaf)
    }

    /// Resolve a safe staging directory fd on Unix: prefer the caller-supplied `0700` store
    /// staging directory when it lives on the same filesystem (`st_dev`), otherwise verify that
    /// `self.dir_fd` itself is protected from untrusted renames and inherited ACLs (failing closed
    /// with `PermissionDenied` if neither is true).
    #[cfg(unix)]
    fn resolve_safe_stage_dir(
        &self,
        private_stage: Option<(&Path, &Path)>,
    ) -> io::Result<Option<std::os::unix::io::OwnedFd>> {
        use std::os::unix::io::AsRawFd;

        if let Some((store_root, stage_dir)) = private_stage {
            if let Some(fd) =
                open_same_dev_private_stage_dir(store_root, stage_dir, self.dir_fd.as_raw_fd())
            {
                return Ok(Some(fd));
            }
        }
        if is_dir_fd_protected_from_untrusted_writes(self.dir_fd.as_raw_fd()) {
            return Ok(None);
        }
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "destination parent is not protected from untrusted renames/ACLs and no same-device private staging dir is available",
        ))
    }

    /// Stage `bytes` into a private (`0600`) temporary file inside a trusted same-filesystem
    /// staging directory (`private_stage`, or `self.dir_fd` when verified protected from untrusted
    /// writes/ACLs), returning a `StagedFile` ready for atomic `publish()`.
    pub fn stage_atomic_bytes(
        self,
        leaf: &str,
        bytes: &[u8],
        private_stage: Option<(&Path, &Path)>,
    ) -> io::Result<StagedFile> {
        use std::io::Write as _;

        self.reject_symlink_or_dir_leaf(leaf)?;
        let tmp_name = format!(
            ".cow-tmp-{}-{}",
            std::process::id(),
            &uuid::Uuid::new_v4().simple().to_string()[..10]
        );

        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::fs::MetadataExt;
            use std::os::unix::io::{AsRawFd, FromRawFd};

            let c_tmp = CString::new(tmp_name.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "tmp name contains NUL")
            })?;
            let stage_dir_fd = self.resolve_safe_stage_dir(private_stage)?;
            let active_dir_fd = match &stage_dir_fd {
                Some(fd) => fd.as_raw_fd(),
                None => self.dir_fd.as_raw_fd(),
            };

            let fd = unsafe {
                libc::openat(
                    active_dir_fd,
                    c_tmp.as_ptr(),
                    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut f = unsafe { File::from_raw_fd(fd) };
            let meta = match f.metadata() {
                Ok(m) if m.is_file() => m,
                Ok(_) => {
                    drop(f);
                    unsafe {
                        libc::unlinkat(active_dir_fd, c_tmp.as_ptr(), 0);
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "staged temp is not a regular file",
                    ));
                }
                Err(e) => {
                    drop(f);
                    unsafe {
                        libc::unlinkat(active_dir_fd, c_tmp.as_ptr(), 0);
                    }
                    return Err(e);
                }
            };
            let (dev, ino) = (meta.dev(), meta.ino());
            if let Err(e) = enforce_private_fd(f.as_raw_fd(), 0o600)
                .and_then(|_| f.write_all(bytes))
                .and_then(|_| f.flush())
            {
                unlink_fd_leaf_if_identity(active_dir_fd, &tmp_name, dev, ino);
                drop(f);
                return Err(e);
            }
            let final_mode = (0o644 as libc::mode_t) & !current_process_umask();
            Ok(StagedFile {
                parent: self,
                stage_dir_fd,
                tmp_name,
                leaf: leaf.to_string(),
                file: Some(f),
                dev,
                ino,
                final_mode,
                published: false,
            })
        }

        #[cfg(not(unix))]
        {
            let _ = private_stage;
            let tmp_path = self.dir_path.join(&tmp_name);
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            if let Err(e) = f.write_all(bytes).and_then(|_| f.flush()) {
                drop(f);
                let _ = fs::remove_file(&tmp_path);
                return Err(e);
            }
            Ok(StagedFile {
                parent: self,
                tmp_name,
                leaf: leaf.to_string(),
                published: false,
            })
        }
    }

    /// Atomically stage and publish `bytes` into `leaf` relative to this validated directory handle.
    pub fn write_atomic_bytes(
        self,
        leaf: &str,
        bytes: &[u8],
        private_stage: Option<(&Path, &Path)>,
    ) -> io::Result<bool> {
        self.stage_atomic_bytes(leaf, bytes, private_stage)?
            .publish()
    }

    /// Stage a CoW-cloned copy of `src_file` into a private (`0600`) temp file inside a trusted
    /// same-filesystem staging directory (`private_stage`, or `self.dir_fd` when verified protected
    /// from untrusted writes/ACLs), verify its exact SHA-256 + byte length directly on the open
    /// staged handle, and return `Ok(Some(StagedFile))` ready for atomic `publish()`.
    pub fn stage_clone_verified(
        self,
        src_path: &Path,
        #[allow(unused_mut)] mut src_file: File,
        leaf: &str,
        expected_sha: &str,
        expected_size: u64,
        executable: bool,
        private_stage: Option<(&Path, &Path)>,
    ) -> io::Result<Option<StagedFile>> {
        use sha2::{Digest, Sha256};
        use std::io::Read as _;
        #[cfg(unix)]
        use std::io::{Seek as _, SeekFrom};

        self.reject_symlink_or_dir_leaf(leaf)?;
        let tmp_name = format!(
            ".cow-restore-{}-{}",
            std::process::id(),
            &uuid::Uuid::new_v4().simple().to_string()[..10]
        );

        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::fs::MetadataExt;
            use std::os::unix::io::{AsRawFd, FromRawFd};

            let _ = src_path;
            let c_tmp = CString::new(tmp_name.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "tmp name contains NUL")
            })?;
            // Require owner-only source blob permissions on Unix so a group/world-writable blob
            // can never be staged or cloned.
            let src_meta = src_file.metadata()?;
            if !src_meta.is_file() || (src_meta.mode() & 0o077) != 0 {
                return Ok(None);
            }
            let base_mode: libc::mode_t = if executable { 0o755 } else { 0o644 };
            let final_mode: libc::mode_t = base_mode & !current_process_umask();

            let stage_dir_fd = self.resolve_safe_stage_dir(private_stage)?;
            let active_dir_fd = match &stage_dir_fd {
                Some(fd) => fd.as_raw_fd(),
                None => self.dir_fd.as_raw_fd(),
            };

            #[allow(unused_mut)]
            let mut staged_file: Option<File> = None;

            #[cfg(target_os = "macos")]
            {
                const CLONE_NOFOLLOW: libc::c_uint = 0x0001;
                const CLONE_NOOWNERCOPY: libc::c_uint = 0x0002;
                let rc = unsafe {
                    fclonefileat(
                        src_file.as_raw_fd(),
                        active_dir_fd,
                        c_tmp.as_ptr(),
                        CLONE_NOFOLLOW | CLONE_NOOWNERCOPY,
                    )
                };
                if rc == 0 {
                    let fd = unsafe {
                        libc::openat(
                            active_dir_fd,
                            c_tmp.as_ptr(),
                            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                        )
                    };
                    if fd >= 0 {
                        let f = unsafe { File::from_raw_fd(fd) };
                        if enforce_private_fd(f.as_raw_fd(), 0o600).is_ok() {
                            staged_file = Some(f);
                        } else {
                            drop(f);
                            unsafe {
                                libc::unlinkat(active_dir_fd, c_tmp.as_ptr(), 0);
                            }
                        }
                    } else {
                        unsafe {
                            libc::unlinkat(active_dir_fd, c_tmp.as_ptr(), 0);
                        }
                    }
                }
            }

            let mut staged = match staged_file {
                Some(f) => f,
                None => {
                    let fd = unsafe {
                        libc::openat(
                            active_dir_fd,
                            c_tmp.as_ptr(),
                            libc::O_RDWR
                                | libc::O_CREAT
                                | libc::O_EXCL
                                | libc::O_NOFOLLOW
                                | libc::O_CLOEXEC,
                            0o600 as libc::c_uint,
                        )
                    };
                    if fd < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    let mut f = unsafe { File::from_raw_fd(fd) };
                    if let Err(e) = enforce_private_fd(f.as_raw_fd(), 0o600) {
                        drop(f);
                        unsafe {
                            libc::unlinkat(active_dir_fd, c_tmp.as_ptr(), 0);
                        }
                        return Err(e);
                    }
                    #[allow(unused_mut)]
                    let mut cloned = false;
                    #[cfg(target_os = "linux")]
                    {
                        const FICLONE: libc::c_ulong = 0x4004_9409;
                        let rc = unsafe {
                            libc::ioctl(f.as_raw_fd(), FICLONE as _, src_file.as_raw_fd())
                        };
                        if rc == 0 {
                            cloned = true;
                        }
                    }
                    if !cloned {
                        if let Err(e) = src_file
                            .seek(SeekFrom::Start(0))
                            .and_then(|_| io::copy(&mut src_file, &mut f).map(|_| ()))
                        {
                            drop(f);
                            unsafe {
                                libc::unlinkat(active_dir_fd, c_tmp.as_ptr(), 0);
                            }
                            return Err(e);
                        }
                    }
                    if let Err(e) = f.seek(SeekFrom::Start(0)) {
                        drop(f);
                        unsafe {
                            libc::unlinkat(active_dir_fd, c_tmp.as_ptr(), 0);
                        }
                        return Err(e);
                    }
                    f
                }
            };

            let staged_meta = match staged.metadata() {
                Ok(m) if m.is_file() && (m.mode() & 0o077) == 0 => m,
                Ok(_) => {
                    drop(staged);
                    unsafe {
                        libc::unlinkat(active_dir_fd, c_tmp.as_ptr(), 0);
                    }
                    return Ok(None);
                }
                Err(e) => {
                    drop(staged);
                    unsafe {
                        libc::unlinkat(active_dir_fd, c_tmp.as_ptr(), 0);
                    }
                    return Err(e);
                }
            };
            let (expected_dev, expected_ino) = (staged_meta.dev(), staged_meta.ino());

            // Verify SHA-256 and exact length directly on the open 0o600 staged handle.
            let mut hasher = Sha256::new();
            let mut total = 0u64;
            let mut buf = [0u8; 64 * 1024];
            loop {
                match staged.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        hasher.update(&buf[..n]);
                        total += n as u64;
                    }
                    Err(e) => {
                        unlink_fd_leaf_if_identity(
                            active_dir_fd,
                            &tmp_name,
                            expected_dev,
                            expected_ino,
                        );
                        drop(staged);
                        return Err(e);
                    }
                }
            }
            let digest = hasher.finalize();
            let mut actual_sha = String::with_capacity(64);
            for b in digest {
                use std::fmt::Write as _;
                let _ = write!(&mut actual_sha, "{b:02x}");
            }
            if total != expected_size || actual_sha != expected_sha {
                unlink_fd_leaf_if_identity(
                    active_dir_fd,
                    &tmp_name,
                    expected_dev,
                    expected_ino,
                );
                drop(staged);
                return Ok(None);
            }

            Ok(Some(StagedFile {
                parent: self,
                stage_dir_fd,
                tmp_name,
                leaf: leaf.to_string(),
                file: Some(staged),
                dev: expected_dev,
                ino: expected_ino,
                final_mode,
                published: false,
            }))
        }

        #[cfg(not(unix))]
        {
            let _ = (src_file, executable, private_stage);
            let tmp_path = self.dir_path.join(&tmp_name);
            if cow_clone_file(src_path, &tmp_path).is_err() {
                let _ = fs::remove_file(&tmp_path);
                return Ok(None);
            }
            let mut staged = match open_file_nofollow(&tmp_path) {
                Ok(f) => f,
                Err(_) => {
                    let _ = fs::remove_file(&tmp_path);
                    return Ok(None);
                }
            };
            let mut hasher = Sha256::new();
            let mut total = 0u64;
            let mut buf = [0u8; 64 * 1024];
            loop {
                match staged.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        hasher.update(&buf[..n]);
                        total += n as u64;
                    }
                    Err(_) => {
                        drop(staged);
                        let _ = fs::remove_file(&tmp_path);
                        return Ok(None);
                    }
                }
            }
            drop(staged);
            let digest = hasher.finalize();
            let mut actual_sha = String::with_capacity(64);
            for b in digest {
                use std::fmt::Write as _;
                let _ = write!(&mut actual_sha, "{b:02x}");
            }
            if total != expected_size || actual_sha != expected_sha {
                let _ = fs::remove_file(&tmp_path);
                return Ok(None);
            }
            Ok(Some(StagedFile {
                parent: self,
                tmp_name,
                leaf: leaf.to_string(),
                published: false,
            }))
        }
    }
}

/// Device/filesystem key for physical extent deduplication.
/// On Linux Btrfs, every subvolume receives its own anonymous `st_dev`, so physical extents
/// shared across subvolume snapshots must be bucketed by the 16-byte Btrfs filesystem UUID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub enum ExtentDevice {
    OsDev(u64),
    BtrfsUuid([u8; 16]),
}

/// Physical extent record returned by OS extent-mapping queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub enum PhysicalExtent {
    /// Uncompressed physical extent `[start, start + len)` on `dev` (safe for interval union).
    Range {
        dev: ExtentDevice,
        start: u64,
        len: u64,
    },
    /// Compressed/encoded extent (e.g. Linux Btrfs `FIEMAP_EXTENT_ENCODED`) where `phys` is the
    /// physical disk offset and `len` is the uncompressed logical length; must be deduplicated by
    /// `(dev, phys)` identity rather than interval-merged with neighbors.
    Encoded {
        dev: ExtentDevice,
        phys: u64,
        len: u64,
    },
    /// Inode-private inline or delayed-allocation extent keyed by `(dev, ino, logical)` so
    /// hardlinks to the same inode are deduplicated while distinct inodes are never merged.
    Private {
        dev: u64,
        ino: u64,
        logical: u64,
        len: u64,
    },
}

/// Scan-scoped cache mapping Linux anonymous `st_dev` values to their 16-byte Btrfs filesystem
/// UUID so `BTRFS_IOC_FS_INFO` runs once per subvolume per scan without retaining stale global
/// state or caching transient failures.
#[derive(Default)]
pub struct ExtentDeviceCache {
    #[cfg(target_os = "linux")]
    btrfs_uuids: std::sync::RwLock<std::collections::HashMap<u64, [u8; 16]>>,
}

/// Return physical extents when supported by the OS/filesystem (Linux `FIEMAP`, macOS
/// `F_LOG2PHYS_EXT`), optionally using a scan-scoped `ExtentDeviceCache`.
pub fn file_physical_extents_cached(
    path: &Path,
    cache: Option<&ExtentDeviceCache>,
) -> Option<Vec<PhysicalExtent>> {
    #[cfg(target_os = "linux")]
    {
        linux::file_physical_extents(path, cache)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = cache;
        macos::file_physical_extents(path)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (path, cache);
        None
    }
}

/// Return physical extents when supported by the OS/filesystem (Linux `FIEMAP`, macOS
/// `F_LOG2PHYS_EXT`).
#[allow(dead_code)]
pub fn file_physical_extents(path: &Path) -> Option<Vec<PhysicalExtent>> {
    file_physical_extents_cached(path, None)
}
