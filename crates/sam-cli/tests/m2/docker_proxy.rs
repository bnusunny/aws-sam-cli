//! Test-only Docker Engine API proxy that never pulls (r10 W6b).
//!
//! Upstream sam pulls the default build image on every container build it cannot skip
//! (`sync --code --use-container`: the code flow's own `ApplicationBuilder` has
//! `skip_pull_image=False`), and sam-rs does the same, as upstream. A test must never reach a
//! registry, and the product must not change to suit the test, so Docker cases talk to the
//! daemon through this proxy instead: a Unix socket the harness creates per case and passes to
//! BOTH sides as `DOCKER_HOST`.
//!
//! Every request goes to the real daemon unchanged, except:
//! - `POST /images/create?fromImage=...` (a pull): if the image is present locally, the proxy
//!   answers with the daemon's own "Image is up to date" stream (`Pulling from`, `Digest`,
//!   `Status` lines), never contacting the registry; if it is absent, the pull fails with a
//!   404 naming the image. Any other `/images/create` (`fromSrc` import) is refused.
//! - `GET /distribution/<name>/json` (asks the registry for a digest) is refused.
//!
//! Each intercepted request is logged (stderr and [`DockerProxy::intercepted`]). The socket
//! is owner-only (0600, in a 0700 temp dir); there is no TCP listener.
//!
//! The proxy reads HTTP/1.1 requests one at a time per connection (Docker clients do not
//! pipeline), streams request and response bodies by their framing (`Content-Length`,
//! chunked, or until close), and switches to a raw two-way copy once a connection is
//! hijacked (`101 Switching Protocols`, or a raw-stream response without framing: attach,
//! exec start).

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// A running proxy; stopped (and its socket removed) on drop.
pub struct DockerProxy {
    dir: tempfile::TempDir,
    socket: PathBuf,
    log: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    accept: Option<std::thread::JoinHandle<()>>,
}

/// The real daemon's socket: the caller's `unix://` `DOCKER_HOST`, else the default socket.
pub fn daemon_socket() -> Result<PathBuf, String> {
    match std::env::var("DOCKER_HOST").ok().filter(|h| !h.is_empty()) {
        None => Ok(PathBuf::from("/var/run/docker.sock")),
        Some(h) => h
            .strip_prefix("unix://")
            .map(PathBuf::from)
            .ok_or_else(|| format!("the M2 Docker proxy needs a unix:// DOCKER_HOST ({h})")),
    }
}

impl DockerProxy {
    /// Listen on a new owner-only socket and forward to the daemon at `daemon`.
    pub fn start(daemon: &Path) -> io::Result<Self> {
        // Short path (sockaddr_un holds 108 bytes); tempfile creates the dir 0700.
        let dir = tempfile::Builder::new()
            .prefix("m2-dp-")
            .tempdir_in("/tmp")?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        let socket = dir.path().join("docker.sock");
        let listener = UnixListener::bind(&socket)?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        let log = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let accept = {
            let (log, stop, daemon) = (log.clone(), stop.clone(), daemon.to_owned());
            std::thread::spawn(move || {
                for conn in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(conn) = conn else { continue };
                    let (log, daemon) = (log.clone(), daemon.clone());
                    std::thread::spawn(move || {
                        let _ = serve(conn, &daemon, &log);
                    });
                }
            })
        };
        Ok(Self {
            dir,
            socket,
            log,
            stop,
            accept: Some(accept),
        })
    }

    /// `unix://<socket>`, for `DOCKER_HOST`.
    pub fn docker_host(&self) -> String {
        format!("unix://{}", self.socket.display())
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// One line per intercepted request (`pull <image>: ...`).
    pub fn intercepted(&self) -> Vec<String> {
        self.log.lock().map(|l| l.clone()).unwrap_or_default()
    }
}

impl Drop for DockerProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the blocking accept.
        let _ = UnixStream::connect(&self.socket);
        if let Some(t) = self.accept.take() {
            let _ = t.join();
        }
    }
}

