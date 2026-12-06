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

fn run_cow_cargo(
    cwd: &Path,
    store_dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> std::process::Output {
    let mut cmd = Command::new(bin());
    cmd.current_dir(cwd)
        .arg("cargo")
        .args(args)
        .env("COW_WT_STORE_DIR", store_dir)
        .env("COW_WT_VERBOSE", "1")
        .env_remove("CARGO_INCREMENTAL")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTFLAGS");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("run cow-wt cargo")
}

#[test]
fn cow_cargo_cross_worktree_store_check_guards_verify_and_gc() {
    let tmp = make_temp_base("forge-store-");
    let root = tmp.path();
    let store = root.join("store");
    let wt1 = root.join("wt1");
    let wt2 = root.join("wt2");
    write_sample_workspace(&wt1);
    write_sample_workspace(&wt2);

    // 1. First dev build in wt1 misses and populates store (stripping -C incremental on build 1).
    let b1 = run_cow_cargo(&wt1, &store, &["build"], &[]);
    let b1_err = String::from_utf8_lossy(&b1.stderr);
    assert!(b1.status.success(), "wt1 build failed:\n{b1_err}");
    assert!(b1_err.contains("cow-wt: miss mylib"), "expected miss mylib:\n{b1_err}");
    assert!(b1_err.contains("cow-wt: miss mybin"), "expected miss mybin:\n{b1_err}");

    let exe_name = if cfg!(windows) { "mybin.exe" } else { "mybin" };
    let out1 = Command::new(wt1.join("target/debug").join(exe_name))
        .output()
        .expect("run wt1 mybin");
    assert!(out1.status.success());
    assert_eq!(String::from_utf8_lossy(&out1.stdout).trim(), "hello cow");

    // 2. Second worktree wt2 (fresh target/) must actually HIT the store on both crates.
    let b2 = run_cow_cargo(&wt2, &store, &["build"], &[]);
    let b2_err = String::from_utf8_lossy(&b2.stderr);
    assert!(b2.status.success(), "wt2 build failed:\n{b2_err}");
    assert!(b2_err.contains("cow-wt: hit mylib"), "expected hit mylib in wt2:\n{b2_err}");
    assert!(b2_err.contains("cow-wt: hit mybin"), "expected hit mybin in wt2:\n{b2_err}");
    let out2 = Command::new(wt2.join("target/debug").join(exe_name))
        .output()
        .expect("run wt2 mybin");
    assert!(out2.status.success());
    assert_eq!(String::from_utf8_lossy(&out2.stdout).trim(), "hello cow");

    // 3. Edit wt2/mybin/src/main.rs -> rebuild must reflect new output (incremental path works!).
    fs::write(
        wt2.join("mybin/src/main.rs"),
        "fn main() { println!(\"{}\", mylib::greet(\"updated\")); }\n",
    )
    .unwrap();
    let b2_edit = run_cow_cargo(&wt2, &store, &["build"], &[]);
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

    // 4. `cow-wt cargo check` caches .rmeta AND replays compiler warnings on actual hit in wt3.
    let wt3 = root.join("wt3");
    write_sample_workspace(&wt3);
    let c1 = run_cow_cargo(&wt1, &store, &["check"], &[]);
    assert!(c1.status.success());
    let c1_err = String::from_utf8_lossy(&c1.stderr);
    assert!(c1_err.contains("unused_helper_for_check_warning"), "{c1_err}");

    let c3 = run_cow_cargo(&wt3, &store, &["check"], &[]);
    assert!(c3.status.success());
    let c3_err = String::from_utf8_lossy(&c3.stderr);
    assert!(c3_err.contains("cow-wt: hit mylib"), "expected check hit:\n{c3_err}");
    assert!(
        c3_err.contains("unused_helper_for_check_warning"),
        "expected dead_code warning replayed on check store hit:\n{c3_err}"
    );

    // 5. Soundness guard: env!("CARGO_MANIFEST_DIR") MUST NOT leak wt1's path into wt2.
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
    assert!(run_cow_cargo(&m1, &store, &["build"], &[]).status.success());
    assert!(run_cow_cargo(&m2, &store, &["build"], &[]).status.success());
    let m_exe = if cfg!(windows) { "mdir.exe" } else { "mdir" };
    let mo1 = Command::new(m1.join("target/debug").join(m_exe)).output().unwrap();
    let mo2 = Command::new(m2.join("target/debug").join(m_exe)).output().unwrap();
    let s1 = String::from_utf8_lossy(&mo1.stdout).trim().to_string();
    let s2 = String::from_utf8_lossy(&mo2.stdout).trim().to_string();
    assert_ne!(s1, s2, "CARGO_MANIFEST_DIR leaked across worktrees!");
    assert!(s2.contains("manifest-wt2"), "expected manifest-wt2, got {s2}");

    // 6. Soundness guard (S3): user-supplied `--remap-path-prefix` flags must be hashed verbatim
    // even when destinations lie under each build's own CARGO_TARGET_DIR!
    let r1 = root.join("remap-pkg");
    fs::create_dir_all(r1.join("src")).unwrap();
    fs::write(
        r1.join("Cargo.toml"),
        "[package]\nname = \"rmap\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(r1.join("src/main.rs"), "fn main() { println!(\"{}\", file!()); }\n").unwrap();
    let r_exe = if cfg!(windows) { "rmap.exe" } else { "rmap" };
    let t_a = root.join("remap-ta");
    let t_b = root.join("remap-tb");
    let dst_a = t_a.join("remapped-src");
    let dst_b = t_b.join("remapped-src");
    let rf_a = format!("--remap-path-prefix=src={}", dst_a.display());
    let rf_b = format!("--remap-path-prefix=src={}", dst_b.display());
    assert!(
        run_cow_cargo(
            &r1,
            &store,
            &["build"],
            &[("RUSTFLAGS", &rf_a), ("CARGO_TARGET_DIR", &t_a.to_string_lossy())]
        )
        .status
        .success()
    );
    assert!(
        run_cow_cargo(
            &r1,
            &store,
            &["build"],
            &[("RUSTFLAGS", &rf_b), ("CARGO_TARGET_DIR", &t_b.to_string_lossy())]
        )
        .status
        .success()
    );
    let ro_a = String::from_utf8_lossy(
        &Command::new(t_a.join("debug").join(r_exe)).output().unwrap().stdout,
    )
    .trim()
    .to_string();
    let ro_b = String::from_utf8_lossy(
        &Command::new(t_b.join("debug").join(r_exe)).output().unwrap().stdout,
    )
    .trim()
    .to_string();
    assert_ne!(ro_a, ro_b, "target-dir remap destinations must not collapse in cache key");
    assert!(ro_a.contains("remap-ta"), "expected remap-ta in {ro_a}");
    assert!(ro_b.contains("remap-tb"), "expected remap-tb in {ro_b}");

    // 7. Build script invoking `cow-wt --version` inside `cow-wt cargo` must NOT be hijacked (S11).
    let bs_dir = root.join("bs-cow");
    fs::create_dir_all(bs_dir.join("src")).unwrap();
    fs::write(
        bs_dir.join("Cargo.toml"),
        "[package]\nname = \"bscow\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n",
    )
    .unwrap();
    fs::write(
        bs_dir.join("build.rs"),
        format!(
            "fn main() {{ let out = std::process::Command::new({:?}).arg(\"--version\").output().unwrap(); assert!(out.status.success()); assert!(String::from_utf8_lossy(&out.stdout).contains(\"cow-wt\")); }}\n",
            bin()
        ),
    )
    .unwrap();
    fs::write(bs_dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    let bs_res = run_cow_cargo(&bs_dir, &store, &["build"], &[]);
    assert!(
        bs_res.status.success(),
        "build.rs invoking cow-wt --version failed:\n{}",
        String::from_utf8_lossy(&bs_res.stderr)
    );

    // 8. Store verify detects corruption and quarantines it; dry-run leaves it intact.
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

    // 9. Store GC edge cases (S8, S15, S16):
    // 9a. Absent store returns empty GC report without creating the store root (S15).
    let absent_store = root.join("does-not-exist-store");
    let gc_absent = Command::new(bin())
        .args(["store", "gc", "--max-size", "1G"])
        .env("COW_WT_STORE_DIR", &absent_store)
        .output()
        .unwrap();
    assert!(gc_absent.status.success());
    assert!(
        !absent_store.exists(),
        "gc on absent store must return immediately without creating root"
    );

    // 9b. Symlinked store root is rejected by `store status` (S8).
    #[cfg(unix)]
    {
        let sym_store = root.join("symlink-store");
        std::os::unix::fs::symlink(&store, &sym_store).unwrap();
        let st_sym = Command::new(bin())
            .args(["store", "status"])
            .env("COW_WT_STORE_DIR", &sym_store)
            .output()
            .unwrap();
        assert!(
            !st_sym.status.success(),
            "store status must reject symlinked store root"
        );
    }

    // 9c. Generous --max-size (already within budget) must NOT clear non-aged quarantine (S16).
    let gc_generous = Command::new(bin())
        .args(["store", "gc", "--max-size", "1G"])
        .env("COW_WT_STORE_DIR", &store)
        .output()
        .unwrap();
    assert!(gc_generous.status.success());
    let gc_gen_json: serde_json::Value = serde_json::from_slice(&gc_generous.stdout).unwrap();
    assert_eq!(
        gc_gen_json["quarantine_removed"].as_u64().unwrap(),
        0,
        "non-aged quarantine must remain when store already fits under --max-size: {gc_gen_json}"
    );

    // 9d. Tight --max-size 1B evicts manifests, orphan .deps.json, quarantine & blobs (S16).
    let gc = Command::new(bin())
        .args(["store", "gc", "--max-size", "1B"])
        .env("COW_WT_STORE_DIR", &store)
        .output()
        .unwrap();
    assert!(gc.status.success());
    let gc_json: serde_json::Value = serde_json::from_slice(&gc.stdout).unwrap();
    assert_eq!(gc_json["bytes_remaining"].as_u64().unwrap(), 0);

    let st_after = Command::new(bin())
        .args(["store", "status"])
        .env("COW_WT_STORE_DIR", &store)
        .output()
        .unwrap();
    let st_after_json: serde_json::Value = serde_json::from_slice(&st_after.stdout).unwrap();
    assert_eq!(
        st_after_json["total_logical_bytes"].as_u64().unwrap(),
        0,
        "store status should agree with gc bytes_remaining=0: {st_after_json}"
    );
}

#[cfg(unix)]
#[test]
fn cow_cargo_native_c_cache_hits_invalidates_and_separates_c_vs_cpp() {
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
        // Identical source compiled as .cpp to verify C vs C++ linkage keys don't collide (S4).
        fs::write(
            dir.join("helper_cpp.cpp"),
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
    println!("cargo:rerun-if-changed=helper_cpp.cpp");
    println!("cargo:rerun-if-changed=val.h");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let obj_c = out.join("helper.o");
    let obj_cpp = out.join("helper_cpp.o");
    let lib = out.join("libhelper.a");
    let st = Command::new("cc").args(["-O2", "-c", "helper.c", "-o"]).arg(&obj_c).status().unwrap();
    assert!(st.success());
    // Also compile .cpp via c++ if available; must produce a distinct cached object from helper.c.
    if Command::new("c++").arg("--version").output().is_ok() {
        let st_cpp = Command::new("c++").args(["-O2", "-c", "helper_cpp.cpp", "-o"]).arg(&obj_cpp).status().unwrap();
        assert!(st_cpp.success());
        assert_ne!(std::fs::read(&obj_c).unwrap(), std::fs::read(&obj_cpp).unwrap(), "C and C++ objects must not collide");
    }
    let st2 = Command::new("ar").args(["crus"]).arg(&lib).arg(&obj_c).status().unwrap();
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
            .args(["cargo", "build", "-vv"])
            .env("COW_WT_STORE_DIR", &store)
            .env("COW_WT_NATIVE_CACHE", "1")
            .env("COW_WT_VERBOSE", "1")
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

    // Second worktree must report BOTH a native C object hit AND a Rust crate hit for `cwrap`
    // (confirming OUT_DIR-only static archive linking stays cached while external `-L` bypasses).
    let b2 = run_native(&wt2);
    let b2_all = format!(
        "{}\n{}",
        String::from_utf8_lossy(&b2.stdout),
        String::from_utf8_lossy(&b2.stderr)
    );
    assert!(b2.status.success(), "wt2 C build failed:\n{b2_all}");
    assert!(
        b2_all.contains("cow-wt: native hit helper.c"),
        "expected native hit in wt2:\n{b2_all}"
    );
    assert!(
        b2_all.contains("cow-wt: hit cwrap"),
        "expected Rust cache hit for OUT_DIR-linked cwrap in wt2:\n{b2_all}"
    );
    let o2 = Command::new(wt2.join("target/debug/cwrap")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o2.stdout).trim(), "77");

    // Editing included header `val.h` must invalidate the preprocessed hash and produce 99!
    fs::write(wt2.join("val.h"), "#define COW_VAL 99\n").unwrap();
    let b2_edit = run_native(&wt2);
    assert!(b2_edit.status.success());
    let o2_edit = Command::new(wt2.join("target/debug/cwrap")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o2_edit.stdout).trim(), "99");

    // S1 regression: earlier target-local `-L` search directory shadows `OUT_DIR` archive;
    // changing the earlier archive must change the linked output (never replay stale cache).
    let shadow_dir = wt2.join("target/shadow-native");
    fs::create_dir_all(&shadow_dir).unwrap();
    let build_shadow_lib = |val: i32| {
        let c_src = shadow_dir.join("shadow.c");
        let obj = shadow_dir.join("shadow.o");
        let lib = shadow_dir.join("libhelper.a");
        fs::write(&c_src, format!("int cow_c_val(void) {{ return {val}; }}\n")).unwrap();
        assert!(
            Command::new("cc")
                .args(["-O2", "-c"])
                .arg(&c_src)
                .arg("-o")
                .arg(&obj)
                .status()
                .unwrap()
                .success()
        );
        let _ = fs::remove_file(&lib);
        assert!(
            Command::new("ar")
                .args(["crus"])
                .arg(&lib)
                .arg(&obj)
                .status()
                .unwrap()
                .success()
        );
    };
    let shadow_flag = format!("-L native={}", shadow_dir.display());
    build_shadow_lib(301);
    let _ = fs::remove_dir_all(wt2.join("target/debug"));
    let s1_a = Command::new(bin())
        .current_dir(&wt2)
        .args(["cargo", "build"])
        .env("COW_WT_STORE_DIR", &store)
        .env("COW_WT_VERBOSE", "1")
        .env("RUSTFLAGS", &shadow_flag)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTC_WRAPPER")
        .output()
        .unwrap();
    let s1_a_err = String::from_utf8_lossy(&s1_a.stderr);
    assert!(s1_a.status.success(), "shadow build 301 failed: {s1_a_err}");
    assert!(
        s1_a_err.contains("skip cwrap: unhashable external native link inputs"),
        "expected external -L search dir to bypass caching cleanly:\n{s1_a_err}"
    );
    let so_a = Command::new(wt2.join("target/debug/cwrap")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&so_a.stdout).trim(), "301");

    // Replace the earlier target-local archive with 302 while OUT_DIR stays 99; rebuild into
    // fresh debug dir so only the cache key distinguishes 301 vs 302.
    build_shadow_lib(302);
    let _ = fs::remove_dir_all(wt2.join("target/debug"));
    let s1_b = Command::new(bin())
        .current_dir(&wt2)
        .args(["cargo", "build"])
        .env("COW_WT_STORE_DIR", &store)
        .env("RUSTFLAGS", &shadow_flag)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTC_WRAPPER")
        .output()
        .unwrap();
    assert!(
        s1_b.status.success(),
        "shadow build 302 failed: {}",
        String::from_utf8_lossy(&s1_b.stderr)
    );
    let so_b = Command::new(wt2.join("target/debug/cwrap")).output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&so_b.stdout).trim(),
        "302",
        "earlier target-local -L archive change must invalidate cache"
    );

    // S1 parent-relative regression: inline `#[link(name = "extlib", kind = "static")]` with
    // `-L native=<OUT_DIR>/../external` must bypass caching via canonicalized containment check.
    let rel_pkg = root.join("inline-link-pkg");
    let ext_dir = root.join("ext-native");
    fs::create_dir_all(rel_pkg.join("src")).unwrap();
    fs::create_dir_all(&ext_dir).unwrap();
    fs::write(
        rel_pkg.join("Cargo.toml"),
        "[package]\nname = \"inlinelink\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n",
    )
    .unwrap();
    fs::write(
        rel_pkg.join("build.rs"),
        r#"
use std::env;
use std::path::PathBuf;
fn main() {
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    // Emit a parent-relative `-L` path starting lexically with OUT_DIR that escapes OUT_DIR.
    let parent_ext = out.join("..").join("external-lib");
    std::fs::create_dir_all(&parent_ext).unwrap();
    let src = PathBuf::from(env::var("COW_TEST_EXT_LIB").unwrap());
    std::fs::copy(&src, parent_ext.join("libextlib.a")).unwrap();
    println!("cargo:rerun-if-env-changed=COW_TEST_EXT_LIB");
    println!("cargo:rustc-link-search=native={}", parent_ext.display());
}
"#,
    )
    .unwrap();
    fs::write(
        rel_pkg.join("src/main.rs"),
        "#[link(name = \"extlib\", kind = \"static\")]\nunsafe extern \"C\" { fn ext_val() -> i32; }\nfn main() { println!(\"{}\", unsafe { ext_val() }); }\n",
    )
    .unwrap();

    let build_ext = |val: i32, out_a: &Path| {
        let c = ext_dir.join("e.c");
        let o = ext_dir.join("e.o");
        fs::write(&c, format!("int ext_val(void) {{ return {val}; }}\n")).unwrap();
        assert!(Command::new("cc").args(["-O2", "-c"]).arg(&c).arg("-o").arg(&o).status().unwrap().success());
        let _ = fs::remove_file(out_a);
        assert!(Command::new("ar").args(["crus"]).arg(out_a).arg(&o).status().unwrap().success());
    };
    let lib401 = ext_dir.join("lib401.a");
    let lib402 = ext_dir.join("lib402.a");
    build_ext(401, &lib401);
    build_ext(402, &lib402);

    let r_a = Command::new(bin())
        .current_dir(&rel_pkg)
        .args(["cargo", "build"])
        .env("COW_WT_STORE_DIR", &store)
        .env("COW_WT_VERBOSE", "1")
        .env("COW_TEST_EXT_LIB", &lib401)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTC_WRAPPER")
        .output()
        .unwrap();
    let r_a_err = String::from_utf8_lossy(&r_a.stderr);
    assert!(r_a.status.success(), "inline-link 401 failed: {r_a_err}");
    assert!(
        r_a_err.contains("skip inlinelink: unhashable external native link inputs"),
        "parent-relative $OUT_DIR/../external-lib must bypass caching:\n{r_a_err}"
    );
    let o401 = Command::new(rel_pkg.join("target/debug/inlinelink")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o401.stdout).trim(), "401");

    let _ = fs::remove_dir_all(rel_pkg.join("target/debug"));
    let r_b = Command::new(bin())
        .current_dir(&rel_pkg)
        .args(["cargo", "build"])
        .env("COW_WT_STORE_DIR", &store)
        .env("COW_TEST_EXT_LIB", &lib402)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTC_WRAPPER")
        .output()
        .unwrap();
    assert!(r_b.status.success());
    let o402 = Command::new(rel_pkg.join("target/debug/inlinelink")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o402.stdout).trim(), "402");
}

