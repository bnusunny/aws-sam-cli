//! The Docker side of `sam package` / `sam deploy` for image artifacts: the
//! [`sam_deploy::uploaders::ImageClient`] over the Docker Engine API, as docker-py's
//! `login`, `images.get`, `images.load`, `Image.tag` and `api.push(stream=True,
//! decode=True)` call it (`samcli/lib/package/ecr_uploader.py`).
//!
//! The engine is reached at `DOCKER_HOST` (`unix://...`, default `/var/run/docker.sock`,
//! or a plain `tcp://host:port`, the same daemon bollard uses for the build) with HTTP/1.1, because the push stream's per-layer `id`
//! (which `LogStreamer.stream_progress` keys its cursor movements on) is not in bollard's
//! typed `PushImageInfo`. Registry credentials only travel in the `X-Registry-Auth` header
//! and the `/auth` body; they are never logged.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use base64::Engine as _;
use sam_common::aws::s3::BoxFuture;
use serde_json::{json, Value};

use super::build_image::{LogStreamer, ProgressLine};

/// Where the Docker Engine API listens (`DOCKER_HOST`, as docker-py's `from_env`).
#[derive(Debug, Clone, PartialEq)]
enum Endpoint {
    Unix(PathBuf),
    /// `tcp://host:port` without TLS.
    Tcp(String),
}

/// A connection to the engine.
trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

pub struct DockerImageClient {
    /// `Err`: a `DOCKER_HOST` this client cannot use, reported at the first request (the
    /// same daemon as the build and local paths, never a silent fallback to another one).
    endpoint: Result<Endpoint, String>,
    /// `auth_config` after `login` (base64url JSON for `X-Registry-Auth`).
    auth: Mutex<Option<String>>,
    /// `--no-progressbar`: the push stream is drained without being shown.
    no_progressbar: bool,
}

impl DockerImageClient {
    pub fn new(no_progressbar: bool) -> Self {
        DockerImageClient {
            endpoint: endpoint(
                std::env::var("DOCKER_HOST").ok().as_deref(),
                std::env::var("DOCKER_TLS_VERIFY").ok().as_deref(),
            ),
            auth: Mutex::new(None),
            no_progressbar,
        }
    }
}

/// `DOCKER_HOST` (unset or empty: the default socket) as an [`Endpoint`].
///
/// shortcut: TLS (`DOCKER_TLS_VERIFY`, `https://`) and `ssh://` hosts are refused with a
/// clear error; upgrade when a TLS client is in the workspace.
fn endpoint(host: Option<&str>, tls_verify: Option<&str>) -> Result<Endpoint, String> {
    let host = host.filter(|h| !h.is_empty());
    let Some(h) = host else {
        return Ok(Endpoint::Unix(PathBuf::from("/var/run/docker.sock")));
    };
    if let Some(p) = h.strip_prefix("unix://") {
        return Ok(Endpoint::Unix(PathBuf::from(p)));
    }
    let tls = tls_verify.is_some_and(|v| !v.is_empty());
    match h.strip_prefix("tcp://").or_else(|| h.strip_prefix("http://")) {
        Some(addr) if !tls => Ok(Endpoint::Tcp(addr.trim_end_matches('/').to_owned())),
        _ => Err(format!(
            "sam-rs pushes images over a unix:// or plain tcp:// DOCKER_HOST only (DOCKER_HOST={h}{})",
            if tls { ", DOCKER_TLS_VERIFY set" } else { "" }
        )),
    }
}

/// One engine response: status, and the body as it arrives (one JSON document per line
/// for streaming endpoints).
struct Response {
    status: u16,
    reader: BodyReader,
}

enum BodyReader {
    Chunked(BufReader<Box<dyn Stream>>, Vec<u8>, bool),
    Plain(BufReader<Box<dyn Stream>>),
}

impl BodyReader {
    /// The next chunk of body bytes, `None` at the end.
    fn next_bytes(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        match self {
            BodyReader::Plain(r) => {
                let mut buf = vec![0; 8192];
                let n = r.read(&mut buf)?;
                Ok((n > 0).then(|| {
                    buf.truncate(n);
                    buf
                }))
            }
            BodyReader::Chunked(r, _, done) => {
                if *done {
                    return Ok(None);
                }
                let mut size = String::new();
                if r.read_line(&mut size)? == 0 {
                    *done = true;
                    return Ok(None);
                }
                let n = usize::from_str_radix(size.trim().split(';').next().unwrap_or("0"), 16)
                    .unwrap_or(0);
                if n == 0 {
                    *done = true;
                    return Ok(None);
                }
                let mut chunk = vec![0; n + 2];
                r.read_exact(&mut chunk)?;
                chunk.truncate(n);
                Ok(Some(chunk))
            }
        }
    }

