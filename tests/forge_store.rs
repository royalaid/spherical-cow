use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_cow-wt")
}

fn make_temp_base(prefix: &str) -> tempfile::TempDir {
    #[cfg(target_os = "linux")]
    {
        if let Ok(home) = std::env::var("HOME") {
            let base = PathBuf::from(home).join(".cache").join("cow-wt-tests");
            if fs::create_dir_all(&base).is_ok() {
                if let Ok(td) = tempfile::Builder::new().prefix(prefix).tempdir_in(&base) {
                    return td;
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            let base = PathBuf::from(home).join(".cache").join("cow-wt-tests");
            if fs::create_dir_all(&base).is_ok() {
                if let Ok(td) = tempfile::Builder::new().prefix(prefix).tempdir_in(&base) {
                    return td;
                }
            }
        }
    }
    #[cfg(windows)]
    {
        if let Ok(home) = std::env::var("USERPROFILE") {
            let t3_wt = PathBuf::from(home).join(".t3").join("worktrees");
            if t3_wt.exists() {
                let base = t3_wt.join(".cow-wt-tests");
                if fs::create_dir_all(&base).is_ok() {
                    if let Ok(td) = tempfile::Builder::new().prefix(prefix).tempdir_in(&base) {
                        return td;
                    }
                }
            }
        }
    }
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .expect("create tempdir")
}

fn write_sample_workspace(root: &Path) {
    fs::create_dir_all(root.join("mylib/src")).unwrap();
    fs::create_dir_all(root.join("mybin/src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"mylib\", \"mybin\"]\n",
    )
    .unwrap();
    fs::write(
        root.join("mylib/Cargo.toml"),
        "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("mylib/src/lib.rs"),
        "pub fn greet(name: &str) -> String { format!(\"hello {name}\") }\n\
         fn unused_helper_for_check_warning() -> u32 { 42 }\n",
    )
    .unwrap();
    fs::write(
        root.join("mybin/Cargo.toml"),
        "[package]\nname = \"mybin\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nmylib = { path = \"../mylib\" }\n",
    )
    .unwrap();
    fs::write(
        root.join("mybin/src/main.rs"),
        "fn main() { println!(\"{}\", mylib::greet(\"cow\")); }\n",
    )
    .unwrap();
}

fn run_cow_cargo(cwd: &Path, store_dir: &Path, args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(bin());
    cmd.current_dir(cwd)
        .arg("cargo")
        .args(args)
        .env("COW_WT_STORE_DIR", store_dir)
        .env_remove("CARGO_INCREMENTAL")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTC_WRAPPER");
    cmd.output().expect("run cow-wt cargo")
}

#[test]
fn cow_cargo_cross_worktree_store_check_manifest_guard_verify_and_gc() {
    let tmp = make_temp_base("forge-store-");
    let root = tmp.path();
    let store = root.join("store");
    let wt1 = root.join("wt1");
    let wt2 = root.join("wt2");
    write_sample_workspace(&wt1);
    write_sample_workspace(&wt2);

    // 1. First dev build in wt1 populates store (even with Cargo's default -C incremental!).
    let b1 = run_cow_cargo(&wt1, &store, &["build"]);
    assert!(
        b1.status.success(),
        "wt1 build failed:\n{}",
        String::from_utf8_lossy(&b1.stderr)
    );
    let exe_name = if cfg!(windows) { "mybin.exe" } else { "mybin" };
    let out1 = Command::new(wt1.join("target/debug").join(exe_name))
        .output()
        .expect("run wt1 mybin");
    assert!(out1.status.success());
    assert_eq!(String::from_utf8_lossy(&out1.stdout).trim(), "hello cow");

    let st1 = Command::new(bin())
        .args(["store", "status"])
        .env("COW_WT_STORE_DIR", &store)
        .output()
        .unwrap();
    assert!(st1.status.success());
    let st1_json: serde_json::Value = serde_json::from_slice(&st1.stdout).unwrap();
    let units_after_wt1 = st1_json["rust_units"].as_u64().unwrap();
    assert!(
        units_after_wt1 >= 2,
        "expected >= 2 cached rust units (mylib + mybin), got {st1_json}"
    );

    // 2. Second worktree wt2 (fresh target/) hits the exact same store units!
    let b2 = run_cow_cargo(&wt2, &store, &["build"]);
    assert!(
        b2.status.success(),
        "wt2 build failed:\n{}",
        String::from_utf8_lossy(&b2.stderr)
    );
    let out2 = Command::new(wt2.join("target/debug").join(exe_name))
        .output()
        .expect("run wt2 mybin");
    assert!(out2.status.success());
    assert_eq!(String::from_utf8_lossy(&out2.stdout).trim(), "hello cow");

    let st2 = Command::new(bin())
        .args(["store", "status"])
        .env("COW_WT_STORE_DIR", &store)
        .output()
        .unwrap();
    let st2_json: serde_json::Value = serde_json::from_slice(&st2.stdout).unwrap();
    assert_eq!(
        st2_json["rust_units"].as_u64().unwrap(),
        units_after_wt1,
        "wt2 should reuse wt1's store units without adding new ones: {st2_json}"
    );

    // 3. Edit wt2/mybin/src/main.rs -> rebuild must reflect new output (incremental path works!).
    fs::write(
        wt2.join("mybin/src/main.rs"),
        "fn main() { println!(\"{}\", mylib::greet(\"updated\")); }\n",
    )
    .unwrap();
    let b2_edit = run_cow_cargo(&wt2, &store, &["build"]);
    assert!(
        b2_edit.status.success(),
        "wt2 edit build failed:\n{}",
        String::from_utf8_lossy(&b2_edit.stderr)
    );
    let out2_edit = Command::new(wt2.join("target/debug").join(exe_name))
        .output()
        .expect("run updated wt2 mybin");
    assert_eq!(
        String::from_utf8_lossy(&out2_edit.stdout).trim(),
        "hello updated"
    );

    // 4. `cow-wt cargo check` caches .rmeta AND replays compiler warnings in wt3.
    let wt3 = root.join("wt3");
    write_sample_workspace(&wt3);
    let c1 = run_cow_cargo(&wt1, &store, &["check"]);
    assert!(c1.status.success());
    assert!(
        String::from_utf8_lossy(&c1.stderr).contains("unused_helper_for_check_warning"),
        "expected dead_code warning on check miss:\n{}",
        String::from_utf8_lossy(&c1.stderr)
    );
    let c3 = run_cow_cargo(&wt3, &store, &["check"]);
    assert!(c3.status.success());
    assert!(
        String::from_utf8_lossy(&c3.stderr).contains("unused_helper_for_check_warning"),
        "expected dead_code warning replayed on check store hit:\n{}",
        String::from_utf8_lossy(&c3.stderr)
    );

    // 5. Soundness guard: a crate reading env!("CARGO_MANIFEST_DIR") MUST NOT leak wt1's path
    // into wt2!
    let m1 = root.join("manifest-wt1");
    let m2 = root.join("manifest-wt2");
    for d in [&m1, &m2] {
        fs::create_dir_all(d.join("src")).unwrap();
        fs::write(
            d.join("Cargo.toml"),
            "[package]\nname = \"mdir\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            d.join("src/main.rs"),
            "fn main() { println!(\"{}\", env!(\"CARGO_MANIFEST_DIR\")); }\n",
        )
        .unwrap();
    }
    let mb1 = run_cow_cargo(&m1, &store, &["build"]);
    assert!(mb1.status.success());
    let mb2 = run_cow_cargo(&m2, &store, &["build"]);
    assert!(mb2.status.success());
    let m_exe = if cfg!(windows) { "mdir.exe" } else { "mdir" };
    let mo1 = Command::new(m1.join("target/debug").join(m_exe))
        .output()
        .unwrap();
    let mo2 = Command::new(m2.join("target/debug").join(m_exe))
        .output()
        .unwrap();
    let s1 = String::from_utf8_lossy(&mo1.stdout).trim().to_string();
    let s2 = String::from_utf8_lossy(&mo2.stdout).trim().to_string();
    assert_ne!(s1, s2, "CARGO_MANIFEST_DIR leaked across worktrees!");
    assert!(s2.contains("manifest-wt2"), "expected manifest-wt2, got {s2}");

    // 6. Store verify detects corruption and quarantines it; dry-run leaves it intact.
    let v_ok = Command::new(bin())
        .args(["store", "verify"])
        .env("COW_WT_STORE_DIR", &store)
        .output()
        .unwrap();
    assert!(
        v_ok.status.success(),
        "expected clean verify: {}",
        String::from_utf8_lossy(&v_ok.stdout)
    );

    // Corrupt one blob file and drop a stray file in blobs/.
    let mut victim = None;
    for shard in fs::read_dir(store.join("blobs")).unwrap().flatten() {
        if shard.path().is_dir() {
            if let Some(f) = fs::read_dir(shard.path()).unwrap().flatten().next() {
                victim = Some(f.path());
                break;
            }
        }
    }
    let victim = victim.expect("at least one blob in store");
    let mut bytes = fs::read(&victim).unwrap();
    bytes.push(0xFF);
    fs::write(&victim, &bytes).unwrap();
    fs::write(store.join("blobs/stray.txt"), b"not a blob").unwrap();

    let v_dry = Command::new(bin())
        .args(["store", "verify", "--dry-run"])
        .env("COW_WT_STORE_DIR", &store)
        .output()
        .unwrap();
    assert!(!v_dry.status.success(), "dry-run verify should exit 1 on corruption");
    assert!(victim.exists(), "dry-run must not move corrupt blob");

    let v_fix = Command::new(bin())
        .args(["store", "verify"])
        .env("COW_WT_STORE_DIR", &store)
        .output()
        .unwrap();
    assert!(!v_fix.status.success(), "verify exits 1 when issues are found");
    assert!(!victim.exists(), "corrupt blob should be quarantined");

    let v_clean = Command::new(bin())
        .args(["store", "verify"])
        .env("COW_WT_STORE_DIR", &store)
        .output()
        .unwrap();
    assert!(
        v_clean.status.success(),
        "store should verify clean after quarantine:\n{}",
        String::from_utf8_lossy(&v_clean.stdout)
    );

    // 7. Store GC with --max-size 1B evicts manifests & unreferenced blobs.
    let gc = Command::new(bin())
        .args(["store", "gc", "--max-size", "1B"])
        .env("COW_WT_STORE_DIR", &store)
        .output()
        .unwrap();
    assert!(gc.status.success());
    let gc_json: serde_json::Value = serde_json::from_slice(&gc.stdout).unwrap();
    assert!(gc_json["blobs_removed"].as_u64().unwrap() > 0 || gc_json["manifests_removed"].as_u64().unwrap() > 0);
    assert_eq!(gc_json["bytes_remaining"].as_u64().unwrap(), 0);
}

#[cfg(unix)]
#[test]
fn cow_cargo_native_c_cache_hits_across_worktrees_and_invalidates_on_header_edit() {
    if Command::new("cc").arg("--version").output().is_err() {
        eprintln!("skipping native C cache test (no cc on PATH)");
        return;
    }

    let tmp = make_temp_base("forge-native-");
    let root = tmp.path();
    let store = root.join("store");
    let wt1 = root.join("c-wt1");
    let wt2 = root.join("c-wt2");

    let write_c_crate = |dir: &Path, val: i32| {
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"cwrap\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n",
        )
        .unwrap();
        fs::write(dir.join("val.h"), format!("#define COW_VAL {val}\n")).unwrap();
        fs::write(
            dir.join("helper.c"),
            "#include \"val.h\"\nint cow_c_val(void) { return COW_VAL; }\n",
        )
        .unwrap();
        fs::write(
            dir.join("build.rs"),
            r#"
use std::env;
use std::path::PathBuf;
use std::process::Command;
fn main() {
    println!("cargo:rerun-if-changed=helper.c");
    println!("cargo:rerun-if-changed=val.h");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let obj = out.join("helper.o");
    let lib = out.join("libhelper.a");
    let st = Command::new("cc").args(["-O2", "-c", "helper.c", "-o"]).arg(&obj).status().unwrap();
    assert!(st.success());
    let st2 = Command::new("ar").args(["crus"]).arg(&lib).arg(&obj).status().unwrap();
    assert!(st2.success());
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=helper");
}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("src/main.rs"),
            "unsafe extern \"C\" { fn cow_c_val() -> i32; }\nfn main() { println!(\"{}\", unsafe { cow_c_val() }); }\n",
        )
        .unwrap();
    };

    write_c_crate(&wt1, 77);
    write_c_crate(&wt2, 77);

    let run_native = |cwd: &Path| {
        Command::new(bin())
            .current_dir(cwd)
            .args(["cargo", "build"])
            .env("COW_WT_STORE_DIR", &store)
            .env("COW_WT_NATIVE_CACHE", "1")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("RUSTC_WRAPPER")
            .output()
            .unwrap()
    };

    let b1 = run_native(&wt1);
    assert!(
        b1.status.success(),
        "wt1 C build failed:\n{}",
        String::from_utf8_lossy(&b1.stderr)
    );
    let o1 = Command::new(wt1.join("target/debug/cwrap")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o1.stdout).trim(), "77");

    let st1 = Command::new(bin())
        .args(["store", "status"])
        .env("COW_WT_STORE_DIR", &store)
        .output()
        .unwrap();
    let st1_json: serde_json::Value = serde_json::from_slice(&st1.stdout).unwrap();
    assert_eq!(
        st1_json["native_objects"].as_u64().unwrap(),
        1,
        "expected 1 cached C object: {st1_json}"
    );

    // Second worktree should hit the same cached C object.
    let b2 = run_native(&wt2);
    assert!(
        b2.status.success(),
        "wt2 C build failed:\n{}",
        String::from_utf8_lossy(&b2.stderr)
    );
    let o2 = Command::new(wt2.join("target/debug/cwrap")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o2.stdout).trim(), "77");

    let st2 = Command::new(bin())
        .args(["store", "status"])
        .env("COW_WT_STORE_DIR", &store)
        .output()
        .unwrap();
    let st2_json: serde_json::Value = serde_json::from_slice(&st2.stdout).unwrap();
    assert_eq!(
        st2_json["native_objects"].as_u64().unwrap(),
        1,
        "wt2 should reuse cached C object: {st2_json}"
    );

    // Editing included header `val.h` must invalidate the preprocessed hash and produce 99!
    fs::write(wt2.join("val.h"), "#define COW_VAL 99\n").unwrap();
    let b2_edit = run_native(&wt2);
    assert!(b2_edit.status.success());
    let o2_edit = Command::new(wt2.join("target/debug/cwrap")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o2_edit.stdout).trim(), "99");
}

