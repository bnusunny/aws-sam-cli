//! Test-only Docker Engine API proxy that never pulls (r10 W6b).
//!
//! Upstream sam pulls the default build image on every container build it cannot skip
//! (`sync --code --use-container`: the code flow's own `ApplicationBuilder` has
//! `skip_pull_image=False`), and sam-rs does the same, as upstream. A test must never reach a
//! registry, and the product must not change to suit the test, so Docker cases talk to the
//! daemon through this proxy instead: a Unix socket the harness creates per case and passes to
//! BOTH sides as `DOCKER_HOST`.
//!
//! Routes are matched the way the daemon's router sees them: percent-decoded, cleaned
//! (`//`, `.`, `..`) and without the `/vX.Y` prefix ([`route`]). Then ([`gate`]):
//! - `POST /images/create?fromImage=...` (a pull): if the image is present locally for the
//!   requested `platform`, the proxy answers with the daemon's own "Image is up to date"
//!   stream (`Pulling from`, `Digest`, `Status` lines), never contacting the registry; if it
//!   is absent (or only present for another platform), the pull fails with a 404 naming the
//!   image. Any other `/images/create` (`fromSrc` import) is refused.
//! - Refused, because the daemon would reach a registry or the network:
//!   - `POST /build` with `pull` truthy (as the daemon parses it: anything but empty, `0`,
//!     `no`, `false`, `none`) or with `remote` set (the daemon fetches the URL);
//!   - `POST /images/{name}/push`, unless `name` starts with `127.0.0.1:` or `localhost:`
//!     (the harness's own throwaway registry);
//!   - `POST /auth` (a registry login), unless the body's `serveraddress` is such a local
//!     registry (`sam deploy` / `package` log in to the fake's ECR endpoint, which is it);
//!   - `GET /images/search`, `/distribution/*`, `/plugins/*`;
//!   - default-deny: any route family not listed in [`gate`] (`/swarm`, `/services`, ...).
//! - Everything else goes to the real daemon unchanged, byte for byte.
//!
//! A `/build` whose `FROM` image is absent pulls inside the daemon, which no proxy can see;
//! the harness's `docker events` backstop catches that (and any other pull) per case.
//!
//! Each intercepted request is logged (stderr and [`DockerProxy::intercepted`]). The socket
//! is owner-only (0600, in a 0700 temp dir); there is no TCP listener.
//!
//! The proxy reads HTTP/1.1 requests in order per connection (pipelined requests wait in
//! the buffer and are answered in order), forwards `Expect: 100-continue` and interim 1xx
//! heads, streams request and response bodies by their framing (`Content-Length`, chunked,
//! or until close), and switches to a raw two-way copy once a connection is hijacked
//! (`101 Switching Protocols`, or a raw-stream response without framing: attach, exec
//! start).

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
        let daemon = daemon.to_owned();
        Self::listen(move |conn, log| serve(conn, &daemon, log))
    }

    /// r16 F1: the container endpoint of a case that is neither a Docker nor a Finch case. It
    /// answers `GET`/`HEAD /_ping` and `GET /version` itself (a runtime that is up, so the
    /// command gets past runtime selection, as it does with a real daemon) and refuses every
    /// other request with a 403; it never connects to any daemon. Each refusal is logged
    /// ([`DockerProxy::intercepted`]), and the harness fails the case on any.
    pub fn ping_only() -> io::Result<Self> {
        Self::listen(serve_ping_only)
    }

    fn listen(
        handler: impl Fn(UnixStream, &Mutex<Vec<String>>) -> io::Result<()>
            + Send
            + Sync
            + Clone
            + 'static,
    ) -> io::Result<Self> {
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
            let (log, stop) = (log.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut backoff = std::time::Duration::from_millis(1);
                for conn in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let conn = match conn {
                        Ok(c) => {
                            backoff = std::time::Duration::from_millis(1);
                            c
                        }
                        Err(_) => {
                            // A persistent error (EMFILE) must not busy-spin.
                            std::thread::sleep(backoff);
                            backoff = (backoff * 2).min(std::time::Duration::from_secs(1));
                            continue;
                        }
                    };
                    let (log, handler) = (log.clone(), handler.clone());
                    std::thread::spawn(move || {
                        let _ = handler(conn, &log);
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
    /// A response's status code (0 if unparsable).
    fn status(&self) -> u16 {
        self.start
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0)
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

/// The path the daemon's router matches, and the raw query: `/v1.44/images/create` →
/// `/images/create`. The path is percent-decoded (`/images/%63reate` is `/images/create`
/// to the daemon) and cleaned (`//`, `.`, `..`), as Go's router sees it.
fn route(target: &str) -> (String, String) {
    let (raw_path, query) = target.split_once('?').unwrap_or((target, ""));
    let decoded = percent_decode(raw_path, false);
    let mut segs: Vec<&str> = Vec::new();
    for s in decoded.split('/') {
        match s {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            s => segs.push(s),
        }
    }
    if segs.first().is_some_and(|v| {
        v.len() > 1 && v.starts_with('v') && v[1..].chars().all(|c| c.is_ascii_digit() || c == '.')
    }) {
        segs.remove(0);
    }
    (format!("/{}", segs.join("/")), query.to_owned())
}

/// What the proxy does with one request.
#[derive(Debug, PartialEq)]
enum Gate {
    Forward,
    /// `POST /images/create`: answered from local images ([`answer_pull`]).
    Pull,
    /// `POST /auth`: forwarded only for the harness's own registry ([`auth_gate`], body).
    Auth,
    /// Refused with 403; the reason is logged.
    Refuse(String),
}

/// The route gate (see the module doc). `path` comes from [`route`].
fn gate(method: &str, path: &str, query: &str) -> Gate {
    let refuse = |why: &str| Gate::Refuse(format!("{method} {path}: {why}"));
    let first = path.trim_start_matches('/').split('/').next().unwrap_or("");
    match first {
        // Local daemon state only.
        "_ping" | "version" | "info" | "events" | "system" | "containers" | "networks"
        | "volumes" | "exec" | "session" | "grpc" | "commit" => Gate::Forward,
        "build" if path == "/build" => {
            if let Some(v) = query_values(query, "pull").find(|v| truthy(v)) {
                refuse(&format!(
                    "pull={v} makes the daemon pull every FROM image from its registry"
                ))
            } else if query_values(query, "remote").any(|v| !v.is_empty()) {
                refuse("remote= makes the daemon fetch the build context from the network")
            } else {
                Gate::Forward
            }
        }
        "build" => Gate::Forward,
        "images" if path == "/images/create" && method == "POST" => Gate::Pull,
        "images" if path == "/images/search" => refuse("image search asks Docker Hub"),
        "images" if method == "POST" && path.ends_with("/push") => {
            let name = path
                .strip_prefix("/images/")
                .and_then(|p| p.strip_suffix("/push"))
                .unwrap_or("");
            if local_registry(name.split('/').next().unwrap_or("")) && name.contains('/') {
                Gate::Forward
            } else {
                refuse("push to a registry other than the harness's 127.0.0.1 one")
            }
        }
        "images" => Gate::Forward,
        "distribution" => refuse("distribution inspect asks the registry"),
        "auth" if path == "/auth" && method == "POST" => Gate::Auth,
        "auth" => refuse("registry login"),
        "plugins" => refuse("plugins are pulled from / pushed to a registry"),
        _ => refuse("route not known to be local (default-deny)"),
    }
}

/// `127.0.0.1:<port>` or `localhost:<port>`: the harness's throwaway registry.
fn local_registry(host: &str) -> bool {
    ["127.0.0.1:", "localhost:"].iter().any(|h| {
        host.strip_prefix(h)
            .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// `POST /auth` (a registry login; `sam deploy` / `package` log in to the ECR proxy
/// endpoint, which the fake names as the harness's 127.0.0.1 registry): forwarded only when
/// the body's `serveraddress` is that local registry.
fn auth_gate(body: &[u8]) -> Gate {
    let addr = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["serveraddress"].as_str().map(str::to_owned))
        .unwrap_or_default();
    let host = addr
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or("");
    if local_registry(host) {
        Gate::Forward
    } else {
        Gate::Refuse(format!(
            "POST /auth: registry login to {addr:?}, not the harness's 127.0.0.1 registry"
        ))
    }
}

/// The daemon's `httputils.BoolValue`: false only for empty, `0`, `no`, `false`, `none`.
fn truthy(v: &str) -> bool {
    !matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "no" | "false" | "none"
    )
}

/// Percent-decode (`+` is a space in a query, a literal `+` in a path).
fn percent_decode(s: &str, plus_is_space: bool) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' if plus_is_space => out.push(b' '),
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

/// Every value of `name` in `query`, keys and values decoded (`p%75ll=1` is `pull=1`).
fn query_values<'a>(query: &'a str, name: &'a str) -> impl Iterator<Item = String> + 'a {
    query
        .split('&')
        .filter(|kv| !kv.is_empty())
        .map(|kv| kv.split_once('=').unwrap_or((kv, "")))
        .filter(move |(k, _)| percent_decode(k, true) == name)
        .map(|(_, v)| percent_decode(v, true))
}

/// The first value, as the daemon's `FormValue`.
fn query_param(query: &str, name: &str) -> Option<String> {
    query_values(query, name).next()
}

/// `/images/{reference}/json`, the reference percent-encoded so a `?`, `#`, `%` or space
/// cannot select another path.
fn inspect_path(reference: &str) -> String {
    let mut p = String::from("/images/");
    for b in reference.bytes() {
        if b.is_ascii_alphanumeric() || b"._-/:@".contains(&b) {
            p.push(b as char);
        } else {
            p.push_str(&format!("%{b:02X}"));
        }
    }
    p.push_str("/json");
    p
}

/// `(os, arch, variant)` of a `platform` query, normalized as the daemon's `platforms.Parse`.
fn parse_platform(p: &str) -> (String, String, String) {
    let parts: Vec<String> = p
        .split('/')
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    let (os, arch, variant) = match parts.as_slice() {
        [one] if matches!(one.as_str(), "linux" | "windows" | "darwin") => {
            (one.clone(), String::new(), String::new())
        }
        [arch] => ("linux".to_owned(), arch.clone(), String::new()),
        [os, arch] => (os.clone(), arch.clone(), String::new()),
        [os, arch, variant, ..] => (os.clone(), arch.clone(), variant.clone()),
        [] => Default::default(),
    };
    let (arch, variant) = normalize_arch(&arch, &variant);
    (os, arch, variant)
}

fn normalize_arch(arch: &str, variant: &str) -> (String, String) {
    let arch = arch.to_ascii_lowercase();
    let variant = variant.to_ascii_lowercase();
    match arch.as_str() {
        "x86_64" | "x86-64" => ("amd64".into(), String::new()),
        "i386" => ("386".into(), String::new()),
        "aarch64" | "arm64" => (
            "arm64".into(),
            if variant == "v8" {
                String::new()
            } else {
                variant
            },
        ),
        "armhf" => ("arm".into(), "v7".into()),
        "armel" => ("arm".into(), "v6".into()),
        _ => (arch, variant),
    }
}

/// `Some(local)` when the inspected image does not match the requested `platform`.
fn platform_mismatch(platform: &str, inspect: &serde_json::Value) -> Option<String> {
    let (os, arch, variant) = parse_platform(platform);
    let have_os = inspect["Os"].as_str().unwrap_or("").to_ascii_lowercase();
    let (have_arch, have_variant) = normalize_arch(
        inspect["Architecture"].as_str().unwrap_or(""),
        inspect["Variant"].as_str().unwrap_or(""),
    );
    let differs = (!os.is_empty() && os != have_os)
        || (!arch.is_empty() && arch != have_arch)
        || (!variant.is_empty() && variant != have_variant);
    differs.then(|| {
        let v = if have_variant.is_empty() {
            String::new()
        } else {
            format!("/{have_variant}")
        };
        format!("{have_os}/{have_arch}{v}")
    })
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
    let status = head.status();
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
    let inspect = daemon_get(daemon, &inspect_path(&reference));
    let platform = query_param(query, "platform").unwrap_or_default();
    let mismatch = match &inspect {
        Ok((200, body)) if !platform.trim().is_empty() => {
            serde_json::from_slice::<serde_json::Value>(body)
                .ok()
                .and_then(|v| platform_mismatch(&platform, &v))
        }
        _ => None,
    };
    if let Some(local) = mismatch {
        note(format!("pull {reference} (platform {platform}): refused, the local image is {local}; tests never pull"));
        return json_response(
            "404 Not Found",
            &[
                serde_json::json!({"message": format!("m2 docker proxy: image {reference} is present locally only for {local}, not {platform}, and tests never pull it")}),
            ],
        );
    }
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

/// The `/_ping` answer of [`DockerProxy::ping_only`] (the daemon's own headers, fixed values).
const PING_HEAD: &str = "HTTP/1.1 200 OK\r\nApi-Version: 1.44\r\nBuilder-Version: 2\r\nCache-Control: no-cache, no-store, must-revalidate\r\nContent-Type: text/plain; charset=utf-8\r\nDocker-Experimental: false\r\nOstype: linux\r\nPragma: no-cache\r\nContent-Length: 2\r\n\r\n";
/// The `/version` body of [`DockerProxy::ping_only`].
const VERSION_BODY: &str = r#"{"Platform":{"Name":"m2 ping-only endpoint"},"Components":[{"Name":"Engine","Version":"27.0.0"}],"Version":"27.0.0","ApiVersion":"1.44","MinAPIVersion":"1.24","Os":"linux","Arch":"amd64"}"#;

/// Serve one connection of [`DockerProxy::ping_only`]: never reaches a daemon.
fn serve_ping_only(client: UnixStream, log: &Mutex<Vec<String>>) -> io::Result<()> {
    let mut client_w = client.try_clone()?;
    let mut client_r = BufReader::new(client);
    while let Some(req) = read_head(&mut client_r)? {
        let mut parts = req.start.split_whitespace();
        let method = parts.next().unwrap_or("").to_owned();
        let target = parts.next().unwrap_or("").to_owned();
        let (path, _) = route(&target);
        let expect = req.has_token("expect", "100-continue");
        if !expect {
            copy_body(&req, &mut client_r, &mut io::sink())?;
        }
        let resp = match (method.as_str(), path.as_str()) {
            ("GET", "/_ping") => format!("{PING_HEAD}OK").into_bytes(),
            ("HEAD", "/_ping") => PING_HEAD.as_bytes().to_vec(),
            ("GET", "/version") => json_response(
                "200 OK",
                &[serde_json::from_str(VERSION_BODY).expect("version body")],
            ),
            _ => {
                let m = format!(
                    "refused {method} {target}: not a Docker or Finch case, and this endpoint \
                     answers only /_ping and /version (mark the case docker)"
                );
                eprintln!("m2 ping-only endpoint: {m}");
                if let Ok(mut l) = log.lock() {
                    l.push(m.clone());
                }
                json_response(
                    "403 Forbidden",
                    &[serde_json::json!({"message": format!("m2 ping-only endpoint: {m}")})],
                )
            }
        };
        client_w.write_all(&resp)?;
        client_w.flush()?;
        if expect {
            // Answered before the body: the connection cannot be reused.
            return Ok(());
        }
    }
    Ok(())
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
        let mut g = gate(&method, &path, &query);
        // A request body already read from the client (to gate on it), forwarded verbatim.
        let mut pre_body: Option<Vec<u8>> = None;
        if g == Gate::Auth {
            if req.has_token("expect", "100-continue") {
                g = Gate::Refuse("POST /auth with Expect: 100-continue".to_owned());
            } else {
                let mut raw = Vec::new();
                copy_body(&req, &mut client_r, &mut raw)?;
                g = auth_gate(&if req.chunked() {
                    dechunk(&raw)
                } else {
                    raw.clone()
                });
                pre_body = Some(raw);
            }
        }
        if g != Gate::Forward {
            let expect = req.has_token("expect", "100-continue");
            if !expect && pre_body.is_none() {
                // Drain the request body (framing tells; a pull has none).
                copy_body(&req, &mut client_r, &mut io::sink())?;
            }
            let resp = match g {
                Gate::Pull => answer_pull(daemon, &query, log),
                Gate::Refuse(why) => {
                    let m = format!("refused {why}; tests never reach a registry or the network");
                    eprintln!("m2 docker proxy: {m}");
                    if let Ok(mut l) = log.lock() {
                        l.push(m.clone());
                    }
                    json_response(
                        "403 Forbidden",
                        &[serde_json::json!({"message": format!("m2 docker proxy: {m}")})],
                    )
                }
                Gate::Forward | Gate::Auth => unreachable!(),
            };
            client_w.write_all(&resp)?;
            client_w.flush()?;
            if expect {
                // A final answer without `100 Continue`: the client may or may not send
                // the body, so the connection cannot be reused.
                return Ok(());
            }
            continue;
        }
        if up.is_none() {
            let s = UnixStream::connect(daemon)?;
            up = Some((BufReader::new(s.try_clone()?), s));
        }
        let (up_r, up_w) = up.as_mut().expect("connected");
        up_w.write_all(&req.raw)?;
        up_w.flush()?;
        let mut close_after = false;
        let mut resp = if req.has_token("expect", "100-continue") {
            // The client waits for the daemon's `100 Continue` before it sends the body.
            let first = read_head(up_r)?
                .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "daemon closed"))?;
            if first.status() == 100 {
                client_w.write_all(&first.raw)?;
                client_w.flush()?;
                copy_body(&req, &mut client_r, up_w)?;
                up_w.flush()?;
                read_head(up_r)?
                    .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "daemon closed"))?
            } else {
                // Final answer before the body: the body's fate is unknown on both sides.
                close_after = first.status() != 101;
                first
            }
        } else {
            // No framing: no body (a hijack request answers 101 and the rest is raw).
            match pre_body.take() {
                Some(b) => up_w.write_all(&b)?,
                None => {
                    copy_body(&req, &mut client_r, up_w)?;
                }
            }
            up_w.flush()?;
            read_head(up_r)?
                .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "daemon closed"))?
        };
        // Interim 1xx heads (`102`, `103`, a late `100`): forward, then the final one.
        while (100..200).contains(&resp.status()) && resp.status() != 101 {
            client_w.write_all(&resp.raw)?;
            client_w.flush()?;
            resp = read_head(up_r)?
                .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "daemon closed"))?;
        }
        client_w.write_all(&resp.raw)?;
        client_w.flush()?;
        let status = resp.status();
        let no_body = method == "HEAD" || status == 204 || status == 304;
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
        if close_after || resp.has_token("connection", "close") {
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
                        if h.has_token("expect", "100-continue") {
                            w.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
                        }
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
                            let b = r#"{"Id":"sha256:abc","RepoDigests":["present@sha256:0123"],"Os":"linux","Architecture":"amd64"}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{b}", b.len())
                                .into_bytes()
                        } else if path.starts_with("/images/") && path.ends_with("/json") {
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\n\r\n{}".to_vec()
                        } else if path == "/containers/interim" {
                            b"HTTP/1.1 102 Processing\r\n\r\nHTTP/1.1 103 Early Hints\r\nLink: x\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK".to_vec()
                        } else if path == "/containers/stream" {
                            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n".to_vec()
                        } else if path == "/containers/attach" {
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
        let (_, b) = exchange(
            &mut s,
            "GET /containers/stream HTTP/1.1\r\nHost: docker\r\n\r\n",
        );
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
        s.write_all(
            b"POST /containers/attach HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n",
        )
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
        assert_eq!(percent_decode("a%2Fb%3", true), "a/b%3");
        assert_eq!(percent_decode("a+b", true), "a b");
        assert_eq!(percent_decode("a+b", false), "a+b");
    }

    fn gated(method: &str, target: &str) -> Gate {
        let (path, query) = route(target);
        gate(method, &path, &query)
    }

    fn refused(g: Gate) -> bool {
        matches!(g, Gate::Refuse(_))
    }

    #[test]
    fn routes_are_decoded_and_cleaned_as_the_daemon_sees_them() {
        assert_eq!(route("/v1.44/images/%63reate?x").0, "/images/create");
        assert_eq!(route("/images%2Fcreate").0, "/images/create");
        assert_eq!(route("//images/./create").0, "/images/create");
        assert_eq!(
            route("/v1.44/containers/../images/create").0,
            "/images/create"
        );
        assert_eq!(route("/v1.44").0, "/");
        assert_eq!(route("/version").0, "/version");
        for t in [
            "/images/%63reate?fromImage=a",
            "/v1.44/images%2Fcreate?fromImage=a",
            "//v1.44//images/create",
        ] {
            assert_eq!(gated("POST", t), Gate::Pull, "{t}");
        }
    }

    #[test]
    fn build_refused_when_it_would_pull_or_fetch() {
        for q in [
            "pull=1",
            "pull=true",
            "pull=TRUE",
            "pull=yes",
            "pull=%31",
            "p%75ll=1",
            "pull=x",
            "pull=0&pull=1",
            "remote=https%3A%2F%2Fexample.com%2Fctx.tar",
            "remote=git%40example.com%3Ax.git",
            "t=a&r%65mote=x",
        ] {
            assert!(refused(gated("POST", &format!("/v1.44/build?{q}"))), "{q}");
        }
        for q in [
            "",
            "pull=",
            "pull=0",
            "pull=false",
            "pull=No",
            "pull=none",
            "remote=",
            "t=a&rm=1",
        ] {
            assert_eq!(
                gated("POST", &format!("/v1.44/build?{q}")),
                Gate::Forward,
                "{q}"
            );
        }
        assert_eq!(gated("POST", "/build/prune"), Gate::Forward);
    }

    #[test]
    fn registry_routes_are_refused_and_local_ones_forwarded() {
        for (m, t) in [
            ("GET", "/auth"),
            ("POST", "/plugins/pull?remote=x"),
            ("POST", "/plugins/x/upgrade"),
            ("POST", "/plugins/x/push"),
            ("GET", "/plugins/privileges?remote=x"),
            ("POST", "/images/public.ecr.aws/x/push?tag=1"),
            ("POST", "/images/docker.io%2Fx/push"),
            ("POST", "/images/127.0.0.1.evil.com:5000/x/push"),
            ("POST", "/images/localhost:5000x/x/push"),
            ("POST", "/images/push"),
            ("GET", "/images/search?term=x"),
            ("GET", "/distribution/x/json"),
            ("POST", "/swarm/init"),
            ("POST", "/services/create"),
            ("GET", "/no-such-family"),
        ] {
            assert!(refused(gated(m, t)), "{m} {t}");
        }
        for (m, t) in [
            ("POST", "/v1.44/images/127.0.0.1:5000/m2-x/push?tag=1"),
            ("POST", "/images/localhost:5000/a/b/push"),
            ("GET", "/_ping"),
            ("HEAD", "/_ping"),
            ("GET", "/v1.44/version"),
            ("GET", "/events?filters=x"),
            ("POST", "/containers/create?name=x"),
            ("POST", "/containers/abc/attach?stream=1"),
            ("POST", "/exec/abc/start"),
            ("GET", "/images/json"),
            (
                "GET",
                "/images/public.ecr.aws/sam/build-python3.12:latest/json",
            ),
            ("POST", "/images/a/tag?repo=b"),
            ("DELETE", "/images/foo/push"),
            ("POST", "/images/load"),
            ("GET", "/networks"),
            ("GET", "/volumes"),
            ("POST", "/session"),
            ("POST", "/grpc"),
            ("GET", "/system/df"),
            ("POST", "/commit?container=x"),
        ] {
            assert_eq!(gated(m, t), Gate::Forward, "{m} {t}");
        }
    }

    #[test]
    fn refused_routes_never_reach_the_daemon() {
        let d = fake_daemon();
        let p = DockerProxy::start(&d.path).unwrap();
        let mut s = UnixStream::connect(p.socket()).unwrap();
        for req in [
            "POST /v1.44/build?pull=1 HTTP/1.1\r\nContent-Length: 3\r\n\r\ntar",
            "POST /build?remote=http%3A%2F%2Fx HTTP/1.1\r\nContent-Length: 0\r\n\r\n",
            "POST /auth HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}",
            "POST /auth HTTP/1.1\r\nContent-Length: 51\r\n\r\n{\"serveraddress\":\"https://x.dkr.ecr.amazonaws.com\"}",
            "POST /plugins/pull?remote=x HTTP/1.1\r\n\r\n",
            "POST /images/docker.io/x/push HTTP/1.1\r\n\r\n",
            "POST /images/%63reate?fromSrc=- HTTP/1.1\r\n\r\n",
        ] {
            let (h, b) = exchange(&mut s, req);
            assert!(h.start.contains("403"), "{req}: {}", h.start);
            assert!(String::from_utf8_lossy(&b).contains("m2 docker proxy"));
        }
        // A login to the local registry, a local push and a no-pull build go through;
        // keep-alive survives the refusals.
        let login = r#"{"username":"AWS","password":"p","serveraddress":"https://127.0.0.1:5000"}"#;
        let (_, b) = exchange(
            &mut s,
            &format!(
                "POST /v1.44/auth HTTP/1.1\r\nContent-Length: {}\r\n\r\n{login}",
                login.len()
            ),
        );
        assert_eq!(b, b"OK");
        let (_, b) = exchange(
            &mut s,
            "POST /images/127.0.0.1:5000/x/push HTTP/1.1\r\nContent-Length: 0\r\n\r\n",
        );
        assert_eq!(b, b"OK");
        let (_, b) = exchange(
            &mut s,
            "POST /build?pull=0 HTTP/1.1\r\nContent-Length: 3\r\n\r\ntar",
        );
        assert_eq!(b, b"OK");
        let seen = d.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert_eq!(seen[0], format!("POST /v1.44/auth HTTP/1.1 {login}"));
        assert!(seen[1].starts_with("POST /images/127.0.0.1:5000/x/push"));
        assert!(seen[2].starts_with("POST /build?pull=0"));
        let log = p.intercepted();
        assert_eq!(log.len(), 7, "{log:?}");
        assert!(log.iter().all(|l| l.contains("refused")), "{log:?}");
    }

    #[test]
    fn pull_for_another_platform_is_refused() {
        let d = fake_daemon();
        let p = DockerProxy::start(&d.path).unwrap();
        let mut s = UnixStream::connect(p.socket()).unwrap();
        let (h, b) = exchange(
            &mut s,
            "POST /images/create?fromImage=present&tag=1&platform=linux%2Farm64 HTTP/1.1\r\n\r\n",
        );
        assert!(h.start.contains("404"), "{}", h.start);
        assert!(String::from_utf8_lossy(&b).contains("only for linux/amd64"));
        for ok in ["linux/amd64", "linux/x86_64", "amd64", "linux", ""] {
            let (h, _) = exchange(
                &mut s,
                &format!(
                    "POST /images/create?fromImage=present&tag=1&platform={ok} HTTP/1.1\r\n\r\n"
                ),
            );
            assert!(h.start.contains("200"), "{ok}: {}", h.start);
        }
        assert!(p.intercepted()[0].contains("refused"));
        let v = serde_json::json!({"Os": "linux", "Architecture": "arm64", "Variant": "v8"});
        assert_eq!(platform_mismatch("linux/arm64", &v), None);
        assert_eq!(platform_mismatch("linux/aarch64/v8", &v), None);
        assert_eq!(
            platform_mismatch("linux/amd64", &v).as_deref(),
            Some("linux/arm64")
        );
        assert!(platform_mismatch("windows/arm64", &v).is_some());
    }

    #[test]
    fn login_only_to_the_local_registry() {
        for (body, ok) in [
            (r#"{"serveraddress":"https://127.0.0.1:5000"}"#, true),
            (r#"{"serveraddress":"localhost:41234"}"#, true),
            (r#"{"serveraddress":"http://127.0.0.1:5000/v2/"}"#, true),
            (
                r#"{"serveraddress":"https://1.dkr.ecr.us-east-1.amazonaws.com"}"#,
                false,
            ),
            (r#"{"serveraddress":"127.0.0.1.evil.com:5000"}"#, false),
            (r#"{"serveraddress":""}"#, false),
            (r#"{}"#, false),
            ("not json", false),
        ] {
            assert_eq!(auth_gate(body.as_bytes()) == Gate::Forward, ok, "{body}");
        }
        assert_eq!(gated("POST", "/auth"), Gate::Auth);
    }

    #[test]
    fn inspect_reference_is_encoded() {
        assert_eq!(
            inspect_path("public.ecr.aws/sam/build-x:latest"),
            "/images/public.ecr.aws/sam/build-x:latest/json"
        );
        assert_eq!(inspect_path("a@sha256:00"), "/images/a@sha256:00/json");
        assert_eq!(inspect_path("a b?c#d%"), "/images/a%20b%3Fc%23d%25/json");
    }

    #[test]
    fn expect_continue_and_interim_heads_are_forwarded() {
        let d = fake_daemon();
        let p = DockerProxy::start(&d.path).unwrap();
        let mut s = UnixStream::connect(p.socket()).unwrap();
        s.write_all(
            b"POST /containers/create HTTP/1.1\r\nExpect: 100-continue\r\nContent-Length: 4\r\n\r\n",
        )
        .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        // The body is sent only after the daemon's 100 reaches the client.
        let h = read_head(&mut r).unwrap().unwrap();
        assert_eq!(h.status(), 100);
        s.write_all(b"body").unwrap();
        let h = read_head(&mut r).unwrap().unwrap();
        assert_eq!(h.status(), 200);
        let mut b = Vec::new();
        copy_body(&h, &mut r, &mut b).unwrap();
        assert_eq!(b, b"OK");
        // Interim 102/103 heads are passed on, then the final response; keep-alive holds.
        s.write_all(b"GET /containers/interim HTTP/1.1\r\n\r\n")
            .unwrap();
        assert_eq!(read_head(&mut r).unwrap().unwrap().status(), 102);
        assert_eq!(read_head(&mut r).unwrap().unwrap().status(), 103);
        let h = read_head(&mut r).unwrap().unwrap();
        assert_eq!(h.status(), 200);
        let mut b = Vec::new();
        copy_body(&h, &mut r, &mut b).unwrap();
        assert_eq!(b, b"OK");
        let (_, b) = exchange(&mut s, "GET /_ping HTTP/1.1\r\n\r\n");
        assert_eq!(b, b"OK");
        let seen = d.seen.lock().unwrap().clone();
        assert_eq!(seen[0], "POST /containers/create HTTP/1.1 body");
    }

    #[test]
    fn pipelined_requests_are_answered_in_order() {
        let d = fake_daemon();
        let p = DockerProxy::start(&d.path).unwrap();
        let mut s = UnixStream::connect(p.socket()).unwrap();
        s.write_all(
            b"GET /_ping HTTP/1.1\r\n\r\nPOST /auth HTTP/1.1\r\nContent-Length: 0\r\n\r\nGET /containers/stream HTTP/1.1\r\n\r\n",
        )
        .unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let mut statuses = Vec::new();
        let mut bodies = Vec::new();
        for _ in 0..3 {
            let h = read_head(&mut r).unwrap().unwrap();
            let mut b = Vec::new();
            copy_body(&h, &mut r, &mut b).unwrap();
            statuses.push(h.status());
            bodies.push(if h.chunked() { dechunk(&b) } else { b });
        }
        assert_eq!(statuses, [200, 403, 200]);
        assert_eq!(bodies[0], b"OK");
        assert_eq!(bodies[2], b"abcde");
    }

    /// r16 F1: the ping-only endpoint answers a ping and the version itself, and refuses (and
    /// logs) everything else, a read-only listing included, without any daemon behind it.
    #[test]
    fn ping_only_answers_ping_and_version_and_refuses_the_rest() {
        let p = DockerProxy::ping_only().unwrap();
        let mut s = UnixStream::connect(p.socket()).unwrap();
        let (h, b) = exchange(&mut s, "GET /v1.44/_ping HTTP/1.1\r\nHost: d\r\n\r\n");
        assert_eq!((h.status(), b.as_slice()), (200, b"OK".as_slice()));
        let (h, b) = exchange(&mut s, "GET /version HTTP/1.1\r\nHost: d\r\n\r\n");
        assert_eq!(h.status(), 200);
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["ApiVersion"], "1.44");
        assert!(p.intercepted().is_empty());
        let (h, _) = exchange(
            &mut s,
            "GET /v1.44/containers/json HTTP/1.1\r\nHost: d\r\n\r\n",
        );
        assert_eq!(h.status(), 403);
        let (h, _) = exchange(
            &mut s,
            "POST /containers/create HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}",
        );
        assert_eq!(h.status(), 403);
        let log = p.intercepted();
        assert_eq!(log.len(), 2, "{log:?}");
        assert!(
            log[0].starts_with("refused GET /v1.44/containers/json"),
            "{log:?}"
        );
        assert!(
            log[1].starts_with("refused POST /containers/create"),
            "{log:?}"
        );
    }
}
