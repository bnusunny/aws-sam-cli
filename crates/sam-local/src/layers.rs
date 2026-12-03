//! Layers referenced by ARN (`samcli/local/layers/layer_downloader.py`,
//! `samcli/local/lambdafn/remote_files.py`): `GetLayerVersion` gives a download URL, the zip
//! is unpacked into the layer cache (`--layer-cache-basedir`, default
//! `~/.aws-sam/layers-pkg`) under `<name>-<version>-<sha256(arn)[:10]>`, and reused while
//! its `.locks/<name>.downloading.status` says `completed`.
//!
//! sam-local never calls AWS itself: the caller passes a [`LayerFetcher`] that runs
//! `GetLayerVersion` with its session and returns `Content.Location`.

use std::ffi::OsString;
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::LocalError;
use sam_providers::LayerVersion;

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
    cache_dir_from(
        std::env::var_os("__SAM_CLI_APP_DIR"),
        std::env::var_os("HOME"),
    )
}

/// [`default_cache_dir`] for given `__SAM_CLI_APP_DIR` and `HOME` values. An empty value
/// counts as unset: an empty app dir would put the cache under the cwd (upstream's layer
/// cache never reads `__SAM_CLI_APP_DIR`, so falling through to `HOME` is its path).
fn cache_dir_from(app_dir: Option<OsString>, home: Option<OsString>) -> PathBuf {
    let set = |v: Option<OsString>| v.filter(|v| !v.is_empty()).map(PathBuf::from);
    set(app_dir)
        .or_else(|| set(home).map(|h| h.join(".aws-sam")))
        .unwrap_or_else(|| PathBuf::from(".aws-sam"))
        .join("layers-pkg")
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
        DOWNLOAD_TIMEOUT,
    )
    .await
}

/// Connect and read timeout of a layer download (r24 F07): the 100 s `sam init` uses for its
/// downloads (`requests.get(url, timeout=100)`). The connect timeout covers the TCP connect
/// and the TLS handshake; the read timeout is the longest wait for the response head or for
/// the next piece of the body, as `requests`' read timeout, so a large layer on a slow but
/// moving link still downloads. Upstream sets none (`remote_files.py`, `requests.get(uri,
/// stream=True)`), so a stalled server hung `sam local` forever.
const DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(100);

/// [`fetch`] with an explicit CA bundle and timeout; a body over `max` bytes is refused
/// (checked against `Content-Length` first, then while reading).
async fn fetch_with(
    uri: &str,
    ca_bundle: Option<std::ffi::OsString>,
    max: u64,
    timeout: std::time::Duration,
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
    let secs = timeout.as_secs();
    let connect_timed_out = || {
        err(&format!(
            "Connection to {host} timed out. (connect timeout={secs})"
        ))
    };
    let tcp = tokio::time::timeout(
        timeout,
        tokio::net::TcpStream::connect((host.trim_matches(['[', ']']), port)),
    )
    .await
    .map_err(|_| connect_timed_out())?
    .map_err(|e| err(&e))?;
    let (status, body) = if https {
        let name = rustls_pki_types::ServerName::try_from(host.trim_matches(['[', ']']).to_owned())
            .map_err(|e| err(&e))?;
        let tls = tokio::time::timeout(
            timeout,
            tokio_rustls::TlsConnector::from(tls_client_config(ca_bundle)?).connect(name, tcp),
        )
        .await
        .map_err(|_| connect_timed_out())?
        .map_err(|e| err(&e))?;
        get_over(tls, req, max, timeout).await
    } else {
        get_over(tcp, req, max, timeout).await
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
    timeout: std::time::Duration,
) -> Result<(hyper::StatusCode, Vec<u8>), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use http_body_util::BodyExt;
    let too_big = || format!("the layer is larger than {max} bytes");
    let read_timed_out = || format!("Read timed out. (read timeout={})", timeout.as_secs());
    let (mut send, conn) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(io)).await?;
    let task = tokio::spawn(conn);
    let Ok(resp) = tokio::time::timeout(timeout, send.send_request(req)).await else {
        task.abort();
        return Err(read_timed_out().into());
    };
    let resp = resp?;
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
    let mut limited = http_body_util::Limited::new(resp.into_body(), max as usize);
    let mut body = Vec::new();
    loop {
        let frame = match tokio::time::timeout(timeout, limited.frame()).await {
            Err(_) => {
                task.abort();
                return Err(read_timed_out().into());
            }
            Ok(None) => break,
            Ok(Some(f)) => f,
        };
        match frame {
            Ok(f) => {
                if let Some(d) = f.data_ref() {
                    body.extend_from_slice(d);
                }
            }
            Err(e) if e.is::<http_body_util::LengthLimitError>() => {
                task.abort();
                return Err(too_big().into());
            }
            Err(e) => {
                task.abort();
                return Err(e);
            }
        }
    }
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

