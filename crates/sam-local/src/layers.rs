//! Layers referenced by ARN (`samcli/local/layers/layer_downloader.py`,
//! `samcli/local/lambdafn/remote_files.py`): `GetLayerVersion` gives a download URL, the zip
//! is unpacked into the layer cache (`--layer-cache-basedir`, default
//! `~/.aws-sam/layers-pkg`) under `<name>-<version>-<sha256(arn)[:10]>`, and reused while
//! its `.locks/<name>.downloading.status` says `completed`.
//!
//! sam-local never calls AWS itself: the caller passes a [`LayerFetcher`] that runs
//! `GetLayerVersion` with its session and returns `Content.Location`.

use std::future::Future;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::providers::LayerVersion;
use crate::LocalError;

/// Largest layer zip downloaded, and largest total it may unpack to: Lambda's 250 MB
/// unzipped layer quota (a zip is never larger than its content). sam-rs limit; upstream
/// reads any size.
pub const MAX_LAYER_BYTES: u64 = 250 * 1024 * 1024;

type FetchFuture = Pin<Box<dyn Future<Output = Result<String, LocalError>> + Send>>;

/// `LayerDownloader._fetch_layer_uri`: `(layer ARN without version, version)` ->
/// `Content.Location`. Errors are already upstream's messages (`<arn> was not found.`,
/// `Layers require credentials to download the layers locally.`).
#[derive(Clone)]
pub struct LayerFetcher(pub Arc<dyn Fn(String, i64) -> FetchFuture + Send + Sync>);

impl std::fmt::Debug for LayerFetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LayerFetcher")
    }
}

/// `get_default_layer_cache_dir`: `<app dir>/layers-pkg`.
pub fn default_cache_dir() -> PathBuf {
    let app = std::env::var_os("__SAM_CLI_APP_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".aws-sam")))
        .unwrap_or_else(|| PathBuf::from(".aws-sam"));
    app.join("layers-pkg")
}

/// `LayerVersion._compute_layer_name` / `_compute_layer_version` for an ARN:
/// `(layer ARN without version, version, cache name)`.
pub fn parse_arn(arn: &str) -> Result<(String, i64, String), LocalError> {
    let invalid = || LocalError::User(format!("{arn} is an Invalid Layer Arn."));
    let mut parts = arn.rsplitn(3, ':');
    let (Some(version), Some(name), Some(_)) = (parts.next(), parts.next(), parts.next()) else {
        return Err(invalid());
    };
    // The name becomes a directory under the cache: allow only Lambda's layer-name
    // characters, so an ARN from a template parameter (`layer:../../x:1`) cannot leave it.
    // Upstream joins it unchecked; such a name is not a valid layer anyway.
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(invalid());
    }
    let v: i64 = version.parse().map_err(|_| invalid())?;
    let layer_arn = arn.rsplit_once(':').map(|(a, _)| a).unwrap_or(arn);
    let hash = hex::encode(Sha256::digest(arn.as_bytes()));
    Ok((
        layer_arn.to_owned(),
        v,
        format!("{name}-{version}-{}", &hash[..10]),
    ))
}

/// `FileLock`'s file name for a resource.
fn safe_name(name: &str) -> String {
    name.replace([':', '/'], "_")
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn status_file(cache: &Path, name: &str) -> PathBuf {
    cache
        .join(".locks")
        .join(format!("{}.downloading.status", safe_name(name)))
}

fn set_status(cache: &Path, name: &str, status: &str) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let _ = std::fs::write(status_file(cache, name), format!("{status}\n{now}"));
}

/// `_is_layer_cached`: the directory exists and the last download completed (no status file
/// counts as completed, as upstream's backward compatibility).
fn is_cached(cache: &Path, name: &str) -> bool {
    if !cache.join(name).exists() {
        return false;
    }
    match std::fs::read_to_string(status_file(cache, name)) {
        Ok(s) => s.lines().next() == Some("completed"),
        Err(_) => true,
    }
}

