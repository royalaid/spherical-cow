use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_cow-wt")
}

fn git_bin() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        for p in ["/opt/homebrew/bin/git", "/usr/local/bin/git", "/usr/bin/git"] {
            if Path::new(p).exists() {
                return p;
            }
        }
        "git"
    }
    #[cfg(target_os = "linux")]
    {
        if Path::new("/usr/bin/git").exists() {
            "/usr/bin/git"
        } else {
            "git"
        }
    }
    #[cfg(windows)]
    {
        "git"
    }
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new(git_bin());
    cmd.current_dir(cwd).args(args).env("GIT_COW_WORKTREE", "0");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn make_cow_tempdir() -> Option<(tempfile::TempDir, &'static str)> {
    #[cfg(target_os = "linux")]
    {
        let home = std::env::var("HOME").ok()?;
        let base = PathBuf::from(home).join(".cache").join("cow-wt-tests");
        fs::create_dir_all(&base).ok()?;
        let out = Command::new("stat")
            .args(["-f", "-c", "%T", &base.to_string_lossy()])
            .output()
            .ok()?;
        if String::from_utf8_lossy(&out.stdout).trim() != "btrfs" {
            return None;
        }
        let td = tempfile::Builder::new().prefix("run-").tempdir_in(&base).ok()?;
        Some((td, "btrfs"))
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").ok()?;
        let base = PathBuf::from(home).join(".cache").join("cow-wt-tests");
        fs::create_dir_all(&base).ok()?;
        let status = Command::new(bin())
            .args(["status", "--target-dir"])
            .arg(&base)
            .env("GIT_COW_CACHE_DIR", &base)
            .output()
            .ok()?;
        let json: serde_json::Value = serde_json::from_slice(&status.stdout).ok()?;
        if json["backend"] != "apfs" {
            return None;
        }
        let td = tempfile::Builder::new().prefix("run-").tempdir_in(&base).ok()?;
        Some((td, "apfs"))
    }
    #[cfg(windows)]
    {
        let home = std::env::var("USERPROFILE").ok()?;
        let t3_wt = PathBuf::from(home).join(".t3").join("worktrees");
        if !t3_wt.exists() {
            return None;
        }
        let base = t3_wt.join(".cow-wt-tests");
        fs::create_dir_all(&base).ok()?;
        let status = Command::new(bin())
            .args(["status", "--target-dir"])
            .arg(&base)
            .env("GIT_COW_CACHE_DIR", &base)
            .output()
            .ok()?;
        let json: serde_json::Value = serde_json::from_slice(&status.stdout).ok()?;
        if json["backend"] != "refs" {
            let _ = fs::remove_dir(&base);
            return None;
        }
        let td = tempfile::Builder::new().prefix("run-").tempdir_in(&base).ok()?;
        Some((td, "refs"))
    }
}

fn init_sample_repo(dir: &Path, name: &str) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-b", "main"]);
    git(dir, &["config", "user.name", "Test"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    let payload = format!("cow-wt-payload-{name}-").repeat(8192);
    for idx in 0..8 {
        let p = dir.join(format!("d{}", idx % 2)).join(format!("f{idx}.dat"));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, format!("{payload}\nidx={idx}\n")).unwrap();
    }
    // Include an empty file and a tiny file to exercise ReFS/APFS edge cases.
    fs::write(dir.join("empty.txt"), "").unwrap();
    fs::write(dir.join("tiny.txt"), "hi\n").unwrap();

    let script = dir.join("run.sh");
    fs::write(&script, "#!/bin/sh\necho ok\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-m", "initial"]);
}

fn cleanup_cache(cache_dir: &Path) {
    let _ = Command::new(bin())
        .args(["prune", "--all"])
        .env("GIT_COW_CACHE_DIR", cache_dir)
        .status();
}

