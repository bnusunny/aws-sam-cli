//! Review r9/langext-build F4: the Python oracle must make no non-loopback request. Upstream's
//! `check_newer_version` GETs pypi.org after each command; `sam_oracle.py` must turn it off
//! before it runs `cli(...)`.

#[test]
fn oracle_disables_upstream_version_check_before_cli() {
    let src = include_str!("m2/sam_oracle.py");
    let patch = src
        .find("_version_checker._inform_newer_version = lambda *a, **k: None")
        .expect("sam_oracle.py turns off check_newer_version");
    let run = src
        .find("\ncli(args=args")
        .expect("sam_oracle.py runs cli(...)");
    assert!(
        patch < run,
        "the version check is turned off before cli(...) runs"
    );
}