/// `LayerDownloader.download_all`: local layers as they are (logged), ARN layers downloaded
/// into `cache` (or reused) and returned with their cache name as `arn` and their cache
/// directory as `codeuri`, which is how the image build names them.
pub async fn download_all(
    layers: &[LayerVersion],
    cache: &Path,
    force: bool,
    fetcher: Option<&LayerFetcher>,
    mount_symlinks: bool,
) -> Result<Vec<LayerVersion>, LocalError> {
    // `layer_cache` creates the cache (0700) whenever layers are resolved.
    create_dir_0700(cache)?;
    let mut out = Vec::with_capacity(layers.len());
    for l in layers {
        if l.is_defined_within_template() {
            tracing::info!("{} is a local Layer in the template", l.arn);
            out.push(l.clone());
            continue;
        }
        let (layer_arn, version, name) = parse_arn(&l.arn)?;
        let path = absolute(&cache.join(&name));
        let mut resolved = l.clone();
        resolved.arn = name.clone();
        resolved.codeuri = Some(path.to_string_lossy().into_owned());
        if is_cached(cache, &name) && !force {
            tracing::info!("{} is already cached. Skipping download", l.arn);
            out.push(resolved);
            continue;
        }
        std::fs::create_dir_all(cache.join(".locks"))?;
        set_status(cache, &name, "in_progress");
        let r = download_one(&layer_arn, version, &path, fetcher, mount_symlinks).await;
        set_status(cache, &name, if r.is_ok() { "completed" } else { "failed" });
        r?;
        out.push(resolved);
    }
    Ok(out)
}

async fn download_one(
    layer_arn: &str,
    version: i64,
    path: &Path,
    fetcher: Option<&LayerFetcher>,
    mount_symlinks: bool,
) -> Result<(), LocalError> {
    create_dir_0700(path)?;
    let fetcher = fetcher.ok_or_else(|| {
        LocalError::User("Layers require credentials to download the layers locally.".into())
    })?;
    let uri = (fetcher.0)(layer_arn.to_owned(), version).await?;
    let bytes = fetch(&uri, MAX_LAYER_BYTES).await?;
    // `click.progressbar` on a non-terminal prints its label once, to stdout.
    {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "Downloading {layer_arn}");
        let _ = out.flush();
    }
    unzip(&bytes, path, mount_symlinks, MAX_LAYER_BYTES)
}

/// `requests.get(uri, verify=AWS_CA_BUNDLE or True)`: HTTPS trusts the system roots, or only
/// the `AWS_CA_BUNDLE` PEM bundle when it is set (as `verify=<path>`).
///
/// shortcut: one HTTP/1.1 GET with no redirects or proxies (S3 presigned URLs need neither);
/// add them if a layer source ever does.
async fn fetch(uri: &str, max: u64) -> Result<Vec<u8>, LocalError> {
    fetch_with(
        uri,
        std::env::var_os("AWS_CA_BUNDLE").filter(|b| !b.is_empty()),
        max,
    )
    .await
}