#[test]
fn cow_exact_hit_delta_hit_t3_layout_and_copy_ignored() {
    let Some((tmp, backend)) = make_cow_tempdir() else {
        eprintln!("skipping CoW integration test (no supported CoW filesystem detected)");
        return;
    };
    let root = tmp.path();
    let cache = root.join("cache");
    let meta = root.join("meta");
    let sub_repo = meta.join("repos").join("child-a");
    init_sample_repo(&meta, "meta");
    fs::write(meta.join(".gitignore"), "/repos/\n/node_modules/\n").unwrap();
    git(&meta, &["add", ".gitignore"]);
    git(&meta, &["commit", "-m", "ignore repos and node_modules"]);
    init_sample_repo(&sub_repo, "child-a");

    let nm = meta.join("node_modules").join("pkg");
    fs::create_dir_all(&nm).unwrap();
    fs::write(nm.join("bundle.js"), "x".repeat(256 * 1024)).unwrap();

    // 1. Warm both repos (populates ready pool slots on APFS and ReFS).
    let warm = Command::new(bin())
        .args(["warm", "--force"])
        .arg(&meta)
        .arg(&sub_repo)
        .env("GIT_COW_CACHE_DIR", &cache)
        .env("GIT_COW_MIN_FILES", "5")
        .env("GIT_COW_POOL_SIZE", "2")
        .output()
        .unwrap();
    assert!(
        warm.status.success(),
        "warm failed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );
    let warm_json: serde_json::Value = serde_json::from_slice(&warm.stdout).unwrap();
    assert_eq!(warm_json[0]["status"], "built");
    assert_eq!(warm_json[0]["backend"], backend);
    assert_eq!(warm_json[1]["status"], "built");
    if backend == "apfs" || backend == "refs" {
        assert_eq!(warm_json[0]["pool_ready"], 2);
        assert_eq!(warm_json[1]["pool_ready"], 2);
    }

    // 2. Test T3 worktreeLayout.create (multi-repo + pre-created empty T3_WORKTREE_ROOT).
    let t3_wt = root.join("t3-thread-1");
    fs::create_dir_all(&t3_wt).unwrap();
    let t3_create = Command::new(bin())
        .args(["t3-create", "--copy-ignored"])
        .env("GIT_COW_CACHE_DIR", &cache)
        .env("GIT_COW_MIN_FILES", "5")
        .env("GIT_COW_POOL_SIZE", "2")
        .env("T3_PROJECT_ROOT", &meta)
        .env("T3_WORKTREE_ROOT", &t3_wt)
        .env("T3_WORKTREE_PROJECT_PATH", &t3_wt)
        .env("T3_WORKTREE_BRANCH", "t3/test-branch")
        .env("T3_WORKTREE_BASE", "main")
        .env("T3_WORKTREE_REPOSITORIES", &sub_repo)
        .output()
        .unwrap();
    assert!(
        t3_create.status.success(),
        "t3-create failed: {}",
        String::from_utf8_lossy(&t3_create.stderr)
    );

    assert_eq!(git(&t3_wt, &["branch", "--show-current"]).trim(), "t3/test-branch");
    assert_eq!(git(&t3_wt, &["status", "--porcelain"]), "");
    assert_eq!(git(&t3_wt, &["diff-files"]), "");
    let nested_wt = t3_wt.join("repos").join("child-a");
    assert_eq!(
        git(&nested_wt, &["branch", "--show-current"]).trim(),
        "t3/test-branch"
    );
    assert_eq!(git(&nested_wt, &["status", "--porcelain"]), "");
    assert!(t3_wt.join("node_modules").join("pkg").join("bundle.js").is_file());

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            fs::metadata(&t3_wt).unwrap().ino(),
            256,
            "root worktree must be a Btrfs subvolume"
        );
        assert_eq!(
            fs::metadata(&nested_wt).unwrap().ino(),
            256,
            "nested worktree inside a Btrfs subvolume must also be a Btrfs subvolume"
        );
        for sample in [t3_wt.join("d0/f0.dat"), nested_wt.join("d0/f0.dat")] {
            let du = Command::new("btrfs")
                .args(["filesystem", "du", "-s", "--raw"])
                .arg(&sample)
                .output()
                .unwrap();
            assert!(du.status.success());
            let du_line = String::from_utf8_lossy(&du.stdout)
                .lines()
                .nth(1)
                .unwrap()
                .to_string();
            let cols: Vec<&str> = du_line.split_whitespace().collect();
            assert_eq!(
                cols[1],
                "0",
                "expected 0 exclusive bytes for {}: {du_line}",
                sample.display()
            );
        }

        // Verify `cow-wt du` deduplicates extents across distinct Btrfs subvolumes (same FS UUID,
        // different anonymous st_dev per subvolume).
        let cow_du_out = Command::new(bin())
            .args(["du"])
            .arg(&t3_wt)
            .arg(&cache)
            .output()
            .unwrap();
        assert!(
            cow_du_out.status.success(),
            "cow-wt du failed: {}",
            String::from_utf8_lossy(&cow_du_out.stderr)
        );
        let du_json: serde_json::Value = serde_json::from_slice(&cow_du_out.stdout).unwrap();
        assert_eq!(du_json["extent_accounting"], "fiemap");
        let savings_pct = du_json["savings_pct"].as_f64().unwrap_or(0.0);
        assert!(
            savings_pct > 25.0,
            "expected cross-subvolume Btrfs CoW savings > 25%, got {du_json}"
        );

        // Verify `cache_root_for_target` resolves the same default cache root inside a child
        // Btrfs subvolume (never treating the subvolume as a separate filesystem mount).
        let st_parent = Command::new(bin())
            .args(["status", "--target-dir"])
            .arg(root)
            .env_remove("GIT_COW_CACHE_DIR")
            .output()
            .unwrap();
        let st_nested = Command::new(bin())
            .args(["status", "--target-dir"])
            .arg(&nested_wt)
            .env_remove("GIT_COW_CACHE_DIR")
            .output()
            .unwrap();
        assert!(st_parent.status.success() && st_nested.status.success());
        let jp: serde_json::Value = serde_json::from_slice(&st_parent.stdout).unwrap();
        let jn: serde_json::Value = serde_json::from_slice(&st_nested.stdout).unwrap();
        assert_eq!(
            jp["cache_dir"], jn["cache_dir"],
            "nested Btrfs subvolume must share the parent filesystem cache_dir"
        );

        // Verify `status --target-dir <fifo>` on Btrfs does not block waiting for a FIFO writer.
        let fifo = root.join("probe.fifo");
        let mkfifo = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(mkfifo.success());
        let st_fifo = Command::new(bin())
            .args(["status", "--target-dir"])
            .arg(&fifo)
            .env_remove("GIT_COW_CACHE_DIR")
            .output()
            .unwrap();
        assert!(st_fifo.status.success());
        let _ = fs::remove_file(&fifo);
    }

    // 3. Test T3 worktreeLayout.remove + idempotent re-creation when branch already exists.
    let t3_rm = Command::new(bin())
        .args(["t3-remove"])
        .env("GIT_COW_CACHE_DIR", &cache)
        .env("T3_PROJECT_ROOT", &meta)
        .env("T3_WORKTREE_ROOT", &t3_wt)
        .env("T3_WORKTREE_PROJECT_PATH", &t3_wt)
        .env("T3_WORKTREE_BRANCH", "t3/test-branch")
        .env("T3_WORKTREE_REPOSITORIES", &sub_repo)
        .output()
        .unwrap();
    assert!(t3_rm.status.success());
    assert!(!t3_wt.exists());

    fs::create_dir_all(&t3_wt).unwrap();
    let t3_recreate = Command::new(bin())
        .args(["t3-create"])
        .env("GIT_COW_CACHE_DIR", &cache)
        .env("GIT_COW_MIN_FILES", "5")
        .env("GIT_COW_POOL_SIZE", "2")
        .env("T3_PROJECT_ROOT", &meta)
        .env("T3_WORKTREE_ROOT", &t3_wt)
        .env("T3_WORKTREE_PROJECT_PATH", &t3_wt)
        .env("T3_WORKTREE_BRANCH", "t3/test-branch")
        .env("T3_WORKTREE_BASE", "main")
        .env("T3_WORKTREE_REPOSITORIES", &sub_repo)
        .output()
        .unwrap();
    assert!(
        t3_recreate.status.success(),
        "idempotent t3-create failed: {}",
        String::from_utf8_lossy(&t3_recreate.stderr)
    );
    assert_eq!(git(&t3_wt, &["branch", "--show-current"]).trim(), "t3/test-branch");
    let _ = Command::new(bin())
        .args(["t3-remove"])
        .env("T3_PROJECT_ROOT", &meta)
        .env("T3_WORKTREE_ROOT", &t3_wt)
        .env("T3_WORKTREE_PROJECT_PATH", &t3_wt)
        .env("T3_WORKTREE_REPOSITORIES", &sub_repo)
        .status();

    // 4. Test delta hit via `cow-wt add` after committing a change.
    fs::write(meta.join("d0").join("f0.dat"), "delta v2\n").unwrap();
    fs::write(meta.join("added.txt"), "brand new\n").unwrap();
    git(&meta, &["add", "-A"]);
    git(&meta, &["commit", "-m", "delta commit"]);

    // Wait briefly if a background refill from step 3 is finishing, then run add.
    let wt_delta = root.join("wt-delta");
    let add_delta = Command::new(bin())
        .args(["add", "-b", "feat/delta", "--ref", "HEAD"])
        .arg(&meta)
        .arg(&wt_delta)
        .env("GIT_COW_CACHE_DIR", &cache)
        .env("GIT_COW_MIN_FILES", "5")
        .env("GIT_COW_POOL_SIZE", "0")
        .output()
        .unwrap();
    assert!(
        add_delta.status.success(),
        "{}",
        String::from_utf8_lossy(&add_delta.stderr)
    );
    let delta_json: serde_json::Value = serde_json::from_slice(&add_delta.stdout).unwrap();
    let mode_str = delta_json["mode"].as_str().unwrap_or("");
    assert!(
        matches!(mode_str, "delta_hit" | "pool_delta_hit" | "clone_delta_hit"),
        "unexpected delta mode: {delta_json}"
    );
    assert_eq!(delta_json["delta_files"], 2);
    assert_eq!(
        fs::read_to_string(wt_delta.join("d0").join("f0.dat")).unwrap(),
        "delta v2\n"
    );
    assert_eq!(
        fs::read_to_string(wt_delta.join("added.txt")).unwrap(),
        "brand new\n"
    );
    assert_eq!(git(&wt_delta, &["status", "--porcelain"]), "");
    git(
        &meta,
        &[
            "worktree",
            "remove",
            "--force",
            &wt_delta.to_string_lossy(),
        ],
    );

    // 5. Linux Btrfs kernel FIDEDUPERANGE check.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let d1 = root.join("dup1");
        let d2 = root.join("dup2");
        fs::create_dir_all(&d1).unwrap();
        fs::create_dir_all(&d2).unwrap();
        let big = "dedupe-block-content-1234567890-".repeat(8192);
        let f1 = d1.join("a.bin");
        let f2 = d2.join("a.bin");
        fs::write(&f1, &big).unwrap();
        fs::write(&f2, &big).unwrap();
        let ino_before = fs::metadata(&f2).unwrap().ino();
        let mtime_before = fs::metadata(&f2).unwrap().mtime_nsec();

        let ded = Command::new(bin())
            .args(["dedupe", "--min-size", "16384"])
            .arg(&d1)
            .arg(&d2)
            .output()
            .unwrap();
        assert!(
            ded.status.success(),
            "dedupe failed: {}",
            String::from_utf8_lossy(&ded.stderr)
        );
        let ded_json: serde_json::Value = serde_json::from_slice(&ded.stdout).unwrap();
        assert_eq!(ded_json["files_deduped"], 1);
        assert_eq!(fs::metadata(&f2).unwrap().ino(), ino_before);
        assert_eq!(fs::metadata(&f2).unwrap().mtime_nsec(), mtime_before);

        // A second run sees the shared storage and has nothing left to read. A new copy joins the
        // storage most files use, even though its path sorts first.
        let f0 = root.join("dup0");
        fs::create_dir_all(&f0).unwrap();
        for want in [0, 1] {
            let again = Command::new(bin())
                .arg("dedupe")
                .args([&f0, &d1, &d2])
                .output()
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&again.stdout).unwrap();
            assert_eq!(json["files_already_shared"], 1, "{json}");
            assert_eq!(json["files_deduped"], want, "{json}");
            assert_eq!(json["errors"], 0, "{json}");
            fs::write(f0.join("a.bin"), &big).unwrap();
        }

        let du2 = Command::new("btrfs")
            .args(["filesystem", "du", "-s", "--raw"])
            .arg(&f1)
            .arg(&f2)
            .output()
            .unwrap();
        let out_str = String::from_utf8_lossy(&du2.stdout);
        for line in out_str.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            assert_eq!(
                cols[1], "0",
                "expected 0 exclusive after FIDEDUPERANGE: {out_str}"
            );
        }
    }

    cleanup_cache(&cache);
}

