//! Git index patching and parallel restatting using Gitoxide (`gix-index`).

use gix_index::entry::{Flags, Mode, Stat};
use gix_index::write::Options as WriteOptions;
use rayon::prelude::*;
use std::fs::{self, File};
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};

fn gix_path_to_pathbuf(rel: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(OsStr::from_bytes(rel)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(rel).ok().map(PathBuf::from)
    }
}

fn load_clean_index(src: &Path) -> Option<gix_index::File> {
    let index = gix_index::File::at(
        src,
        gix_index::hash::Kind::Sha1,
        false,
        gix_index::decode::Options::default(),
    )
    .ok()?;
    if index.link().is_some() || index.fs_monitor().is_some() || index.untracked().is_some() {
        return None;
    }
    for entry in index.entries() {
        if entry.stage() != gix_index::entry::Stage::Unconflicted {
            return None;
        }
        if entry.flags.contains(Flags::ASSUME_VALID) || entry.flags.contains(Flags::SKIP_WORKTREE) {
            return None;
        }
    }
    Some(index)
}

fn write_index_atomic(index: &gix_index::File, dst: &Path) -> io::Result<bool> {
    let tmp = dst.with_file_name(format!(
        "index.cow-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..10]
    ));
    {
        let file = File::create(&tmp)?;
        let mut writer = BufWriter::new(file);
        let opts = WriteOptions {
            extensions: gix_index::write::Extensions::None,
            skip_hash: false,
        };
        if index.write_to(&mut writer, opts).is_err() {
            let _ = fs::remove_file(&tmp);
            return Ok(false);
        }
    }
    fs::rename(&tmp, dst)?;
    Ok(true)
}

/// Linux Btrfs fast path: load a cached Git index via `gix-index`, patch only `stat.dev`
/// to `new_dev` (zero per-file `lstat`), and write atomically to `dst`.
pub fn patch_index_dev_to_file(src: &Path, dst: &Path, new_dev: u64) -> io::Result<bool> {
    let Some(mut index) = load_clean_index(src) else {
        return Ok(false);
    };
    let dev32 = (new_dev & 0xFFFF_FFFF) as u32;
    for entry in index.entries_mut() {
        if entry.mode != Mode::COMMIT {
            entry.stat.dev = dev32;
        }
    }
    write_index_atomic(&index, dst)
}

/// macOS APFS and Windows ReFS path: load a cached Git index via `gix-index`, restat every
/// non-gitlink entry in `worktree_root` in parallel via `rayon` + `gix_index::fs::Metadata`
/// (populating exact POSIX `ctime`/`mtime`/`dev`/`ino`/`uid`/`gid`/`size` on macOS and
/// Windows `ctime`/`mtime`/`size` with zeroed `dev`/`ino`/`uid`/`gid`), and write atomically
/// to `dst`.
pub fn restat_index_to_file(src: &Path, worktree_root: &Path, dst: &Path) -> io::Result<bool> {
    let Some(mut index) = load_clean_index(src) else {
        return Ok(false);
    };

    let new_stats: Vec<Option<Stat>> = {
        let backing = index.path_backing();
        index
            .entries()
            .par_iter()
            .map(|entry| {
                if entry.mode == Mode::COMMIT {
                    return Some(entry.stat);
                }
                let rel = entry.path_in(backing);
                let rel_path = gix_path_to_pathbuf(rel.as_ref())?;
                let full = worktree_root.join(rel_path);
                let meta = gix_index::fs::Metadata::from_path_no_follow(&full).ok()?;
                #[cfg_attr(not(windows), allow(unused_mut))]
                let mut st = Stat::from_fs(&meta).ok()?;
                #[cfg(windows)]
                if entry.mode == Mode::SYMLINK && meta.is_symlink() {
                    if let Ok(target) = fs::read_link(&full) {
                        st.size = target.to_string_lossy().len() as u32;
                    }
                }
                Some(st)
            })
            .collect()
    };

    if new_stats.iter().any(Option::is_none) {
        return Ok(false);
    }

    for (entry, st) in index.entries_mut().iter_mut().zip(new_stats) {
        entry.stat = st.unwrap();
    }

    write_index_atomic(&index, dst)
}

/// Validate that `src` can be parsed cleanly by `gix-index` with no unsafe extensions or flags.
pub fn validate_index(src: &Path) -> bool {
    load_clean_index(src).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn restat_index_matches_copied_tree_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let copy = tmp.path().join("copy");
        fs::create_dir_all(&repo).unwrap();
        let run = |dir: &Path, args: &[&str]| {
            let out = Command::new(crate::platform::real_git_bin())
                .current_dir(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        run(&repo, &["init", "-b", "main"]);
        run(&repo, &["config", "user.name", "Test"]);
        run(&repo, &["config", "user.email", "test@example.com"]);
        fs::write(repo.join("a.txt"), "hello world\n").unwrap();
        fs::write(repo.join("empty.txt"), "").unwrap();
        fs::create_dir_all(repo.join("sub")).unwrap();
        fs::write(repo.join("sub").join("b.txt"), "nested\n").unwrap();
        run(&repo, &["add", "-A"]);
        run(&repo, &["commit", "-m", "init"]);

        // Copy working files into a brand-new directory (new inodes & ctimes!)
        fs::create_dir_all(copy.join("sub")).unwrap();
        fs::copy(repo.join("a.txt"), copy.join("a.txt")).unwrap();
        fs::copy(repo.join("empty.txt"), copy.join("empty.txt")).unwrap();
        fs::copy(repo.join("sub").join("b.txt"), copy.join("sub").join("b.txt")).unwrap();

        let restatted = tmp.path().join("restatted.index");
        let ok = restat_index_to_file(&repo.join(".git").join("index"), &copy, &restatted).unwrap();
        assert!(ok, "restat_index_to_file should succeed");
        assert!(validate_index(&restatted));

        // Verify git diff-files against the restatted index sees ZERO dirty/stat-mismatched files!
        let out = Command::new(crate::platform::real_git_bin())
            .current_dir(&repo)
            .args([
                &format!("--work-tree={}", copy.to_string_lossy()),
                "diff-files",
            ])
            .env("GIT_INDEX_FILE", &restatted)
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    }
}