/// [`fetch`] with an explicit CA bundle; a body over `max` bytes is refused (checked against
/// `Content-Length` first, then while reading).
async fn fetch_with(
    uri: &str,
    ca_bundle: Option<std::ffi::OsString>,
    max: u64,
) -> Result<Vec<u8>, LocalError> {
    let err = |e: &dyn std::fmt::Display| {
        LocalError::User(format!("Could not download the layer from {uri}: {e}"))
    };
    let url = reqwest::Url::parse(uri).map_err(|e| err(&e))?;
    let https = match url.scheme() {
        "https" => true,
        "http" => false,
        other => return Err(err(&format!("unsupported scheme {other}"))),
    };
    let host = url.host_str().ok_or_else(|| err(&"no host"))?.to_owned();
    let port = url
        .port_or_known_default()
        .unwrap_or(if https { 443 } else { 80 });
    let mut target = url.path().to_owned();
    if let Some(q) = url.query() {
        target.push('?');
        target.push_str(q);
    }
    let authority = match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.clone(),
    };
    let req = hyper::Request::get(target)
        .header(hyper::header::HOST, authority)
        .body(http_body_util::Empty::<hyper::body::Bytes>::new())
        .map_err(|e| err(&e))?;
    let tcp = tokio::net::TcpStream::connect((host.trim_matches(['[', ']']), port))
        .await
        .map_err(|e| err(&e))?;
    let (status, body) = if https {
        let name = rustls_pki_types::ServerName::try_from(host.trim_matches(['[', ']']).to_owned())
            .map_err(|e| err(&e))?;
        let tls = tokio_rustls::TlsConnector::from(tls_client_config(ca_bundle)?)
            .connect(name, tcp)
            .await
            .map_err(|e| err(&e))?;
        get_over(tls, req, max).await
    } else {
        get_over(tcp, req, max).await
    }
    .map_err(|e| err(&e))?;
    if !status.is_success() {
        return Err(err(&format!("HTTP status {status}")));
    }
    Ok(body)
}

async fn get_over<S>(
    io: S,
    req: hyper::Request<http_body_util::Empty<hyper::body::Bytes>>,
    max: u64,
) -> Result<(hyper::StatusCode, Vec<u8>), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use http_body_util::BodyExt;
    let too_big = || format!("the layer is larger than {max} bytes");
    let (mut send, conn) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(io)).await?;
    let task = tokio::spawn(conn);
    let resp = send.send_request(req).await?;
    let status = resp.status();
    let declared = resp
        .headers()
        .get(hyper::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > max) {
        task.abort();
        return Err(too_big().into());
    }
    let limited = http_body_util::Limited::new(resp.into_body(), max as usize);
    let body = match limited.collect().await {
        Ok(b) => b.to_bytes().to_vec(),
        Err(e) if e.is::<http_body_util::LengthLimitError>() => {
            task.abort();
            return Err(too_big().into());
        }
        Err(e) => {
            task.abort();
            return Err(e);
        }
    };
    task.abort();
    Ok((status, body))
}

