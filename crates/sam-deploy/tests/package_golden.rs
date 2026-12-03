//! Parity with upstream `sam package` (1.174.1) on two corpora:
//! * upstream's own package test templates (`tests/integration/testdata/package/*`),
//!   read in place from the upstream checkout, goldens in `tests/golden/package/`;
//! * the adversarial corpus from the r3/deploy review
//!   (`tests/fixtures/package-adversarial/`: nested stacks, intrinsics, images, layers,
//!   symlinks, non-ASCII paths, YAML scalars, a dangling symlink, plus a generated
//!   70,000-file tree (ZIP64) and a 20 MB incompressible file), packaged under six
//!   prefix / `--use-json` / `--force-upload` variants, goldens in
//!   `tests/golden/package-adversarial/<variant>/`.
//!
//! Goldens were produced by `tests/oracle/package_oracle.py`, which runs upstream's
//! packaging code with stubbed S3/ECR/Docker (no AWS). For every template this test
//! checks, byte for byte:
//! * the packaged template text (`yaml_dump` output), or the error message;
//! * the uploads (as a multiset): S3 key (`prefix/<md5>[.ext]`) and body size.
//!
//! Body MD5s are compared too and reported; zip bodies depend on directory-read order,
//! which matches Python only on the same file system, so a zip MD5 difference is
//! reported, not failed, unless `PACKAGE_GOLDEN_STRICT_ZIP=1`.
//!
//! Without an upstream checkout (`SAM_UPSTREAM_DIR` or an ancestor `upstream/`) the
//! upstream corpus test prints SKIP, and fails under `SAM_RS_STRICT=1`. The adversarial
//! corpus needs nothing outside the crate.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use md5::{Digest, Md5};

use sam_common::aws::ecr::InMemoryEcr;
use sam_common::aws::s3::{InMemoryS3, S3Call};
use sam_common::console::Console;
use sam_deploy::archive::{self, ZipPermissions};
use sam_deploy::package::{export, Clients, PackageOptions};
use sam_deploy::paths;
use sam_deploy::uploaders::FakeImageClient;

const BUCKET: &str = "sam-rs-bucket";
const PREFIX: &str = "prefix";
const IMAGE_REPO: &str = "123456789012.dkr.ecr.us-east-1.amazonaws.com/sam-rs-repo";
const IMAGE_ID: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn crate_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn golden_dir() -> PathBuf {
    crate_dir().join("tests/golden/package")
}

fn data_dir() -> Option<PathBuf> {
    let rel = Path::new("aws-sam-cli/tests/integration/testdata/package");
    if let Ok(d) = std::env::var("SAM_UPSTREAM_DIR") {
        return Some(Path::new(&d).join(rel)).filter(|p| p.is_dir());
    }
    crate_dir()
        .ancestors()
        .map(|a| a.join("upstream").join(rel))
        .find(|p| p.is_dir())
}

/// A test's fixture or tool is missing: print SKIP for a dev run, fail the test when
/// `SAM_RS_STRICT=1` (`make check-strict`), so a missing tool cannot hide a regression.
fn skip(why: &str) {
    if std::env::var_os("SAM_RS_STRICT").is_some_and(|v| v == "1") {
        panic!("SAM_RS_STRICT=1 and {why}");
    }
    eprintln!("SKIP: {why}");
}

#[derive(Debug, PartialEq, Eq)]
struct Upload {
    key: String,
    md5: String,
    size: usize,
}

fn parse_uploads(text: &str) -> Vec<Upload> {
    text.lines()
        .filter(|l| !l.is_empty())
        .map(|l| {
            let mut p = l.split(' ');
            Upload {
                key: p.next().unwrap_or("").into(),
                md5: p.next().unwrap_or("").into(),
                size: p.next().and_then(|s| s.parse().ok()).unwrap_or(0),
            }
        })
        .collect()
}

/// One package run of a corpus: where the templates are, where their goldens are, and
/// the `sam package` options the oracle used.
struct Corpus<'a> {
    data: &'a Path,
    golden: &'a Path,
    prefix: Option<&'a str>,
    use_json: bool,
    force_upload: bool,
    /// The data dir is a temporary copy: goldens spell it `<DATA>`.
    placeholder: bool,
    /// `--language-extensions`.
    language_extensions: bool,
    /// `--parameter-overrides`.
    parameter_overrides: &'a [(&'a str, &'a str)],
}