/// Cargo trusts modification times for local crates, so a copied `target` can run a binary built
/// from another checkout's sources and report it as fresh.
#[test]
fn copy_ignored_does_not_hand_cargo_a_stale_binary() {
    let td = tempfile::tempdir().unwrap();
    let cargo_build = |dir: &Path| {
        let out = Command::new(env!("CARGO"))
            .args(["build", "--offline"])
            .current_dir(dir)
            .env_remove("RUSTC_WRAPPER")
            .env_remove("CARGO_TARGET_DIR")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    };
    let write_crate = |dir: &Path, word: &str| {
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(dir.join("src/main.rs"), format!("fn main() {{ println!(\"{word}\"); }}\n")).unwrap();
    };
    let src = td.path().join("src-checkout");
    let dst = td.path().join("new-worktree");
    // The new worktree's sources are older than the build, as they are when they come from a seed.
    write_crate(&dst, "SOURCE-B");
    write_crate(&src, "SOURCE-A");
    fs::create_dir_all(src.join("node_modules")).unwrap();
    fs::write(src.join("node_modules/pkg.js"), "x").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    cargo_build(&src);

    let copy = Command::new(bin()).arg("copy-ignored").arg(&src).arg(&dst).output().unwrap();
    assert!(copy.status.success(), "{}", String::from_utf8_lossy(&copy.stderr));
    assert!(dst.join("node_modules/pkg.js").is_file());
    assert!(!dst.join("target").exists(), "target must not be copied by default");

    cargo_build(&dst);
    let exe = dst.join("target/debug").join(format!("demo{}", std::env::consts::EXE_SUFFIX));
    let out = Command::new(exe).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "SOURCE-B");
}

