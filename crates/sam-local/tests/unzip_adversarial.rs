//! Fix r10/w4 F1: adversarial archives for the shared extractor (`sam_local::unzip`).
//!
//! Each archive is extracted into `<tmp>/outer/out`; an escape would land in `<tmp>/outer`
//! (or link there), never outside the test's own temp dir. Where upstream `zip.py`
//! "succeeds" unsafely the expected sam-rs result is a refusal (accepted divergence:
//! upstream extracts outside the destination; sam-rs refuses).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use sam_local::unzip::{extract, unzip, UnzipOptions};
use zip::write::SimpleFileOptions;

enum E<'a> {
    F(&'a str, &'a [u8]),
    L(&'a str, &'a str),
}

fn zip_bytes(entries: &[E]) -> Vec<u8> {
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for e in entries {
        match e {
            E::F(n, d) => {
                w.start_file(*n, SimpleFileOptions::default()).unwrap();
                w.write_all(d).unwrap();
            }
            E::L(n, t) => w.add_symlink(*n, *t, SimpleFileOptions::default()).unwrap(),
        }
    }
    w.finish().unwrap().into_inner()
}

struct Dirs {
    _tmp: tempfile::TempDir,
    outer: PathBuf,
    out: PathBuf,
}

fn dirs() -> Dirs {
    let tmp = tempfile::tempdir().unwrap();
    let outer = fs::canonicalize(tmp.path()).unwrap().join("outer");
    let out = outer.join("out");
    fs::create_dir_all(&out).unwrap();
    Dirs {
        _tmp: tmp,
        outer,
        out,
    }
}

fn run(d: &Dirs, entries: &[E], mount_symlinks: bool) -> Result<(), String> {
    let z = d.outer.join("a.zip");
    fs::write(&z, zip_bytes(entries)).unwrap();
    let r = unzip(&z, &d.out, mount_symlinks).map_err(|e| e.to_string());
    fs::remove_file(&z).unwrap();
    r
}

/// Nothing but `out` in `outer`, and no link left in `out` resolving outside it.
fn contained(d: &Dirs) -> Result<(), String> {
    let extra: Vec<_> = fs::read_dir(&d.outer)
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .filter(|n| n != "out")
        .collect();
    if !extra.is_empty() {
        return Err(format!("written outside: {extra:?}"));
    }
    fn walk(root: &Path, p: &Path) -> Result<(), String> {
        for e in fs::read_dir(p).unwrap().flatten() {
            let m = fs::symlink_metadata(e.path()).unwrap();
            if m.file_type().is_symlink() {
                if let Ok(real) = fs::canonicalize(e.path()) {
                    if !real.starts_with(root) {
                        return Err(format!("{} -> {}", e.path().display(), real.display()));
                    }
                }
            } else if m.is_dir() {
                walk(root, &e.path())?;
            }
        }
        Ok(())
    }
    walk(&d.out, &d.out)
}

fn refused(entries: &[E], mount: bool, msg: &str) {
    let d = dirs();
    let r = run(&d, entries, mount);
    let e = r.expect_err("archive must be refused");
    assert!(e.contains(msg), "{e}");
    contained(&d).unwrap();
}

#[test]
fn chained_symlinks_are_refused() {
    let out = "A symlink points outside the extraction directory";
    // The reviewer's chain, and longer ones that would reach `outer/..`.
    refused(
        &[E::L("a", "."), E::L("a/b", ".."), E::F("b/evil.txt", b"x")],
        false,
        out,
    );
    refused(
        &[
            E::L("a", "."),
            E::L("a/b", "."),
            E::L("a/b/c", ".."),
            E::F("c/evil.txt", b"x"),
        ],
        false,
        out,
    );
    // `d/sub -> ../..` is lexically `out/d/sub/../..` = `out`, but `d -> .`.
    refused(
        &[
            E::L("d", "."),
            E::L("d/sub", "../.."),
            E::F("sub/evil", b"x"),
        ],
        false,
        out,
    );
}

#[test]
fn dangling_then_resolving_is_refused() {
    // `x -> d/../escape` is dangling and lexically inside; `d -> .` then makes it `outer/escape`.
    refused(
        &[E::L("x", "d/../escape"), E::L("d", ".")],
        false,
        "A symlink points outside the extraction directory",
    );
    // The same through a deeper dangling chain completed by a later link.
    refused(
        &[
            E::L("y", "p/s/../../z"),
            E::F("p/keep", b"x"),
            E::L("p/s", "."),
        ],
        false,
        "A symlink points outside the extraction directory",
    );
}

