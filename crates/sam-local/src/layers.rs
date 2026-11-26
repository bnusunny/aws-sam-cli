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
    let bytes = fetch(&uri).await?;
    // `click.progressbar` on a non-terminal prints its label once, to stdout.
    {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "Downloading {layer_arn}");
        let _ = out.flush();
    }
    unzip(&bytes, path, mount_symlinks)
}

/// `requests.get(uri, verify=AWS_CA_BUNDLE or True)`: HTTPS trusts the system roots, or only
/// the `AWS_CA_BUNDLE` PEM bundle when it is set (as `verify=<path>`).
///
/// shortcut: one HTTP/1.1 GET with no redirects or proxies (S3 presigned URLs need neither);
/// add them if a layer source ever does.
async fn fetch(uri: &str) -> Result<Vec<u8>, LocalError> {
    fetch_with(
        uri,
        std::env::var_os("AWS_CA_BUNDLE").filter(|b| !b.is_empty()),
    )
    .await
}

async fn fetch_with(
    uri: &str,
    ca_bundle: Option<std::ffi::OsString>,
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
        get_over(tls, req).await
    } else {
        get_over(tcp, req).await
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
) -> Result<(hyper::StatusCode, Vec<u8>), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use http_body_util::BodyExt;
    let (mut send, conn) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(io)).await?;
    let task = tokio::spawn(conn);
    let resp = send.send_request(req).await?;
    let status = resp.status();
    let body = resp.into_body().collect().await?.to_bytes().to_vec();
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
/// `zipfile.extract` does (`..`, `.` and leading `/` dropped); a symlink is refused when it
/// is absolute or leaves `dir`, unless `mount_symlinks`.
fn unzip(bytes: &[u8], dir: &Path, mount_symlinks: bool) -> Result<(), LocalError> {
    use std::os::unix::fs::PermissionsExt;
    let bad = |m: &str| LocalError::User(format!("Failed to extract file from the zip file. {m}"));
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|e| LocalError::User(format!("File is not a zip file: {e}")))?;
    let mut extracted = false;
    for i in 0..z.len() {
        let mut f = z.by_index(i).map_err(|e| LocalError::User(e.to_string()))?;
        let rel: PathBuf = f
            .name()
            .split('/')
            .filter(|c| !c.is_empty() && *c != "." && *c != "..")
            .collect();
        let target = dir.join(&rel);
        if f.is_symlink() {
            let mut link = String::new();
            f.read_to_string(&mut link)?;
            if !mount_symlinks {
                if Path::new(&link).is_absolute() {
                    tracing::warn!("Use --mount-symlinks to allow symlinks pointing outside the extraction directory.");
                    return Err(bad("A symlink has an absolute target which is not allowed"));
                }
                let t = crate::providers::normpath(&target.parent().unwrap_or(dir).join(&link));
                if !t.starts_with(dir) {
                    tracing::warn!("Symlink pointing outside the extraction directory. Use --mount-symlinks to allow symlinks pointing outside the extraction directory.");
                    return Err(bad("A symlink points outside the extraction directory"));
                }
            }
            if let Some(p) = target.parent() {
                std::fs::create_dir_all(p)?;
            }
            let _ = std::fs::remove_file(&target);
            std::os::unix::fs::symlink(&link, &target)?;
            continue;
        }
        if f.is_dir() || rel.as_os_str().is_empty() {
            std::fs::create_dir_all(&target)?;
        } else {
            if let Some(p) = target.parent() {
                std::fs::create_dir_all(p)?;
            }
            let mut out = std::fs::File::create(&target)?;
            std::io::copy(&mut f, &mut out)?;
        }
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700))?;
        extracted = true;
    }
    if extracted {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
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
        let got = fetch_with(&uri, Some(cert.clone().into_os_string()))
            .await
            .unwrap();
        assert_eq!(got, b"zipX-Amz-Signature=1");
        let other = dir.path().join("other.pem");
        let ck2 = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        std::fs::write(&other, ck2.cert.pem()).unwrap();
        assert!(fetch_with(&uri, Some(other.into_os_string()))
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
        unzip(&good, dir.path(), false).unwrap();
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
        unzip(&evil, dir.path(), false).unwrap();
        assert!(dir.path().join("evil.py").exists());
        assert!(!dir.path().parent().unwrap().join("evil.py").exists());

        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        w.add_symlink("out", "../../etc", zip::write::SimpleFileOptions::default())
            .unwrap();
        let link = w.finish().unwrap().into_inner();
        let e = unzip(&link, dir.path(), false).unwrap_err().to_string();
        assert!(
            e.ends_with("A symlink points outside the extraction directory"),
            "{e}"
        );
    }
}