/// `git check-attr --stdin` answers while it reads. With enough paths and attributes both pipes
/// fill up, so `warm` must read the output while it is still sending the input.
#[test]
fn warm_does_not_hang_on_many_attributed_files() {
    let Some((tmp, _)) = make_cow_tempdir() else {
        eprintln!("skipping warm hang test (no supported CoW filesystem detected)");
        return;
    };
    let repo = tmp.path().join("repo");
    let cache = tmp.path().join("cache");
    init_sample_repo(&repo, "attrs");
    fs::write(repo.join(".gitattributes"), "* one two three four five=six\n").unwrap();
    let dir = repo.join("a-fairly-long-directory-name-to-fill-the-pipe-sooner");
    fs::create_dir_all(&dir).unwrap();
    for i in 0..3000 {
        fs::write(dir.join(format!("a-fairly-long-file-name-{i:05}.txt")), "").unwrap();
    }
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "many attributed files"]);

    let mut warm = Command::new(bin())
        .args(["warm", "--force"])
        .arg(&repo)
        .env("GIT_COW_CACHE_DIR", &cache)
        .env("GIT_COW_POOL_SIZE", "0")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(status) = warm.try_wait().unwrap() {
            break status;
        }
        if start.elapsed().as_secs() > 60 {
            let _ = warm.kill();
            let _ = warm.wait();
            panic!("cow-wt warm hung");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    cleanup_cache(&cache);
    assert!(status.success());
}