#[test]
fn cow_du_accounts_for_shared_extents_and_ignores_sparse_holes() {
    let tmp = make_temp_base("forge-du-");
    let root = tmp.path();

    // Detect actual filesystem backend at `root` before asserting CoW extent expectations (S18).
    let st_out = Command::new(bin())
        .args(["status", "--target-dir"])
        .arg(root)
        .env("GIT_COW_CACHE_DIR", root.join("cache"))
        .output()
        .unwrap();
    let st_json: serde_json::Value = serde_json::from_slice(&st_out.stdout).unwrap();
    let backend = st_json["backend"].as_str().unwrap_or("unsupported");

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
    assert_eq!(du_json["logical_bytes"].as_u64().unwrap(), 1024 * 1024);

    if backend == "btrfs" {
        assert_eq!(du_json["extent_accounting"].as_str().unwrap(), "fiemap");
        let unique = du_json["unique_physical_bytes"].as_u64().unwrap();
        assert!(
            unique <= 600 * 1024,
            "expected shared Btrfs extents (~512 KiB unique), got {du_json}"
        );
        assert!(du_json["shared_savings_bytes"].as_u64().unwrap() > 400 * 1024);
    } else if backend == "apfs" {
        assert_eq!(
            du_json["extent_accounting"].as_str().unwrap(),
            "f_log2phys_ext",
            "expected real APFS F_LOG2PHYS_EXT accounting (not fallback): {du_json}"
        );
        let unique = du_json["unique_physical_bytes"].as_u64().unwrap();
        assert!(
            unique <= 600 * 1024,
            "expected shared APFS extents (~512 KiB unique), got {du_json}"
        );
        assert!(du_json["shared_savings_bytes"].as_u64().unwrap() > 400 * 1024);
    }

    // Sparse file test (S17): a 2 MiB sparse file with 0 allocated blocks must report 0 shared
    // savings, never misattributing sparse holes to CoW sharing.
    let sparse_dir = root.join("sparse");
    fs::create_dir_all(&sparse_dir).unwrap();
    let sparse_file = fs::File::create(sparse_dir.join("hole.bin")).unwrap();
    sparse_file.set_len(2 * 1024 * 1024).unwrap();
    drop(sparse_file);

    let du_sparse = Command::new(bin()).arg("du").arg(&sparse_dir).output().unwrap();
    assert!(du_sparse.status.success());
    let sp_json: serde_json::Value = serde_json::from_slice(&du_sparse.stdout).unwrap();
    assert_eq!(sp_json["logical_bytes"].as_u64().unwrap(), 2 * 1024 * 1024);
    assert_eq!(
        sp_json["shared_savings_bytes"].as_u64().unwrap(),
        0,
        "sparse holes must not be reported as CoW savings: {sp_json}"
    );
}