/// A request or response head: the start line and the headers, as read.
struct Head {
    start: String,
    headers: Vec<(String, String)>,
    raw: Vec<u8>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    fn has_token(&self, name: &str, token: &str) -> bool {
        self.header(name)
            .is_some_and(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case(token)))
    }
    fn chunked(&self) -> bool {
        self.has_token("transfer-encoding", "chunked")
    }
    fn content_length(&self) -> Option<u64> {
        self.header("content-length")
            .and_then(|v| v.trim().parse().ok())
    }
}

/// Read one head; `None` at a clean EOF before any byte.
fn read_head(r: &mut impl BufRead) -> io::Result<Option<Head>> {
    let mut raw = Vec::new();
    loop {
        let mut line = Vec::new();
        let n = r.read_until(b'\n', &mut line)?;
        if n == 0 {
            if raw.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated head",
            ));
        }
        raw.extend_from_slice(&line);
        if line == b"\r\n" || line == b"\n" {
            break;
        }
        if raw.len() > 1 << 20 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "head too large"));
        }
    }
    let text = String::from_utf8_lossy(&raw).into_owned();
    let mut lines = text.split("\r\n").flat_map(|l| l.split('\n'));
    let start = lines.next().unwrap_or("").to_owned();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect();
    Ok(Some(Head {
        start,
        headers,
        raw,
    }))
}

/// Copy one body framed by `head` from `r` to `w` (chunked: verbatim, through the last chunk
/// and its trailers). `Ok(false)`: no framing, the caller decides (until close).
fn copy_body(head: &Head, r: &mut impl BufRead, w: &mut impl Write) -> io::Result<bool> {
    if head.chunked() {
        loop {
            let mut size_line = Vec::new();
            if r.read_until(b'\n', &mut size_line)? == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "chunk size"));
            }
            w.write_all(&size_line)?;
            let size_text = String::from_utf8_lossy(&size_line);
            let hex = size_text.split(';').next().unwrap_or("").trim();
            let size = u64::from_str_radix(hex, 16)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "chunk size"))?;
            if size == 0 {
                // Trailers, up to the empty line.
                loop {
                    let mut t = Vec::new();
                    if r.read_until(b'\n', &mut t)? == 0 {
                        break;
                    }
                    w.write_all(&t)?;
                    if t == b"\r\n" || t == b"\n" {
                        break;
                    }
                }
                w.flush()?;
                return Ok(true);
            }
            io::copy(&mut r.by_ref().take(size), w)?;
            let mut crlf = Vec::new();
            r.read_until(b'\n', &mut crlf)?;
            w.write_all(&crlf)?;
            w.flush()?;
        }
    }
    if let Some(n) = head.content_length() {
        let copied = io::copy(&mut r.by_ref().take(n), w)?;
        w.flush()?;
        if copied != n {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short body"));
        }
        return Ok(true);
    }
    Ok(false)
}

/// Copy both ways until either side closes (a hijacked connection). Bytes already buffered
/// in the readers go first.
fn splice(
    client: BufReader<UnixStream>,
    mut client_w: UnixStream,
    daemon: BufReader<UnixStream>,
    mut daemon_w: UnixStream,
) {
    let up = std::thread::spawn(move || {
        let mut client = client;
        let _ = io::copy(&mut client, &mut daemon_w);
        let _ = daemon_w.shutdown(std::net::Shutdown::Write);
    });
    let mut daemon = daemon;
    let _ = io::copy(&mut daemon, &mut client_w);
    let _ = client_w.shutdown(std::net::Shutdown::Write);
    let _ = up.join();
}