    fn read_all(&mut self) -> std::io::Result<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(b) = self.next_bytes()? {
            out.extend(b);
        }
        Ok(out)
    }

    /// Calls `f` with every complete JSON line of a streaming body.
    fn for_each_json(
        &mut self,
        mut f: impl FnMut(Value) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut pending: Vec<u8> = match self {
            BodyReader::Chunked(_, p, _) => std::mem::take(p),
            BodyReader::Plain(_) => Vec::new(),
        };
        loop {
            while let Some(i) = pending.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = pending.drain(..=i).collect();
                let text = String::from_utf8_lossy(&line);
                let text = text.trim();
                if !text.is_empty() {
                    if let Ok(v) = serde_json::from_str::<Value>(text) {
                        f(v)?;
                    }
                }
            }
            match self.next_bytes().map_err(|e| e.to_string())? {
                Some(b) => pending.extend(b),
                None => break,
            }
        }
        let text = String::from_utf8_lossy(&pending);
        if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
            f(v)?;
        }
        Ok(())
    }
}

fn pct(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

impl DockerImageClient {
    fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: Option<(&str, Vec<u8>)>,
    ) -> Result<Response, String> {
        let aborted = |e: std::io::Error| {
            format!("Error while fetching server API version: ('Connection aborted.', {e})")
        };
        let mut s: Box<dyn Stream> = match self.endpoint.as_ref().map_err(Clone::clone)? {
            Endpoint::Unix(p) => Box::new(UnixStream::connect(p).map_err(aborted)?),
            Endpoint::Tcp(a) => Box::new(std::net::TcpStream::connect(a).map_err(aborted)?),
        };
        let mut head =
            format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        match &body {
            Some((ct, b)) => head.push_str(&format!(
                "Content-Type: {ct}\r\nContent-Length: {}\r\n",
                b.len()
            )),
            None if method == "POST" => head.push_str("Content-Length: 0\r\n"),
            None => {}
        }
        head.push_str("\r\n");
        s.write_all(head.as_bytes()).map_err(|e| e.to_string())?;
        if let Some((_, b)) = body {
            s.write_all(&b).map_err(|e| e.to_string())?;
        }
        let mut r = BufReader::new(s);
        let mut status_line = String::new();
        r.read_line(&mut status_line).map_err(|e| e.to_string())?;
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        let mut chunked = false;
        loop {
            let mut h = String::new();
            r.read_line(&mut h).map_err(|e| e.to_string())?;
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                if k.eq_ignore_ascii_case("transfer-encoding")
                    && v.trim().eq_ignore_ascii_case("chunked")
                {
                    chunked = true;
                }
            }
        }
        let reader = if chunked {
            BodyReader::Chunked(r, Vec::new(), false)
        } else {
            BodyReader::Plain(r)
        };
        Ok(Response { status, reader })
    }

    /// docker-py's `APIError.__str__` for a non-2xx answer.
    fn api_error(&self, mut resp: Response, method_path: &str) -> String {
        let body = resp.reader.read_all().unwrap_or_default();
        let text = String::from_utf8_lossy(&body);
        let explanation = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v["message"].as_str().map(str::to_owned))
            .unwrap_or_else(|| text.trim().to_owned());
        let (kind, reason) = match resp.status {
            400 => ("Client", "Bad Request"),
            401 => ("Client", "Unauthorized"),
            404 => ("Client", "Not Found"),
            409 => ("Client", "Conflict"),
            500 => ("Server", "Internal Server Error"),
            s if s >= 500 => ("Server", "Server Error"),
            _ => ("Client", "Client Error"),
        };
        // docker-py's client is pinned to API 1.35 in sam's container client.
        let version = "1.35";
        format!(
            "{} {kind} Error for http+docker://localhost/v{version}{method_path}: {reason} (\"{explanation}\")",
            resp.status
        )
    }

    pub(crate) fn image_id_blocking(&self, image: &str) -> Result<String, String> {
        let path = format!("/images/{}/json", pct(image));
        let resp = self.request("GET", &path, &[], None)?;
        if resp.status != 200 {
            return Err(self.api_error(resp, &path));
        }
        let mut resp = resp;
        let body = resp.reader.read_all().map_err(|e| e.to_string())?;
        let v: Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
        v["Id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "image inspect without Id".into())
    }

    fn load_blocking(&self, archive: &Path) -> Result<String, String> {
        let data = std::fs::read(archive).map_err(|e| e.to_string())?;
        let path = "/images/load?quiet=0";
        let resp = self.request("POST", path, &[], Some(("application/x-tar", data)))?;
        if resp.status != 200 {
            let e = self.api_error(resp, "/images/load");
            return Err(format!("Failed to load image from archive: {e}"));
        }
        let mut resp = resp;
        let mut loaded: Vec<String> = Vec::new();
        let mut err: Option<String> = None;
        resp.reader.for_each_json(|v| {
            if let Some(e) = v["error"].as_str() {
                err = Some(e.to_owned());
            }
            if let Some(s) = v["stream"].as_str() {
                for prefix in ["Loaded image ID: ", "Loaded image: "] {
                    if let Some(rest) = s.strip_prefix(prefix) {
                        loaded.push(rest.trim().to_owned());
                    }
                }
            }
            Ok(())
        })?;
        if let Some(e) = err {
            return Err(format!("Failed to load image from archive: {e}"));
        }
        match loaded.as_slice() {
            [one] => self.image_id_blocking(one),
            _ => Err(
                "Failed to load image from archive. Archive must represent a single image".into(),
            ),
        }
    }

    fn push_blocking(&self, repository: &str, tag: &str) -> Result<(), String> {
        let auth = self
            .auth
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| base64::engine::general_purpose::URL_SAFE.encode("{}"));
        let path = format!("/images/{}/push?tag={}", pct(repository), pct(tag));
        let resp = self.request("POST", &path, &[("X-Registry-Auth", auth)], None)?;
        if resp.status != 200 {
            return Err(self.api_error(resp, &format!("/images/{}/push", pct(repository))));
        }
        let mut resp = resp;
        // `--no-progressbar` drains the stream into a throwaway buffer (errors still count).
        let mut ls = LogStreamer::new(true);
        let mut quiet = String::new();
        let show = !self.no_progressbar;
        resp.reader.for_each_json(|v| {
            let s = |k: &str| v[k].as_str().unwrap_or("").to_owned();
            let l = ProgressLine {
                id: s("id"),
                status: s("status"),
                stream: s("stream"),
                progress: s("progress"),
                error: s("error"),
            };
            if show {
                ls.entry(&l)
            } else if !l.error.is_empty() {
                Err(l.error)
            } else {
                quiet.push_str(&l.status);
                Ok(())
            }
        })?;
        if show {
            ls.finish();
        }
        Ok(())
    }
}

