//! Review r10/w4: adversarial archives for `sam_local::unzip` (the zip/jar `CodeUri`
//! extraction added for the Terraform hook's `filename = "x.zip"` functions).
//!
//! Everything is extracted into `<tmp>/outer/out`, so an escape lands in `<tmp>/outer` and
//! never outside the test's own temp dir.

use std::fs;
use std::io::Write;
use std::path::Path;

use zip::write::SimpleFileOptions;

enum Entry<'a> {
    File(&'a str, &'a [u8]),
    Link(&'a str, &'a str),
}

fn write_zip(path: &Path, entries: &[Entry]) {
    let mut w = zip::ZipWriter::new(fs::File::create(path).unwrap());
    for e in entries {
        match e {
            Entry::File(name, data) => {
                w.start_file(*name, SimpleFileOptions::default()).unwrap();
                w.write_all(data).unwrap();
            }
            Entry::Link(name, target) => {
                w.add_symlink(*name, *target, SimpleFileOptions::default())
                    .unwrap();
            }
        }
    }
    w.finish().unwrap();
}

/// F1: a symlink whose own path goes through an earlier in-archive symlink passes the lexical
/// checks (`a/b` -> `..` normalizes to the extraction dir), but on disk `a` is `.`, so `b`
/// is created at `out/b` and points at `out/..`. A later regular entry `b/evil.txt` is then
/// written through it, outside the extraction dir. Upstream's `zip.py` has the same lexical
/// check; a port should resolve the real parent (or refuse links whose parent is a link).
#[test]
fn chained_symlink_cannot_write_outside_the_extraction_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let outer = tmp.path().join("outer");
    let out = outer.join("out");
    fs::create_dir_all(&out).unwrap();
    let z = tmp.path().join("evil.zip");
    write_zip(
        &z,
        &[
            Entry::Link("a", "."),
            Entry::Link("a/b", ".."),
            Entry::File("b/evil.txt", b"pwned"),
        ],
    );
    let r = sam_local::unzip::unzip(&z, &out, false);
    assert!(
        !outer.join("evil.txt").exists(),
        "an archive entry was written outside the extraction dir (unzip returned {r:?})"
    );
}

/// The lexical checks themselves hold: a direct `..` link and an absolute link are refused.
#[test]
fn direct_escapes_are_refused() {
    for (target, msg) in [
        ("../x", "A symlink points outside the extraction directory"),
        (
            "/etc/passwd",
            "A symlink has an absolute target which is not allowed",
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        let z = tmp.path().join("l.zip");
        write_zip(&z, &[Entry::Link("l", target)]);
        let e = sam_local::unzip::unzip(&z, &out, false)
            .unwrap_err()
            .to_string();
        assert!(e.contains(msg), "{target}: {e}");
    }
}

/// Regular entries with `..` or absolute names never leave the dir: as Python's
/// `ZipFile.extract`, sam-rs strips the bad parts and extracts them inside.
#[test]
fn dotdot_and_absolute_file_names_stay_inside() {
    let tmp = tempfile::tempdir().unwrap();
    let outer = tmp.path().join("outer");
    let out = outer.join("out");
    fs::create_dir_all(&out).unwrap();
    let z = tmp.path().join("f.zip");
    write_zip(
        &z,
        &[
            Entry::File("../up.txt", b"x"),
            Entry::File("/abs.txt", b"x"),
            Entry::File("ok.txt", b"x"),
        ],
    );
    sam_local::unzip::unzip(&z, &out, false).unwrap();
    assert!(!outer.join("up.txt").exists());
    assert!(out.join("ok.txt").exists());
    // fix r10/w4: sanitized as `ZipFile.extract` does, so they land inside (upstream parity).
    assert!(out.join("up.txt").exists() && out.join("abs.txt").exists());
}