#[derive(Default)]
struct Outcome {
    pass: usize,
    total: usize,
    zip_md5_diff: usize,
    failures: Vec<String>,
}

/// Names (`<template>`) that have a golden in `dir`.
fn golden_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter_map(|e| {
            e.file_name()
                .to_str()?
                .strip_suffix(".uploads")
                .map(str::to_string)
        })
        .collect();
    names.sort();
    assert!(!names.is_empty(), "no goldens in {}", dir.display());
    names
}

async fn check(c: &Corpus<'_>, names: &[String]) -> Outcome {
    let strict_zip = std::env::var("PACKAGE_GOLDEN_STRICT_ZIP").is_ok_and(|v| v == "1");
    let data_str = paths::path_str(c.data);
    let mut o = Outcome {
        total: names.len(),
        ..Outcome::default()
    };
    for name in names {
        let s3 = Arc::new(InMemoryS3::new("us-east-1").with_bucket(BUCKET));
        let docker = Arc::new(FakeImageClient {
            any_image_id: Some(IMAGE_ID.into()),
            ..FakeImageClient::default()
        });
        let clients = Clients {
            s3: s3.clone(),
            ecr: Some(Arc::new(InMemoryEcr::new())),
            docker: Some(docker),
            cloudformation: None,
            signer: None,
        };
        // A `/` in a template path is spelled `__` in its golden file name.
        let opts = PackageOptions {
            template_file: name.replace("__", "/"),
            language_extensions: c.language_extensions,
            parameter_overrides: c
                .parameter_overrides
                .iter()
                .map(|(k, v)| (k.to_string(), serde_json::Value::String(v.to_string())))
                .collect(),
            s3_bucket: Some(BUCKET.into()),
            s3_prefix: c.prefix.map(str::to_string),
            image_repository: Some(IMAGE_REPO.into()),
            use_json: c.use_json,
            force_upload: c.force_upload,
            no_progressbar: true,
            cwd: Some(data_str.clone()),
            ..PackageOptions::default()
        };
        let console = Console::capture([]);
        let got = export(&opts, &clients, Some(BUCKET.into()), &console)
            .await
            .map_err(|e| {
                let e = e.to_string();
                if c.placeholder {
                    e.replace(&data_str, "<DATA>")
                } else {
                    e
                }
            });
        let read = |ext: &str| std::fs::read_to_string(c.golden.join(format!("{name}{ext}")));
        let want_yaml = read(".yaml").ok();
        let want_err = read(".error").ok();
        let want_uploads = parse_uploads(&read(".uploads").unwrap());
        let got_uploads: Vec<Upload> = s3
            .calls()
            .into_iter()
            .filter_map(|c| match c {
                S3Call::Put(p) => Some(Upload {
                    md5: archive::md5_hex(&p.body),
                    size: p.body.len(),
                    key: p.key,
                }),
                _ => None,
            })
            .collect();
        let mut problems = Vec::new();
        match (&got, &want_yaml, &want_err) {
            (Ok(out), Some(y), _) if out.template_text == *y => {}
            (Ok(out), Some(y), _) => problems.push(first_diff(y, &out.template_text)),
            (Err(e), _, Some(m)) if e == m => {}
            (Err(e), _, Some(m)) => {
                problems.push(format!("error differs:\n  want {m}\n  got  {e}"))
            }
            (Ok(_), None, Some(m)) => problems.push(format!("expected error: {m}")),
            (Err(e), _, None) => problems.push(format!("unexpected error: {e}")),
            (Ok(_), None, None) => problems.push("no golden".into()),
        }
        // Upstream iterates its exporters as a `frozenset` of classes, so the order of
        // uploads within one resource is not defined; compare them as a multiset.
        let (mut got_uploads, mut want_uploads) = (got_uploads, want_uploads);
        got_uploads.sort_by(|a, b| a.key.cmp(&b.key));
        want_uploads.sort_by(|a, b| a.key.cmp(&b.key));
        let keys = |u: &[Upload]| {
            u.iter()
                .map(|x| (x.key.clone(), x.size))
                .collect::<Vec<_>>()
        };
        if keys(&got_uploads) != keys(&want_uploads) {
            problems.push(format!(
                "uploads differ:\n  want {:?}\n  got  {:?}",
                keys(&want_uploads),
                keys(&got_uploads)
            ));
        } else {
            for (g, w) in got_uploads.iter().zip(&want_uploads) {
                if g.md5 != w.md5 {
                    let is_zip = g
                        .key
                        .rsplit('/')
                        .next()
                        .is_some_and(|k| !k.contains('.') || k.ends_with(".zip"));
                    if is_zip && !strict_zip {
                        o.zip_md5_diff += 1;
                    } else {
                        problems.push(format!(
                            "body of {} differs: want md5 {} got {}",
                            g.key, w.md5, g.md5
                        ));
                    }
                }
            }
        }
        if problems.is_empty() {
            o.pass += 1;
        } else {
            o.failures.push(format!("{name}:\n{}", problems.join("\n")));
        }
    }
    o
}