/// `samcli.local.lambdafn.zip.unzip(..., permission=0o700)` through sam-local's one
/// hardened extractor ([`crate::unzip::extract`]: names sanitized as `zipfile.extract`, no
/// entry written through a link leaving `dir`, link chains resolved against the real tree,
/// at most `max` bytes).
///
/// sam-rs deviation (stricter than upstream): layer links must resolve inside `dir` even with
/// `--mount-symlinks` (the image build follows links, so one out of the layer would copy host
/// files into the image).
fn unzip(bytes: &[u8], dir: &Path, mount_symlinks: bool, max: u64) -> Result<(), LocalError> {
    let opts = crate::unzip::UnzipOptions {
        mount_symlinks: false,
        permission: Some(0o700),
        max_bytes: max,
    };
    let r = crate::unzip::extract(std::io::Cursor::new(bytes), dir, &opts, "layer zip");
    if mount_symlinks && r.as_ref().is_err_and(|e| e.to_string().contains("symlink")) {
        tracing::warn!("sam-rs does not extract layer symlinks pointing outside the layer directory, even with --mount-symlinks.");
    }
    r
}

/// Creates `p` (and its parents) with mode 0700 on Unix; on Windows the directory inherits its
/// parent's ACL (under the user profile, the user's own).
fn create_dir_0700(p: &Path) -> Result<(), LocalError> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(p)?;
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
    use std::ffi::OsString;

    #[test]
    fn empty_app_dir_or_home_counts_as_unset() {
        let f = |a: Option<&str>, h: Option<&str>| {
            super::cache_dir_from(a.map(OsString::from), h.map(OsString::from))
        };
        let p = std::path::PathBuf::from;
        assert_eq!(f(Some("/a"), Some("/h")), p("/a/layers-pkg"));
        assert_eq!(f(Some(""), Some("/h")), p("/h/.aws-sam/layers-pkg"));
        assert_eq!(f(None, Some("/h")), p("/h/.aws-sam/layers-pkg"));
        assert_eq!(f(Some(""), Some("")), p(".aws-sam/layers-pkg"));
        assert_eq!(f(None, None), p(".aws-sam/layers-pkg"));
    }

    use super::*;

    #[cfg(unix)]
    #[test]
    fn create_dir_0700_makes_private_dirs() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let leaf = dir.path().join("a/b");
        create_dir_0700(&leaf).unwrap();
        for p in [dir.path().join("a"), leaf.clone()] {
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode & !0o700, 0, "{}: {mode:o}", p.display());
            assert_eq!(mode & 0o700, 0o700, "{}: {mode:o}", p.display());
        }
        create_dir_0700(&leaf).unwrap();
    }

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
        let got = fetch_with(
            &uri,
            Some(cert.clone().into_os_string()),
            1024,
            DOWNLOAD_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(got, b"zipX-Amz-Signature=1");
        // Over the cap: refused (Content-Length says 20 bytes).
        let e = fetch_with(
            &uri,
            Some(cert.clone().into_os_string()),
            10,
            DOWNLOAD_TIMEOUT,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(e.contains("larger than 10 bytes"), "{e}");
        let other = dir.path().join("other.pem");
        let ck2 = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        std::fs::write(&other, ck2.cert.pem()).unwrap();
        assert!(
            fetch_with(&uri, Some(other.into_os_string()), 1024, DOWNLOAD_TIMEOUT)
                .await
                .is_err()
        );
        tx.send(()).unwrap();
        srv.await.unwrap().unwrap();
    }

    /// r24 F07: a server that accepts and then stalls (before the TLS handshake, before the
    /// response head, or in the middle of the body) fails the download with requests' timeout
    /// texts instead of hanging.
    #[tokio::test]
    async fn stalled_layer_download_times_out() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let t = std::time::Duration::from_millis(300);
        for (scheme, reply) in [
            ("https", None),
            ("http", None),
            (
                "http",
                Some(&b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nzip"[..]),
            ),
        ] {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = l.local_addr().unwrap().port();
            let srv = tokio::spawn(async move {
                let (mut s, _) = l.accept().await.unwrap();
                if let Some(r) = reply {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf).await;
                    s.write_all(r).await.unwrap();
                }
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                drop(s);
            });
            let uri = format!("{scheme}://127.0.0.1:{port}/layer.zip");
            let started = std::time::Instant::now();
            let e = fetch_with(&uri, None, 1024, t)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "{e}"
            );
            let want = if scheme == "https" {
                "Connection to 127.0.0.1 timed out. (connect timeout=0)"
            } else {
                "Read timed out. (read timeout=0)"
            };
            assert!(e.contains(want), "{scheme} {reply:?}: {e}");
            srv.abort();
        }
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
        // Writing through a link that stays inside lands where it points (upstream parity).
        let d = outer.path().join("in");
        unzip(
            &zip_of(&[("in", Some("."), b""), ("in/x.py", None, b"x")]),
            &d,
            false,
            MAX_LAYER_BYTES,
        )
        .unwrap();
        assert!(d.join("x.py").is_file() && !outside("x.py"));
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