/// `/v1.44/images/create` → `/images/create` (and the query apart).
fn route(target: &str) -> (String, String) {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let path = match path.strip_prefix("/v") {
        Some(rest)
            if rest.split('/').next().is_some_and(|v| {
                !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.')
            }) =>
        {
            rest.find('/').map_or("/", |i| &rest[i..])
        }
        _ => path,
    };
    (path.to_owned(), query.to_owned())
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                match std::str::from_utf8(&b[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                    .ok_or(())
                {
                    Ok(v) => {
                        out.push(v);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_param(query: &str, name: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|kv| kv.split_once('=').or(Some((kv, ""))))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| percent_decode(v))
}

/// The image reference a pull names: `fromImage` plus `tag` (`latest` when neither has one).
pub fn pull_reference(query: &str) -> Option<String> {
    let from = query_param(query, "fromImage").filter(|f| !f.is_empty())?;
    let tag = query_param(query, "tag").unwrap_or_default();
    let last = from.rsplit('/').next().unwrap_or("");
    Some(if tag.starts_with("sha256:") {
        format!("{from}@{tag}")
    } else if !tag.is_empty() {
        format!("{from}:{tag}")
    } else if last.contains(':') || from.contains('@') {
        from
    } else {
        format!("{from}:latest")
    })
}

/// One request to the daemon on its own connection: (status, body).
fn daemon_get(daemon: &Path, path: &str) -> io::Result<(u16, Vec<u8>)> {
    let mut s = UnixStream::connect(daemon)?;
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n"
    )?;
    let mut r = BufReader::new(s);
    let head = read_head(&mut r)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "no response"))?;
    let status = head
        .start
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let mut body = Vec::new();
    if !copy_body(&head, &mut r, &mut body)? {
        r.read_to_end(&mut body)?;
    } else if head.chunked() {
        body = dechunk(&body);
    }
    Ok((status, body))
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(i) = b.windows(2).position(|w| w == b"\r\n") {
        let size = usize::from_str_radix(
            String::from_utf8_lossy(&b[..i])
                .split(';')
                .next()
                .unwrap_or("")
                .trim(),
            16,
        )
        .unwrap_or(0);
        if size == 0 || b.len() < i + 2 + size {
            break;
        }
        out.extend_from_slice(&b[i + 2..i + 2 + size]);
        b = &b[(i + 4 + size).min(b.len())..];
    }
    out
}

fn json_response(status: &str, lines: &[serde_json::Value]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\nApi-Version: 1.44\r\nContent-Type: application/json\r\nDocker-Experimental: false\r\nOstype: linux\r\nServer: m2-docker-proxy\r\nTransfer-Encoding: chunked\r\n\r\n"
    )
    .into_bytes();
    for l in lines {
        let line = format!("{l}\r\n");
        out.extend_from_slice(format!("{:x}\r\n", line.len()).as_bytes());
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

/// The answer to a pull: Docker's own up-to-date stream when the image is local, else 404.
fn answer_pull(daemon: &Path, query: &str, log: &Mutex<Vec<String>>) -> Vec<u8> {
    let note = |m: String| {
        eprintln!("m2 docker proxy: {m}");
        if let Ok(mut l) = log.lock() {
            l.push(m);
        }
    };
    let Some(reference) = pull_reference(query) else {
        note(format!(
            "refused /images/create?{query} (not a pull of a local image)"
        ));
        return json_response(
            "403 Forbidden",
            &[
                serde_json::json!({"message": "m2 docker proxy: only pulls of local images are answered; tests never pull or import"}),
            ],
        );
    };
    let inspect = daemon_get(daemon, &format!("/images/{reference}/json"));
    match inspect {
        Ok((200, body)) => {
            let from = reference
                .rsplit_once('@')
                .map(|(r, _)| r.to_owned())
                .unwrap_or_else(|| {
                    let (repo, last) = reference.rsplit_once('/').unwrap_or(("", &reference));
                    let name = last.split(':').next().unwrap_or(last);
                    if repo.is_empty() {
                        name.to_owned()
                    } else {
                        format!("{repo}/{name}")
                    }
                });
            let tag = reference
                .strip_prefix(from.as_str())
                .unwrap_or("")
                .trim_start_matches([':', '@'])
                .to_owned();
            let digest = serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| {
                    v["RepoDigests"].as_array().and_then(|ds| {
                        ds.iter()
                            .filter_map(|d| d.as_str())
                            .find_map(|d| d.strip_prefix(&format!("{from}@")).map(str::to_owned))
                    })
                });
            // Docker prints the repository path without the registry host.
            let path = match from.split_once('/') {
                Some((host, rest))
                    if host.contains('.') || host.contains(':') || host == "localhost" =>
                {
                    rest
                }
                _ => from.as_str(),
            };
            let mut lines =
                vec![serde_json::json!({"status": format!("Pulling from {path}"), "id": tag})];
            if let Some(d) = digest {
                lines.push(serde_json::json!({"status": format!("Digest: {d}")}));
            }
            lines.push(serde_json::json!({"status": format!("Status: Image is up to date for {reference}")}));
            note(format!(
                "pull {reference}: present locally, answered without the registry"
            ));
            json_response("200 OK", &lines)
        }
        Ok((status, _)) => {
            note(format!("pull {reference}: refused, not present locally (inspect {status}); tests never pull"));
            json_response(
                "404 Not Found",
                &[
                    serde_json::json!({"message": format!("m2 docker proxy: image {reference} is not present locally and tests never pull it; pre-pull it outside the tests")}),
                ],
            )
        }
        Err(e) => {
            note(format!(
                "pull {reference}: refused, daemon inspect failed: {e}"
            ));
            json_response(
                "500 Internal Server Error",
                &[
                    serde_json::json!({"message": format!("m2 docker proxy: inspect {reference}: {e}")}),
                ],
            )
        }
    }
}