#[tokio::test(flavor = "multi_thread")]
async fn package_matches_upstream_on_its_test_templates() {
    let Some(data) = data_dir() else {
        skip("upstream aws-sam-cli not found (set SAM_UPSTREAM_DIR)");
        return;
    };
    let golden = golden_dir();
    let corpus = Corpus {
        data: &data,
        golden: &golden,
        prefix: Some(PREFIX),
        use_json: false,
        force_upload: false,
        placeholder: false,
        language_extensions: false,
        parameter_overrides: &[],
    };
    let o = check(&corpus, &golden_names(&golden)).await;
    println!(
        "package parity: PASS {} / {} (zip bodies with a different MD5: {})",
        o.pass, o.total, o.zip_md5_diff
    );
    assert!(o.failures.is_empty(), "{}", o.failures.join("\n\n"));
}

/// `package_oracle.py --language-extensions`: `sam package --language-extensions` over
/// every package test template (top level and `<dir>/template.yaml`) and upstream's
/// buildcmd Language Extensions projects.
#[tokio::test(flavor = "multi_thread")]
async fn package_with_language_extensions_matches_upstream() {
    let Some(package) = data_dir() else {
        skip("upstream aws-sam-cli not found (set SAM_UPSTREAM_DIR)");
        return;
    };
    let buildcmd = package.parent().unwrap().join("buildcmd");
    let (mut pass, mut total) = (0, 0);
    let mut failures = Vec::new();
    for (data, sub) in [(package.clone(), "package"), (buildcmd, "buildcmd")] {
        let golden = crate_dir().join("tests/golden/package-langext").join(sub);
        let corpus = Corpus {
            data: &data,
            golden: &golden,
            prefix: Some(PREFIX),
            use_json: false,
            force_upload: false,
            placeholder: false,
            language_extensions: true,
            parameter_overrides: &[],
        };
        let o = check(&corpus, &golden_names(&golden)).await;
        pass += o.pass;
        total += o.total;
        failures.extend(o.failures);
    }
    println!("package --language-extensions parity: PASS {pass} / {total}");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// `package_oracle.py::VARIANTS`: (variant, s3 prefix, use_json, force_upload).
const VARIANTS: [(&str, Option<&str>, bool, bool); 6] = [
    ("base", Some("prefix"), false, false),
    ("noprefix", None, false, false),
    ("deepprefix", Some("a/b/日本"), false, false),
    ("force", Some("prefix"), false, true),
    ("json", Some("prefix"), true, false),
    ("jsonforce", Some("prefix"), true, true),
];

/// Templates the oracle packaged but Rust does not match yet (F7, owned by
/// sam-template's loader); `adversarial_f7_known_failures` pins them.
const KNOWN_FAILURE_PREFIX: &str = "known-";

/// `package_oracle.py::big_blob`: MD5 in counter mode, 20,000,000 bytes.
fn big_blob() -> Vec<u8> {
    let mut out = Vec::with_capacity(20_000_000);
    for i in 0..1_250_000u32 {
        out.extend_from_slice(&Md5::digest(i.to_string().as_bytes()));
    }
    out
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let (src, dst) = (e.path(), to.join(e.file_name()));
        let ft = std::fs::symlink_metadata(&src).unwrap().file_type();
        if ft.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(&src).unwrap(), &dst).unwrap();
        } else if ft.is_dir() {
            copy_tree(&src, &dst);
        } else {
            std::fs::copy(&src, &dst).unwrap();
        }
    }
}

