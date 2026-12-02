//! Review r9/langext-build F5: no Python bytecode is committed (the case generators run with
//! `python3 -I -B`; `.gitignore` lists `__pycache__/` and `*.pyc`).

#[test]
fn no_python_bytecode_is_tracked() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    // shortcut: outside a git checkout (a source tarball) there is nothing to check.
    let Ok(out) = std::process::Command::new("git")
        .args(["-C", root, "ls-files", "--", "*.pyc", "*/__pycache__/*"])
        .output()
    else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let tracked = String::from_utf8_lossy(&out.stdout);
    assert!(tracked.trim().is_empty(), "tracked bytecode:\n{tracked}");
}

/// Review r16 F5: `make m2` starts with the head and `git status --porcelain` in full
/// (`m2-banner`), so a run on a dirty tree says so. Checked in a throwaway git repo.
#[test]
fn m2_banner_prints_git_status_in_full() {
    let makefile = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Makefile");
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .args(["-c", "user.name=m2", "-c", "user.email=m2@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir.path())
            .stdout(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "git {args:?}");
    };
    let banner = || {
        // Not the caller's make flags: under `make check` they carry `-w` (print-directory)
        // into this make, whose "Entering directory" lines are not the banner's.
        let out = std::process::Command::new("make")
            .args(["-s", "--no-print-directory", "-f", makefile, "m2-banner"])
            .env_remove("MAKEFLAGS")
            .env_remove("MFLAGS")
            .env_remove("MAKELEVEL")
            .current_dir(dir.path())
            .output()
            .expect("make");
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    git(&["init", "-q", "."]);
    std::fs::write(dir.path().join("f"), "1\n").unwrap();
    git(&["add", "f"]);
    git(&["commit", "-q", "-m", "f"]);
    let clean = banner();
    assert!(
        clean.trim_end().ends_with("git status --porcelain: clean"),
        "{clean}"
    );
    std::fs::write(dir.path().join("f"), "2\n").unwrap();
    std::fs::write(dir.path().join("u"), "").unwrap();
    let dirty = banner();
    assert!(
        dirty.contains("git status --porcelain: 2 entries:"),
        "{dirty}"
    );
    assert!(dirty.contains("\nm2:    M f\n"), "{dirty}");
    assert!(dirty.contains("\nm2:   ?? u\n"), "{dirty}");
}
