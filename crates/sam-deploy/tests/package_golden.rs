//! Parity with upstream `sam package` (1.174.1) on upstream's own package test templates
//! (`tests/integration/testdata/package/*`), read in place from the upstream checkout.
//!
//! Goldens in `tests/golden/package/` were produced by `tests/oracle/package_oracle.py`,
//! which runs upstream's packaging code with stubbed S3/ECR/Docker (no AWS). For every
//! template this test checks, byte for byte:
//! * the packaged template text (`yaml_dump` output), or the error message;
//! * the uploads (as a multiset): S3 key (`prefix/<md5>[.ext]`) and body size.
//!
//! Body MD5s are compared too and reported; zip bodies depend on directory-read order,
//! which matches Python only on the same file system, so a zip MD5 difference is
//! reported, not failed, unless `PACKAGE_GOLDEN_STRICT_ZIP=1`.
//!
//! Without an upstream checkout (`SAM_UPSTREAM_DIR` or an ancestor `upstream/`) the
//! corpus test prints SKIP.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sam_common::aws::ecr::InMemoryEcr;
use sam_common::aws::s3::{InMemoryS3, S3Call};
use sam_deploy::archive::{self, ZipPermissions};
use sam_deploy::package::{export, Clients, PackageOptions};
use sam_deploy::paths;
use sam_deploy::uploaders::FakeImageClient;
use sam_deploy::Console;

const BUCKET: &str = "sam-rs-bucket";
const PREFIX: &str = "prefix";
const IMAGE_REPO: &str = "123456789012.dkr.ecr.us-east-1.amazonaws.com/sam-rs-repo";
const IMAGE_ID: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/package")
}

fn data_dir() -> Option<PathBuf> {
    let rel = Path::new("aws-sam-cli/tests/integration/testdata/package");
    if let Ok(d) = std::env::var("SAM_UPSTREAM_DIR") {
        return Some(Path::new(&d).join(rel)).filter(|p| p.is_dir());
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .map(|a| a.join("upstream").join(rel))
        .find(|p| p.is_dir())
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

#[tokio::test(flavor = "multi_thread")]
async fn package_matches_upstream_on_its_test_templates() {
    let Some(data) = data_dir() else {
        println!("SKIP: upstream aws-sam-cli not found (set SAM_UPSTREAM_DIR)");
        return;
    };
    let strict_zip = std::env::var("PACKAGE_GOLDEN_STRICT_ZIP").is_ok_and(|v| v == "1");
    let mut names: Vec<String> = std::fs::read_dir(golden_dir())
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
    assert!(!names.is_empty(), "no goldens");
    let (mut pass, mut zip_md5_diff) = (0, 0);
    let mut failures = Vec::new();
    for name in &names {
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
        let opts = PackageOptions {
            template_file: name.clone(),
            s3_bucket: Some(BUCKET.into()),
            s3_prefix: Some(PREFIX.into()),
            image_repository: Some(IMAGE_REPO.into()),
            no_progressbar: true,
            cwd: Some(paths::path_str(&data)),
            ..PackageOptions::default()
        };
        let console = Console::capture([]);
        let got = export(&opts, &clients, Some(BUCKET.into()), &console).await;
        let base = golden_dir().join(name);
        let want_yaml = std::fs::read_to_string(base.with_file_name(format!("{name}.yaml"))).ok();
        let want_err = std::fs::read_to_string(base.with_file_name(format!("{name}.error"))).ok();
        let want_uploads = parse_uploads(
            &std::fs::read_to_string(base.with_file_name(format!("{name}.uploads"))).unwrap(),
        );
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
            (Err(e), _, Some(m)) if e.to_string() == *m => {}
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
                        zip_md5_diff += 1;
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
            pass += 1;
        } else {
            failures.push(format!("{name}:\n{}", problems.join("\n")));
        }
    }
    println!(
        "package parity: PASS {pass} / {} (zip bodies with a different MD5: {zip_md5_diff})",
        names.len()
    );
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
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