fn tls_client_config(
    ca_bundle: Option<std::ffi::OsString>,
) -> Result<Arc<rustls::ClientConfig>, LocalError> {
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::CertificateDer;
    let mut roots = rustls::RootCertStore::empty();
    match ca_bundle {
        Some(bundle) => {
            let certs = CertificateDer::pem_file_iter(&bundle)
                .and_then(|i| i.collect::<Result<Vec<_>, _>>())
                .map_err(|e| LocalError::User(format!("AWS_CA_BUNDLE: {e}")))?;
            roots.add_parsable_certificates(certs);
        }
        None => {
            roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        }
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| LocalError::User(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// `samcli.local.lambdafn.zip.unzip(..., permission=0o700)`: every extracted file and
/// directory, and `dir` itself, ends with mode 0700. Member names are sanitized as Python's
/// `zipfile.extract` does (`..`, `.` and leading `/` dropped), so nothing is written outside
/// `dir`. The content may unpack to at most `max` bytes (zip bombs).
///
/// Symlinks (sam-rs deviation, stricter than upstream): a link with an absolute target, or
/// one that resolves outside `dir`, is refused even with `--mount-symlinks` (upstream allows
/// those with the flag; the image build follows links, so one out of the layer would copy
/// host files into the image). No entry may be written through an earlier link, and after
/// extraction every link that resolves must still resolve inside `dir` (link chains).
fn unzip(bytes: &[u8], dir: &Path, mount_symlinks: bool, max: u64) -> Result<(), LocalError> {
    use std::os::unix::fs::PermissionsExt;
    let bad = |m: &str| LocalError::User(format!("Failed to extract file from the zip file. {m}"));
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|e| LocalError::User(format!("File is not a zip file: {e}")))?;
    std::fs::create_dir_all(dir)?;
    let root = std::fs::canonicalize(dir)?;
    let mut written: u64 = 0;
    let mut extracted = false;
    let mut links = Vec::new();
    for i in 0..z.len() {
        let mut f = z.by_index(i).map_err(|e| LocalError::User(e.to_string()))?;
        let rel: PathBuf = f
            .name()
            .split(['/', '\\'])
            .filter(|c| !c.is_empty() && *c != "." && *c != "..")
            .collect();
        if through_link(&root, &rel) {
            return Err(bad(&format!(
                "The '{}' is invalid: it goes through a symlink",
                f.name()
            )));
        }
        let target = root.join(&rel);
        if f.is_symlink() {
            let mut link = String::new();
            (&mut f).take(4096).read_to_string(&mut link)?;
            if Path::new(&link).is_absolute() {
                if mount_symlinks {
                    tracing::warn!("sam-rs does not extract layer symlinks pointing outside the layer directory, even with --mount-symlinks.");
                } else {
                    tracing::warn!("Use --mount-symlinks to allow symlinks pointing outside the extraction directory.");
                }
                return Err(bad("A symlink has an absolute target which is not allowed"));
            }
            let parent = target.parent().unwrap_or(&root);
            let lexical = crate::providers::normpath(&parent.join(&link));
            let rel_parent = parent.strip_prefix(&root).unwrap_or(Path::new(""));
            let via_link = through_link(&root, &rel_parent.join(&link));
            if !lexical.starts_with(&root) || via_link {
                tracing::warn!("Symlink pointing outside the extraction directory. Use --mount-symlinks to allow symlinks pointing outside the extraction directory.");
                return Err(bad("A symlink points outside the extraction directory"));
            }
            std::fs::create_dir_all(parent)?;
            let _ = std::fs::remove_file(&target);
            std::os::unix::fs::symlink(&link, &target)?;
            let via = rel_parent.join(&link);
            links.push((target, via));
            continue;
        }
        if f.is_dir() || rel.as_os_str().is_empty() {
            std::fs::create_dir_all(&target)?;
        } else {
            if let Some(p) = target.parent() {
                std::fs::create_dir_all(p)?;
            }
            // A link at the target itself is replaced, never written through.
            let _ = std::fs::symlink_metadata(&target)
                .ok()
                .filter(|m| m.file_type().is_symlink())
                .map(|_| std::fs::remove_file(&target));
            let mut out = std::fs::File::create(&target)?;
            let n = std::io::copy(&mut (&mut f).take(max - written + 1), &mut out)?;
            written += n;
            if written > max {
                drop(out);
                let _ = std::fs::remove_file(&target);
                return Err(bad(&format!("The content is larger than {max} bytes")));
            }
        }
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700))?;
        extracted = true;
    }
    for (l, via) in &links {
        // A dangling link does not canonicalize: re-check its path through the links
        // written after it (review r10 W5 F1).
        let out = std::fs::canonicalize(l).is_ok_and(|real| !real.starts_with(&root))
            || through_link(&root, via);
        if out {
            for (l, _) in &links {
                let _ = std::fs::remove_file(l);
            }
            return Err(bad("A symlink points outside the extraction directory"));
        }
    }
    if extracted {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Whether some proper prefix of `rel` under `root` is a symlink (an entry would be written,
/// or a link would resolve, through it).
fn through_link(root: &Path, rel: &Path) -> bool {
    let mut p = root.to_path_buf();
    let comps: Vec<_> = rel.components().collect();
    for c in comps.iter().take(comps.len().saturating_sub(1)) {
        match c {
            std::path::Component::Normal(n) => p.push(n),
            std::path::Component::ParentDir => {
                p.pop();
            }
            _ => continue,
        }
        if std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
            return true;
        }
    }
    false
}

fn create_dir_0700(p: &Path) -> Result<(), LocalError> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)?;
    Ok(())
}