impl sam_deploy::uploaders::ImageClient for DockerImageClient {
    fn login<'a>(
        &'a self,
        username: &'a str,
        password: &'a str,
        registry: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let body =
                json!({"username": username, "password": password, "serveraddress": registry});
            let resp = self.request(
                "POST",
                "/auth",
                &[],
                Some(("application/json", body.to_string().into_bytes())),
            )?;
            if resp.status != 200 {
                return Err(self.api_error(resp, "/auth"));
            }
            let cfg = json!({"username": username, "password": password});
            *self.auth.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(base64::engine::general_purpose::URL_SAFE.encode(cfg.to_string()));
            Ok(())
        })
    }

    fn load_archive<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move { self.load_blocking(path) })
    }

    fn image_id<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move { self.image_id_blocking(image) })
    }

    fn tag<'a>(
        &'a self,
        image_id: &'a str,
        repository: &'a str,
        tag: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let path = format!(
                "/images/{}/tag?repo={}&tag={}",
                pct(image_id),
                pct(repository),
                pct(tag)
            );
            let resp = self.request("POST", &path, &[], None)?;
            if resp.status != 201 && resp.status != 200 {
                return Err(self.api_error(resp, &format!("/images/{}/tag", pct(image_id))));
            }
            Ok(())
        })
    }

    fn push<'a>(&'a self, repository: &'a str, tag: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move { self.push_blocking(repository, tag) })
    }
}

#[cfg(test)]
mod endpoint_tests {
    use super::*;

    /// Review r8 M8: the push goes to the daemon `DOCKER_HOST` names, never silently to
    /// the default socket.
    #[test]
    fn docker_host_endpoints() {
        let sock = Endpoint::Unix(PathBuf::from("/var/run/docker.sock"));
        assert_eq!(endpoint(None, None), Ok(sock.clone()));
        assert_eq!(endpoint(Some(""), None), Ok(sock));
        assert_eq!(
            endpoint(Some("unix:///run/user/1/docker.sock"), None),
            Ok(Endpoint::Unix(PathBuf::from("/run/user/1/docker.sock")))
        );
        assert_eq!(
            endpoint(Some("tcp://127.0.0.1:2375"), None),
            Ok(Endpoint::Tcp("127.0.0.1:2375".into()))
        );
        assert!(endpoint(Some("tcp://127.0.0.1:2376"), Some("1")).is_err());
        assert!(endpoint(Some("ssh://me@host"), None).is_err());
    }
}
