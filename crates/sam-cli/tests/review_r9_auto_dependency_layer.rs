//! Review r9/langext-build: sam 1.174.1 has no `--create-auto-dependency-layer` option on any
//! command (`create_auto_dependency_layer` is a BuildContext argument set only by `sam sync
//! --dependency-layer/--no-dependency-layer`). sam-rs must reject it on build/deploy/sync as
//! an unknown option (click's "No such option"), never accept and ignore it.

use std::ffi::OsString;

fn argv(a: &[&str]) -> Vec<OsString> {
    std::iter::once("sam")
        .chain(a.iter().copied())
        .map(OsString::from)
        .collect()
}

#[test]
fn create_auto_dependency_layer_is_an_unknown_option() {
    for cmd in [&["build"][..], &["deploy"], &["sync"]] {
        let mut a = cmd.to_vec();
        a.push("--create-auto-dependency-layer");
        let e = sam_cli::parse(argv(&a)).err().unwrap_or_else(|| {
            panic!(
                "sam {} accepted --create-auto-dependency-layer",
                cmd.join(" ")
            )
        });
        assert_eq!(
            e.kind(),
            clap::error::ErrorKind::UnknownArgument,
            "{cmd:?}: {e}"
        );
    }
}

/// `sam sync --dependency-layer` parses (upstream option); `sam sync` itself is refused at
/// run time as not implemented, so the flag is never silently ignored.
#[test]
fn sync_dependency_layer_parses() {
    assert!(sam_cli::parse(argv(&["sync", "--dependency-layer"])).is_ok());
    assert!(sam_cli::parse(argv(&["sync", "--no-dependency-layer"])).is_ok());
}