fn absolute(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arn_names_match_upstream() {
        let (arn, v, name) =
            parse_arn("arn:aws:lambda:us-east-1:123456789012:layer:shared:1").unwrap();
        assert_eq!(arn, "arn:aws:lambda:us-east-1:123456789012:layer:shared");
        assert_eq!(v, 1);
        // Recorded from Python sam (local-invoke/layer-arn-download).
        assert_eq!(name, "shared-1-ac12adb7cb");
        assert!(parse_arn("nope").is_err());
        assert!(parse_arn("arn:aws:lambda:us-east-1:1:layer:x:latest").is_err());
        // Review r10/w5 F7: the name must not walk out of the cache dir.
        for bad in ["../../x", "..", "a/b", "", "a.b"] {
            let arn = format!("arn:aws:lambda:us-east-1:1:layer:{bad}:1");
            let e = parse_arn(&arn).unwrap_err().to_string();
            assert_eq!(e, format!("{arn} is an Invalid Layer Arn."));
        }
        assert!(parse_arn("arn:aws:lambda:us-east-1:1:layer:My_layer-2:3").is_ok());
        assert_eq!(
            safe_name("a:b/c d"),
            "a_b_c_d",
            "FileLock replaces : / and anything outside [\\w-_.]"
        );
    }

    /// HTTPS download trusting only the given bundle (a certificate generated here); a
    /// server it does not trust is refused.
    #[tokio::test]
    async fn https_download_uses_the_ca_bundle() {
        use crate::http_server::{self, Request, Response};
        let dir = tempfile::tempdir().unwrap();
        let ck = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let (cert, key) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
        std::fs::write(&cert, ck.cert.pem()).unwrap();
        std::fs::write(&key, ck.signing_key.serialize_pem()).unwrap();
        let l = http_server::bind("127.0.0.1", 0).await.unwrap();
        let port = l.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let srv = tokio::spawn(http_server::serve_with(
            l,
            Some(http_server::load_tls(&cert, &key).unwrap()),
            |r: Request| async move {
                Response::new(200, format!("zip{}", r.query.unwrap_or_default()))
            },
            async {
                let _ = rx.await;
            },
        ));
        let uri = format!("https://127.0.0.1:{port}/layer.zip?X-Amz-Signature=1");
        let got = fetch_with(&uri, Some(cert.clone().into_os_string()), 1024)
            .await
            .unwrap();
        assert_eq!(got, b"zipX-Amz-Signature=1");
        // Over the cap: refused (Content-Length says 20 bytes).
        let e = fetch_with(&uri, Some(cert.clone().into_os_string()), 10)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("larger than 10 bytes"), "{e}");
        let other = dir.path().join("other.pem");
        let ck2 = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        std::fs::write(&other, ck2.cert.pem()).unwrap();
        assert!(fetch_with(&uri, Some(other.into_os_string()), 1024)
            .await
            .is_err());
        tx.send(()).unwrap();
        srv.await.unwrap().unwrap();
    }

    #[test]
    fn unzip_sets_0700_and_sanitizes_names() {
        use std::os::unix::fs::PermissionsExt;
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let o = zip::write::SimpleFileOptions::default().unix_permissions(0o444);
        w.start_file("python/m.py", o).unwrap();
        w.write_all(b"X = 1\n").unwrap();
        let good = w.finish().unwrap().into_inner();
        let dir = tempfile::tempdir().unwrap();
        unzip(&good, dir.path(), false, MAX_LAYER_BYTES).unwrap();
        let p = dir.path().join("python/m.py");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "X = 1\n");
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        w.start_file("../evil.py", zip::write::SimpleFileOptions::default())
            .unwrap();
        let evil = w.finish().unwrap().into_inner();
        unzip(&evil, dir.path(), false, MAX_LAYER_BYTES).unwrap();
        assert!(dir.path().join("evil.py").exists());
        assert!(!dir.path().parent().unwrap().join("evil.py").exists());

        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        w.add_symlink("out", "../../etc", zip::write::SimpleFileOptions::default())
            .unwrap();
        let link = w.finish().unwrap().into_inner();
        // Refused with and without --mount-symlinks (sam-rs is stricter than upstream).
        for mount in [false, true] {
            let e = unzip(&link, dir.path(), mount, MAX_LAYER_BYTES)
                .unwrap_err()
                .to_string();
            assert!(
                e.ends_with("A symlink points outside the extraction directory"),
                "{e}"
            );
        }
    }

    fn zip_of(entries: &[(&str, Option<&str>, &[u8])]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let o = zip::write::SimpleFileOptions::default();
        for (name, link, body) in entries {
            match link {
                Some(t) => w.add_symlink(*name, *t, o).unwrap(),
                None => {
                    w.start_file(*name, o).unwrap();
                    w.write_all(body).unwrap();
                }
            }
        }
        w.finish().unwrap().into_inner()
    }

    /// Zip-slip through symlinks: absolute names stay inside, absolute link targets, link
    /// chains and writes through an earlier link are refused; nothing lands outside.
    #[test]
    fn unzip_never_escapes_the_layer_dir() {
        let outer = tempfile::tempdir().unwrap();
        let dir = outer.path().join("layer");
        let outside = |n: &str| outer.path().join(n).exists();

        unzip(
            &zip_of(&[("/abs.py", None, b"x")]),
            &dir,
            false,
            MAX_LAYER_BYTES,
        )
        .unwrap();
        assert!(dir.join("abs.py").exists());

        for (case, mount) in [
            (vec![("etc", Some("/etc"), &b""[..])], true),
            // `d` -> `.` is inside, `e` -> `d/..` is lexically inside but really the parent.
            (
                vec![("d", Some("."), &b""[..]), ("e", Some("d/.."), b"")],
                false,
            ),
            // The chain in the other order: caught by the final resolve pass.
            (
                vec![("e2", Some("d2/.."), &b""[..]), ("d2", Some("."), b"")],
                false,
            ),
            // A file written through an earlier (inside) link that points at `..`'s target.
            (
                vec![
                    ("up", Some("sub"), &b""[..]),
                    ("up/../../slip.py", None, b"x"),
                ],
                false,
            ),
            (
                vec![("in", Some("."), &b""[..]), ("in/x.py", None, b"x")],
                false,
            ),
        ] {
            let d = outer
                .path()
                .join(format!("l{}", case.len() + mount as usize));
            let _ = std::fs::remove_dir_all(&d);
            let r = unzip(&zip_of(&case), &d, mount, MAX_LAYER_BYTES);
            let escaped = std::fs::read_dir(&d)
                .into_iter()
                .flatten()
                .flatten()
                .any(|e| {
                    std::fs::canonicalize(e.path())
                        .is_ok_and(|p| !p.starts_with(std::fs::canonicalize(&d).unwrap()))
                });
            let names: Vec<_> = case.iter().map(|c| c.0).collect();
            assert!(r.is_err(), "{names:?} was accepted");
            assert!(!escaped, "{names:?} left a link out of the layer");
        }
        assert!(!outside("slip.py") && !outside("x.py"));
    }

    /// Review r10 W5: adversarial zips. Every one is refused or stays inside the layer dir,
    /// with and without --mount-symlinks.
    #[test]
    fn review_adversarial_zips_stay_inside() {
        let outer = tempfile::tempdir().unwrap();
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap();
        type Entries<'a> = Vec<(&'a str, Option<&'a str>, &'a [u8])>;
        let cases: Vec<(&str, Entries)> = vec![
            ("dotdot", vec![("../../../slip.py", None, b"x")]),
            ("dotdot-mid", vec![("a/../../slip.py", None, b"x")]),
            ("absolute", vec![("/tmp/../slip.py", None, b"x")]),
            ("backslash", vec![("..\\..\\slip.py", None, b"x")]),
            ("link-dotdot", vec![("l", Some("../.."), b"")]),
            ("link-abs", vec![("l", Some("/"), b"")]),
            (
                "link-then-file",
                vec![("l", Some("../"), b""), ("l/slip.py", None, b"x")],
            ),
            (
                "file-through-inside-link",
                vec![("d", Some("sub"), b""), ("d/../../slip.py", None, b"x")],
            ),
        ];
        for mount in [false, true] {
            for (name, entries) in &cases {
                let d = outer.path().join(format!("{name}-{mount}"));
                let _ = unzip(&zip_of(entries), &d, mount, MAX_LAYER_BYTES);
                if d.exists() {
                    for e in walk(&d) {
                        if let Ok(real) = std::fs::canonicalize(&e) {
                            assert!(
                                real.starts_with(canon(&d)),
                                "{name}: {} escapes",
                                e.display()
                            );
                        }
                    }
                }
            }
        }
        assert!(!outer.path().join("slip.py").exists());
        assert!(!outer.path().parent().unwrap().join("slip.py").exists());
    }

    fn walk(d: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                out.extend(walk(&p));
            }
            out.push(p);
        }
        out
    }

    /// Review r10 W5: a deflate bomb (64 MiB of zeros, ~64 KiB compressed) against a 1 MiB
    /// cap is refused while unpacking, and the partial file is removed.
    #[test]
    fn review_zip_bomb_is_refused() {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let o = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        w.start_file("bomb.bin", o).unwrap();
        let chunk = vec![0u8; 1 << 20];
        for _ in 0..64 {
            w.write_all(&chunk).unwrap();
        }
        let z = w.finish().unwrap().into_inner();
        assert!(z.len() < 1 << 20, "compressed {}", z.len());
        let dir = tempfile::tempdir().unwrap();
        let e = unzip(&z, dir.path(), false, 1 << 20)
            .unwrap_err()
            .to_string();
        assert!(e.contains("larger than 1048576 bytes"), "{e}");
        assert!(!dir.path().join("bomb.bin").exists());
    }

    /// Review r10 W5 finding: a link chain whose final target does not exist (dangling) is
    /// not caught by the final `canonicalize` pass. `a/b/B -> C/../../q` is lexically
    /// inside (root/a/q) and `C` is not a link yet when `B` is written; `a/b/C -> ../..`
    /// (root) is inside too. Together `B` resolves to `<root>/../../q`, outside the layer.
    /// The image build follows symlinks (`docker.rs` `follow_symlinks(true)`), and the
    /// cached layer is never re-validated, so once that path exists its content is copied
    /// into the image.
    #[test]
    fn review_dangling_link_chain_escapes() {
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("cache").join("layer");
        let z = zip_of(&[
            ("a/b/B", Some("C/../../q"), b""),
            ("a/b/C", Some("../.."), b""),
        ]);
        let r = unzip(&z, &root, false, MAX_LAYER_BYTES);
        // Create the outside target after extraction (another layer, a later file).
        std::fs::write(outer.path().join("q"), "host secret").unwrap();
        let leaked = std::fs::read_to_string(root.join("a/b/B")).ok();
        assert!(
            r.is_err() && leaked.is_none(),
            "accepted: {r:?}, a/b/B reads {leaked:?} from outside the layer"
        );
    }

    #[test]
    fn unzip_caps_the_unpacked_size() {
        let dir = tempfile::tempdir().unwrap();
        let big = vec![0u8; 4096];
        let z = zip_of(&[("a.bin", None, &big), ("b.bin", None, &big)]);
        let e = unzip(&z, dir.path(), false, 6000).unwrap_err().to_string();
        assert!(e.contains("larger than 6000 bytes"), "{e}");
        unzip(&z, &dir.path().join("ok"), false, 8192).unwrap();
    }
}