/// `package_oracle.py::prepare_adversarial`: the committed tree plus an empty dir,
/// 70,000 small files and the 20 MB blob. Returns the canonical data dir.
fn prepare_adversarial(tmp: &Path) -> PathBuf {
    let data = tmp.canonicalize().unwrap().join("package");
    copy_tree(
        &crate_dir().join("tests/fixtures/package-adversarial"),
        &data,
    );
    std::fs::create_dir_all(data.join("code/odd/emptydir")).unwrap();
    for i in 0..70_000 {
        let d = data.join(format!("many/d{:03}", i / 1000));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(format!("f{i}.txt")), i.to_string()).unwrap();
    }
    std::fs::create_dir_all(data.join("big")).unwrap();
    std::fs::write(data.join("big/blob.bin"), big_blob()).unwrap();
    std::fs::write(data.join("big/app.py"), "def h(e,c): pass\n").unwrap();
    data
}

fn adversarial_golden(variant: &str) -> PathBuf {
    crate_dir()
        .join("tests/golden/package-adversarial")
        .join(variant)
}

#[tokio::test(flavor = "multi_thread")]
async fn package_matches_upstream_on_adversarial_corpus() {
    let tmp = tempfile::tempdir().unwrap();
    let data = prepare_adversarial(tmp.path());
    let mut failures = Vec::new();
    for (variant, prefix, use_json, force_upload) in VARIANTS {
        let golden = adversarial_golden(variant);
        let names: Vec<String> = golden_names(&golden)
            .into_iter()
            .filter(|n| !n.starts_with(KNOWN_FAILURE_PREFIX))
            .collect();
        let corpus = Corpus {
            data: &data,
            golden: &golden,
            prefix,
            use_json,
            force_upload,
            placeholder: true,
            language_extensions: false,
            parameter_overrides: &[],
        };
        let o = check(&corpus, &names).await;
        println!(
            "adversarial package parity [{variant}]: PASS {} / {} (zip bodies with a different MD5: {})",
            o.pass, o.total, o.zip_md5_diff
        );
        failures.extend(o.failures.into_iter().map(|f| format!("[{variant}] {f}")));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Expected failure, F7 (review-r3-deploy.md): the shared sam-template loader rejects
/// `.inf`/`.nan` and re-quotes non-string mapping keys where upstream dumps them as
/// they were. When this test fails because a template now matches, F7 is fixed: drop
/// the `known-` prefix from the fixture and regenerate the goldens.
#[tokio::test(flavor = "multi_thread")]
async fn adversarial_f7_known_failures() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().canonicalize().unwrap().join("package");
    copy_tree(
        &crate_dir().join("tests/fixtures/package-adversarial"),
        &data,
    );
    let golden = adversarial_golden("base");
    let corpus = Corpus {
        data: &data,
        golden: &golden,
        prefix: Some(PREFIX),
        use_json: false,
        force_upload: false,
        placeholder: true,
        language_extensions: false,
        parameter_overrides: &[],
    };
    for name in ["known-f7-nonfinite.yaml", "known-f7-keys.yaml"] {
        let o = check(&corpus, &[name.to_string()]).await;
        assert_eq!(o.pass, 0, "{name} now matches upstream: F7 fixed?");
        println!("expected failure {}", o.failures.join("\n"));
    }
}

fn first_diff(want: &str, got: &str) -> String {
    for (i, (w, g)) in want.lines().zip(got.lines()).enumerate() {
        if w != g {
            return format!(
                "template differs at line {}:\n  want {w:?}\n  got  {g:?}",
                i + 1
            );
        }
    }
    format!(
        "template differs in length: want {} lines, got {}",
        want.lines().count(),
        got.lines().count()
    )
}

/// The fixed tree `package_oracle.py::make_tree` zips: one file and at most one
/// subdirectory per directory, so the walk order is the same on every file system.
fn make_tree(root: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(root.join("pkg/sub")).unwrap();
    let files: [(&str, Vec<u8>, u32); 3] = [
        (
            "app.py",
            b"def handler(event, context):\n    return {'statusCode': 200}\n".to_vec(),
            0o644,
        ),
        (
            "pkg/requirements.txt",
            b"requests==2.31.0\n".repeat(50),
            0o600,
        ),
        ("pkg/sub/run.sh", b"#!/bin/sh\necho hi\n".to_vec(), 0o755),
    ];
    for (rel, data, mode) in files {
        let p = root.join(rel);
        std::fs::write(&p, data).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    }
}

/// Golden: CPython `zipfile` output of `make_zip_with_lambda_permissions` / `make_zip`
/// and `dir_checksum` on the same tree, byte for byte.
#[test]
fn zip_bytes_match_python_zipfile() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    make_tree(&src);
    let src = paths::path_str(&src);
    let lambda = archive::make_zip(&src, ZipPermissions::Lambda).unwrap();
    let plain = archive::make_zip(&src, ZipPermissions::Plain).unwrap();
    assert_eq!(
        lambda,
        std::fs::read(golden_dir().join("zip-tree-lambda.zip")).unwrap()
    );
    assert_eq!(
        plain,
        std::fs::read(golden_dir().join("zip-tree-plain.zip")).unwrap()
    );
    let md5 = std::fs::read_to_string(golden_dir().join("zip-tree.md5")).unwrap();
    assert_eq!(archive::dir_checksum(&src).unwrap(), md5.trim());
    // Determinism: a second run is identical.
    assert_eq!(
        lambda,
        archive::make_zip(&src, ZipPermissions::Lambda).unwrap()
    );
}