/// A cache miss runs stock git, whose own messages must not land in the JSON on stdout.
#[test]
fn add_prints_only_json_on_a_cache_miss() {
    let td = tempfile::tempdir().unwrap();
    let repo = td.path().join("repo");
    init_sample_repo(&repo, "miss");
    let out = Command::new(bin())
        .arg("add")
        .arg(&repo)
        .arg(td.path().join("wt"))
        .args(["--branch", "feat", "--ref", "main"])
        .env("GIT_COW_CACHE_DIR", td.path().join("cache"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)));
    assert!(report["mode"].as_str().unwrap().starts_with("plain_"));
}

/// `workspace.py` routes every hook, so its `post-index-change` shim must not cost a repo its seed
/// unless a hook the user had before is really there. Covers both shim wordings in the wild.
#[cfg(unix)]
#[test]
fn workspace_hook_router_keeps_the_fast_path() {
    use std::os::unix::fs::PermissionsExt;
    let Some((td, _)) = make_cow_tempdir() else {
        return;
    };
    let root = fs::canonicalize(td.path()).unwrap();
    let repo = root.join("repo");
    let cache = root.join("cache");
    init_sample_repo(&repo, "router");
    let router = repo.join(".git/workspace-hooks");
    let previous = repo.join(".git/previous-hooks");
    fs::create_dir_all(&router).unwrap();
    fs::create_dir_all(&previous).unwrap();
    fs::write(
        router.join("settings.json"),
        serde_json::json!({"previous": previous, "primary": repo}).to_string(),
    )
    .unwrap();
    git(&repo, &["config", "core.hooksPath", router.to_str().unwrap()]);
    let write_hook = |path: &Path, body: &str| {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    let shim = router.join("post-index-change");
    // `true` stands in for the router: Git runs the shim, the wording is what is under test.
    let old = "#!/bin/sh\nexec true /x/workspace.py hook post-index-change \"$@\"\n";
    let gated = "#!/bin/sh\nexec true hook-gate workspace-git python3 '/x y (x86)/workspace.py' post-index-change \"$@\"\n";
    let foreign = "#!/bin/sh\ntrue mine\nexec true /x/workspace.py post-index-change \"$@\"\n";

    let run = |args: &[&std::ffi::OsStr]| -> serde_json::Value {
        let out = Command::new(bin())
            .args(args)
            .env("GIT_COW_CACHE_DIR", &cache)
            .env("GIT_COW_MIN_FILES", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let mode = |name: &str| -> String {
        let wt = root.join(name);
        run(&["add".as_ref(), "--detach".as_ref(), repo.as_os_str(), wt.as_os_str()])["mode"]
            .as_str()
            .unwrap()
            .to_string()
    };

    write_hook(&shim, gated);
    let warm = run(&["warm".as_ref(), repo.as_os_str()]);
    assert_eq!(warm[0]["status"], "built", "{warm}");
    assert!(mode("gated").ends_with("exact_hit"));
    write_hook(&shim, old);
    assert!(mode("old").ends_with("exact_hit"));

    write_hook(&shim, foreign);
    assert_eq!(mode("foreign"), "plain_index_hook");
    let same_line = "#!/bin/sh\nexec true; exec true /x/workspace.py post-index-change \"$@\"\n";
    write_hook(&shim, same_line);
    assert_eq!(mode("same-line"), "plain_index_hook");
    write_hook(&shim, gated);
    write_hook(&previous.join("post-index-change"), "#!/bin/sh\nexit 0\n");
    assert_eq!(mode("real-previous"), "plain_index_hook");
    let events = fs::read_to_string(cache.join("events.jsonl")).unwrap();
    assert_eq!(events.matches("\"plain_index_hook\"").count(), 3, "{events}");
    cleanup_cache(&cache);
}