/// Serve one client connection.
fn serve(client: UnixStream, daemon: &Path, log: &Mutex<Vec<String>>) -> io::Result<()> {
    let mut client_w = client.try_clone()?;
    let mut client_r = BufReader::new(client);
    let mut up: Option<(BufReader<UnixStream>, UnixStream)> = None;
    while let Some(req) = read_head(&mut client_r)? {
        let mut parts = req.start.split_whitespace();
        let method = parts.next().unwrap_or("").to_owned();
        let target = parts.next().unwrap_or("").to_owned();
        let (path, query) = route(&target);
        let pull = method == "POST" && path == "/images/create";
        let distribution = method == "GET" && path.starts_with("/distribution/");
        if pull || distribution {
            // Drain the request body (a pull has none; framing tells).
            copy_body(&req, &mut client_r, &mut io::sink())?;
            let resp = if pull {
                answer_pull(daemon, &query, log)
            } else {
                let m = format!("refused {path} (asks the registry); tests never reach a registry");
                eprintln!("m2 docker proxy: {m}");
                if let Ok(mut l) = log.lock() {
                    l.push(m);
                }
                json_response(
                    "403 Forbidden",
                    &[
                        serde_json::json!({"message": "m2 docker proxy: distribution inspect reaches the registry; refused in tests"}),
                    ],
                )
            };
            client_w.write_all(&resp)?;
            client_w.flush()?;
            continue;
        }
        if up.is_none() {
            let s = UnixStream::connect(daemon)?;
            up = Some((BufReader::new(s.try_clone()?), s));
        }
        let (up_r, up_w) = up.as_mut().expect("connected");
        up_w.write_all(&req.raw)?;
        // No framing: no body (a hijack request answers 101 and the rest is raw).
        copy_body(&req, &mut client_r, up_w)?;
        up_w.flush()?;
        let resp = read_head(up_r)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "daemon closed"))?;
        client_w.write_all(&resp.raw)?;
        client_w.flush()?;
        let status: u16 = resp
            .start
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        let no_body =
            method == "HEAD" || (100..200).contains(&status) || status == 204 || status == 304;
        if status == 101 {
            let (up_r, up_w) = up.take().expect("connected");
            splice(client_r, client_w, up_r, up_w);
            return Ok(());
        }
        if no_body {
            continue;
        }
        if !copy_body(&resp, up_r, &mut client_w)? {
            // No framing: a raw stream (attach / exec start without upgrade) or a body that
            // ends at close. Copy both ways until close.
            let (up_r, up_w) = up.take().expect("connected");
            splice(client_r, client_w, up_r, up_w);
            return Ok(());
        }
        if resp.has_token("connection", "close") {
            return Ok(());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// A fake daemon on a Unix socket: records each request start line and answers a few
    /// routes; a pull reaching it is recorded as such (the tests assert it never happens).
    struct FakeDaemon {
        _dir: tempfile::TempDir,
        path: PathBuf,
        seen: Arc<Mutex<Vec<String>>>,
    }

    fn fake_daemon() -> FakeDaemon {
        let dir = tempfile::Builder::new()
            .prefix("m2-fd-")
            .tempdir_in("/tmp")
            .unwrap();
        let path = dir.path().join("d.sock");
        let l = UnixListener::bind(&path).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s2 = seen.clone();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(c) = c else { continue };
                let seen = s2.clone();
                std::thread::spawn(move || {
                    let mut w = c.try_clone().unwrap();
                    let mut r = BufReader::new(c);
                    while let Ok(Some(h)) = read_head(&mut r) {
                        let mut body = Vec::new();
                        copy_body(&h, &mut r, &mut body).unwrap();
                        seen.lock().unwrap().push(format!(
                            "{} {}",
                            h.start,
                            String::from_utf8_lossy(&body)
                        ));
                        let target = h.start.split_whitespace().nth(1).unwrap_or("").to_owned();
                        let (path, _) = route(&target);
                        let resp: Vec<u8> = if path == "/images/present:1/json" {
                            let b = r#"{"Id":"sha256:abc","RepoDigests":["present@sha256:0123"]}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{b}", b.len())
                                .into_bytes()
                        } else if path.starts_with("/images/") && path.ends_with("/json") {
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\n\r\n{}".to_vec()
                        } else if path == "/stream" {
                            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n".to_vec()
                        } else if path == "/attach" {
                            w.write_all(b"HTTP/1.1 101 UPGRADED\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n").unwrap();
                            // Echo raw bytes until close.
                            let _ = io::copy(&mut r, &mut w);
                            return;
                        } else {
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK".to_vec()
                        };
                        w.write_all(&resp).unwrap();
                    }
                });
            }
        });
        FakeDaemon {
            _dir: dir,
            path,
            seen,
        }
    }

    fn exchange(s: &mut UnixStream, req: &str) -> (Head, Vec<u8>) {
        s.write_all(req.as_bytes()).unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let h = read_head(&mut r).unwrap().unwrap();
        let mut body = Vec::new();
        assert!(copy_body(&h, &mut r, &mut body).unwrap());
        let body = if h.chunked() { dechunk(&body) } else { body };
        (h, body)
    }

    #[test]
    fn socket_is_owner_only_and_unix() {
        let d = fake_daemon();
        let p = DockerProxy::start(&d.path).unwrap();
        let mode = std::fs::metadata(p.socket()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = std::fs::metadata(p.socket().parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert!(p.docker_host().starts_with("unix:///tmp/m2-dp-"));
    }

    #[test]
    fn forwards_unchanged_with_keep_alive() {
        let d = fake_daemon();
        let p = DockerProxy::start(&d.path).unwrap();
        let mut s = UnixStream::connect(p.socket()).unwrap();
        let (h, b) = exchange(&mut s, "GET /v1.44/_ping HTTP/1.1\r\nHost: docker\r\n\r\n");
        assert!(h.start.contains("200"));
        assert_eq!(b, b"OK");
        let (_, b) = exchange(
            &mut s,
            "POST /containers/create HTTP/1.1\r\nHost: docker\r\nContent-Length: 4\r\n\r\n{\"a\"",
        );
        assert_eq!(b, b"OK");
        let (_, b) = exchange(&mut s, "GET /stream HTTP/1.1\r\nHost: docker\r\n\r\n");
        assert_eq!(b, b"abcde");
        // Chunked request body forwarded verbatim.
        let (_, b) = exchange(
            &mut s,
            "POST /build HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n",
        );
        assert_eq!(b, b"OK");
        let seen = d.seen.lock().unwrap().clone();
        assert_eq!(seen[0], "GET /v1.44/_ping HTTP/1.1 ");
        assert_eq!(seen[1], "POST /containers/create HTTP/1.1 {\"a\"");
        assert!(seen[3].starts_with("POST /build HTTP/1.1 2\r\nhi\r\n0\r\n\r\n"));
        assert!(p.intercepted().is_empty());
    }

    #[test]
    fn pull_of_a_local_image_is_answered_without_the_daemon_pulling() {
        let d = fake_daemon();
        let p = DockerProxy::start(&d.path).unwrap();
        let mut s = UnixStream::connect(p.socket()).unwrap();
        let (h, b) = exchange(&mut s, "POST /v1.44/images/create?fromImage=present&tag=1 HTTP/1.1\r\nHost: docker\r\nContent-Length: 0\r\n\r\n");
        assert!(h.start.contains("200"), "{}", h.start);
        let lines: Vec<serde_json::Value> = String::from_utf8(b)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["status"], "Pulling from present");
        assert_eq!(lines[1]["status"], "Digest: sha256:0123");
        assert_eq!(
            lines[2]["status"],
            "Status: Image is up to date for present:1"
        );
        // Keep-alive still works after an intercepted request.
        let (_, b) = exchange(&mut s, "GET /_ping HTTP/1.1\r\n\r\n");
        assert_eq!(b, b"OK");
        let seen = d.seen.lock().unwrap().clone();
        assert!(
            seen.iter().all(|l| !l.contains("/images/create")),
            "{seen:?}"
        );
        assert!(seen
            .iter()
            .any(|l| l.starts_with("GET /images/present:1/json")));
        assert_eq!(p.intercepted().len(), 1);
        assert!(p.intercepted()[0].contains("present locally"));
    }

    #[test]
    fn pull_of_an_absent_image_fails_and_never_pulls() {
        let d = fake_daemon();
        let p = DockerProxy::start(&d.path).unwrap();
        let mut s = UnixStream::connect(p.socket()).unwrap();
        let (h, b) = exchange(&mut s, "POST /images/create?fromImage=public.ecr.aws%2Fsam%2Fbuild-x&tag=latest HTTP/1.1\r\n\r\n");
        assert!(h.start.contains("404"));
        assert!(String::from_utf8_lossy(&b)
            .contains("public.ecr.aws/sam/build-x:latest is not present locally"));
        // An import (`fromSrc`) and a distribution inspect are refused too.
        let (h, _) = exchange(
            &mut s,
            "POST /images/create?fromSrc=http%3A%2F%2Fexample.com%2Fx.tar HTTP/1.1\r\n\r\n",
        );
        assert!(h.start.contains("403"));
        let (h, _) = exchange(
            &mut s,
            "GET /v1.44/distribution/public.ecr.aws/x/json HTTP/1.1\r\n\r\n",
        );
        assert!(h.start.contains("403"));
        let seen = d.seen.lock().unwrap().clone();
        assert!(
            seen.iter()
                .all(|l| !l.contains("/images/create") && !l.contains("/distribution/")),
            "{seen:?}"
        );
        assert_eq!(p.intercepted().len(), 3);
    }

    #[test]
    fn hijacked_connection_is_spliced_both_ways() {
        let d = fake_daemon();
        let p = DockerProxy::start(&d.path).unwrap();
        let mut s = UnixStream::connect(p.socket()).unwrap();
        s.write_all(b"POST /attach HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let h = read_head(&mut r).unwrap().unwrap();
        assert!(h.start.contains("101"));
        s.write_all(b"raw-bytes").unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut out = Vec::new();
            r.read_to_end(&mut out).unwrap();
            tx.send(out).unwrap();
        });
        let out = rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        assert_eq!(out, b"raw-bytes");
    }

    #[test]
    fn pull_references() {
        assert_eq!(
            pull_reference("fromImage=a%2Fb&tag=1").as_deref(),
            Some("a/b:1")
        );
        assert_eq!(pull_reference("fromImage=a").as_deref(), Some("a:latest"));
        assert_eq!(
            pull_reference("fromImage=localhost:5000/a").as_deref(),
            Some("localhost:5000/a:latest")
        );
        assert_eq!(
            pull_reference("fromImage=a&tag=sha256:00").as_deref(),
            Some("a@sha256:00")
        );
        assert_eq!(pull_reference("fromSrc=-"), None);
        assert_eq!(
            route("/v1.44/images/create?x=1"),
            ("/images/create".into(), "x=1".into())
        );
        assert_eq!(
            route("/images/json"),
            ("/images/json".into(), String::new())
        );
        assert_eq!(percent_decode("a%2Fb%3"), "a/b%3");
    }
}
