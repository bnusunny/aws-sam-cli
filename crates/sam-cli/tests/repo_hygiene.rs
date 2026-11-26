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