/// Reviewer: `tests/review/review_package_oracle.py` over `tests/fixtures/review-langext`
/// (parameter-ref collections, nested loops with layers, invalid mapping keys, static
/// shared CodeUri, `&{}` keys with `Fn::Sub` CodeUri, state machines, Globals CodeUri).
#[tokio::test(flavor = "multi_thread")]
async fn review_package_with_language_extensions_matches_upstream() {
    let data = crate_dir().join("tests/fixtures/review-langext");
    let golden = crate_dir().join("tests/golden/review-langext");
    let corpus = Corpus {
        data: &data,
        golden: &golden,
        prefix: Some(PREFIX),
        use_json: false,
        force_upload: false,
        placeholder: false,
        language_extensions: true,
        parameter_overrides: &[],
    };
    let o = check(&corpus, &golden_names(&golden)).await;
    println!(
        "review package --language-extensions parity: PASS {} / {} (zip bodies with a different MD5: {})",
        o.pass, o.total, o.zip_md5_diff
    );
    assert!(o.failures.is_empty(), "{}", o.failures.join("\n\n"));
}

/// F7: `tests/review/review_package_overrides_oracle.py`, `sam package
/// --language-extensions --parameter-overrides Names=beta` on a `!Ref Names` loop. The
/// override, not the `alpha,beta` default, decides the collection
/// (`package_context.py:266-270`).
#[tokio::test(flavor = "multi_thread")]
async fn package_with_language_extensions_and_parameter_overrides_matches_upstream() {
    let data = crate_dir().join("tests/fixtures/review-langext");
    let golden = crate_dir().join("tests/golden/review-langext-overrides");
    let corpus = Corpus {
        data: &data,
        golden: &golden,
        prefix: Some(PREFIX),
        use_json: false,
        force_upload: false,
        placeholder: false,
        language_extensions: true,
        parameter_overrides: &[("Names", "beta")],
    };
    let names = golden_names(&golden);
    assert_eq!(names, ["pkg-param-coll.yaml"]);
    let o = check(&corpus, &names).await;
    assert!(o.failures.is_empty(), "{}", o.failures.join("\n\n"));
}