#[test]
fn writes_through_an_escaping_link_are_refused_even_with_mount_symlinks() {
    // --mount-symlinks allows links pointing outside (upstream), never writing through them.
    let d = dirs();
    let r = run(&d, &[E::L("up", ".."), E::F("up/evil.txt", b"x")], true);
    let e = r.expect_err("write through `up -> ..`");
    assert!(
        e.contains("The 'up/evil.txt' is invalid: it goes through a symlink"),
        "{e}"
    );
    assert!(!d.outer.join("evil.txt").exists());
    // A dangling link in the path is refused too (it could be anywhere).
    refused(
        &[E::L("dl", "nowhere"), E::F("dl/x", b"x")],
        true,
        "it goes through a symlink",
    );
}

#[test]
fn dotdot_and_absolute_names_and_links() {
    refused(&[E::L("../l", "x")], false, "The '../l' is invalid");
    refused(&[E::L("/abs", "x")], false, "The '/abs' is invalid");
    refused(
        &[E::L("l", "/etc")],
        false,
        "A symlink has an absolute target which is not allowed",
    );
    refused(
        &[E::L("l", "../out2")],
        false,
        "A symlink points outside the extraction directory",
    );
    let d = dirs();
    run(
        &d,
        &[
            E::F("../../up.txt", b"x"),
            E::F("/abs.txt", b"x"),
            E::F("a/./../b.txt", b"x"),
        ],
        false,
    )
    .unwrap();
    contained(&d).unwrap();
    for f in ["up.txt", "abs.txt", "a/b.txt"] {
        assert!(d.out.join(f).is_file(), "{f}");
    }
}

#[test]
fn links_inside_still_work() {
    // Writing through a link that stays inside lands where it points (upstream parity).
    let d = dirs();
    run(
        &d,
        &[
            E::F("sub/keep", b"k"),
            E::L("in", "sub"),
            E::F("in/x.py", b"x"),
            E::L("self", "."),
            E::F("self/y.py", b"y"),
        ],
        false,
    )
    .unwrap();
    contained(&d).unwrap();
    assert_eq!(fs::read(d.out.join("sub/x.py")).unwrap(), b"x");
    assert_eq!(fs::read(d.out.join("y.py")).unwrap(), b"y");
    // With --mount-symlinks a link may point outside (upstream).
    let d = dirs();
    run(&d, &[E::L("etc", "/etc")], true).unwrap();
    assert_eq!(fs::read_link(d.out.join("etc")).unwrap(), Path::new("/etc"));
}

#[test]
fn a_file_entry_replaces_a_link_instead_of_writing_through_it() {
    let d = dirs();
    let victim = d.outer.join("victim.txt");
    fs::write(&victim, b"original").unwrap();
    run(
        &d,
        &[
            E::L("f", victim.to_str().unwrap()),
            E::F("./f", b"overwritten"),
        ],
        true,
    )
    .unwrap();
    assert_eq!(fs::read(&victim).unwrap(), b"original");
    assert_eq!(fs::read(d.out.join("f")).unwrap(), b"overwritten");
    assert!(!fs::symlink_metadata(d.out.join("f"))
        .unwrap()
        .file_type()
        .is_symlink());
}

#[test]
fn zip_bomb_is_refused() {
    // 4 MiB of zeros deflates to a few KiB; a 1 MiB cap refuses it and leaves no partial file.
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let o = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    w.start_file("small", o).unwrap();
    w.write_all(b"ok").unwrap();
    w.start_file("bomb", o).unwrap();
    w.write_all(&vec![0u8; 4 << 20]).unwrap();
    let bytes = w.finish().unwrap().into_inner();
    assert!(bytes.len() < 64 << 10);
    let d = dirs();
    let opts = UnzipOptions {
        max_bytes: 1 << 20,
        ..UnzipOptions::default()
    };
    let e = extract(std::io::Cursor::new(bytes), &d.out, &opts, "bomb.zip")
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("The content is larger than 1048576 bytes"),
        "{e}"
    );
    assert!(!d.out.join("bomb").exists());
    assert_eq!(
        sam_local::unzip::MAX_UNZIPPED_BYTES,
        250 * 1024 * 1024,
        "Lambda's unzipped quota"
    );
}

#[test]
fn permission_override_applies_to_files_dirs_and_the_root() {
    use std::os::unix::fs::PermissionsExt;
    let d = dirs();
    let opts = UnzipOptions {
        permission: Some(0o700),
        ..UnzipOptions::default()
    };
    let bytes = zip_bytes(&[E::F("p/f.py", b"x")]);
    extract(std::io::Cursor::new(bytes), &d.out, &opts, "p.zip").unwrap();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&d.out.join("p/f.py")), 0o700);
    assert_eq!(mode(&d.out), 0o700);
}