#[test]
fn cow_du_accounts_for_shared_extents_after_copy_ignored() {
    let tmp = make_temp_base("forge-du-");
    let root = tmp.path();
    let src = root.join("src_repo");
    let dst = root.join("dst_repo");
    fs::create_dir_all(src.join("target")).unwrap();
    fs::create_dir_all(&dst).unwrap();

    // 512 KiB file so it occupies real on-disk extents (not Btrfs inline metadata).
    let payload: Vec<u8> = (0..(512 * 1024)).map(|i| (i % 251) as u8).collect();
    fs::write(src.join("target/artifact.bin"), &payload).unwrap();

    let cp = Command::new(bin())
        .args(["copy-ignored"])
        .arg(&src)
        .arg(&dst)
        .args(["--dir", "target"])
        .output()
        .unwrap();
    assert!(
        cp.status.success(),
        "copy-ignored failed: {}",
        String::from_utf8_lossy(&cp.stderr)
    );
    assert!(dst.join("target/artifact.bin").is_file());

    let du = Command::new(bin())
        .arg("du")
        .arg(src.join("target"))
        .arg(dst.join("target"))
        .output()
        .unwrap();
    assert!(
        du.status.success(),
        "cow-wt du failed: {}",
        String::from_utf8_lossy(&du.stderr)
    );
    let du_json: serde_json::Value = serde_json::from_slice(&du.stdout).unwrap();
    assert_eq!(du_json["files_scanned"].as_u64().unwrap(), 2);
    let logical = du_json["logical_bytes"].as_u64().unwrap();
    assert_eq!(logical, 1024 * 1024);

    let mode = du_json["extent_accounting"].as_str().unwrap_or("");
    if mode == "fiemap" || mode == "f_log2phys_ext" {
        // Flush delayed allocation if needed; on real Btrfs/APFS CoW the two 512 KiB clones share
        // the same physical extents, so unique_physical_bytes should be strictly less than logical.
        let unique = du_json["unique_physical_bytes"].as_u64().unwrap();
        assert!(
            unique <= 600 * 1024,
            "expected shared CoW extents (~512 KiB unique vs 1024 KiB logical), got {du_json}"
        );
        assert!(du_json["shared_savings_bytes"].as_u64().unwrap() > 400 * 1024);
    }
}
