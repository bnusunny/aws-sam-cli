//! The HTTP/1.1 listener behind `sam local start-api` and `sam local start-lambda`
//! (upstream serves both with Flask/werkzeug, `samcli/local/services/base_local_service.py`).
//!
//! Safety: [`bind`] refuses any host that is not a loopback address (sam-rs deliberate
//! deviation from upstream, which binds whatever `--host` says). The emulated functions run
//! with the developer's credentials, so the endpoints must never be reachable from the
//! network; someone who needs them from another machine uses an SSH local port-forward.

use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

use crate::LocalError;

/// One request as the handlers see it (werkzeug's `request`).
#[derive(Debug, Clone, Default)]
pub struct Request {
    pub method: String,
    /// The path as sent, still percent-encoded.
    pub path: String,
    /// The raw query string without `?` (`None` when the URL had none).
    pub query: Option<String>,
    /// Headers in arrival order, names as sent.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// `Host` header, else the bound address.
    pub host: String,
    /// The client's address (`request.remote_addr`).
    pub remote_addr: String,
    /// The bound port.
    pub server_port: u16,
    /// `HTTP/1.1` or `HTTP/1.0`.
    pub version: String,
}

impl Request {
    /// The first header named `name` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// One response (werkzeug's `Response`). Headers are sent in order; a duplicate name is sent
/// twice (multi-value headers).
#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Response {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }
    pub fn json(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Response::new(status, body).with_header("Content-Type", "application/json")
    }
    pub fn with_header(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.headers.push((k.into(), v.into()));
        self
    }
}

/// Upstream's `--host` accepts any address; sam-rs only serves on loopback.
pub fn check_host(host: &str) -> Result<IpAddr, LocalError> {
    let ip = if host == "localhost" {
        Some(IpAddr::from([127, 0, 0, 1]))
    } else {
        host.parse::<IpAddr>().ok()
    };
    match ip {
        Some(ip) if ip.is_loopback() => Ok(ip),
        _ => Err(LocalError::User(format!(
            "--host {host} is not a loopback address; sam-rs only serves local endpoints on loopback (e.g. 127.0.0.1). Use an SSH local port-forward to reach it from another machine"
        ))),
    }
}

/// Bind `host:port` (loopback only; port 0 picks a free one).
pub async fn bind(host: &str, port: u16) -> Result<TcpListener, LocalError> {
    let ip = check_host(host)?;
    TcpListener::bind(SocketAddr::new(ip, port))
        .await
        .map_err(LocalError::Io)
}

/// The TLS acceptor for HTTPS (`start-api --ssl-cert-file/--ssl-key-file`).
pub type Tls = tokio_rustls::TlsAcceptor;

/// werkzeug's `load_ssl_context(cert_file, key_file)`: the PEM certificate chain and private
/// key for HTTPS. Any failure is upstream's `SSL Error: <reason>` (exit 1).
///
/// sam-rs deviation: the reason is rustls's, not OpenSSL's (`[SSL] PEM lib (_ssl.c:NNNN)`).
pub fn load_tls(
    cert_file: &std::path::Path,
    key_file: &std::path::Path,
) -> Result<Tls, LocalError> {
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::{CertificateDer, PrivateKeyDer};
    let ssl = |m: String| LocalError::User(format!("SSL Error: {m}"));
    let certs = CertificateDer::pem_file_iter(cert_file)
        .and_then(|i| i.collect::<Result<Vec<_>, _>>())
        .map_err(|e| ssl(format!("{}: {e}", cert_file.display())))?;
    if certs.is_empty() {
        return Err(ssl(format!("{}: no certificate", cert_file.display())));
    }
    let key = PrivateKeyDer::from_pem_file(key_file)
        .map_err(|e| ssl(format!("{}: {e}", key_file.display())))?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .and_then(|b| b.with_no_client_auth().with_single_cert(certs, key))
        .map_err(|e| ssl(e.to_string()))?;
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

/// Serve `handler` on `listener` until `shutdown` resolves. Each connection runs on its own
/// task; requests on one connection are handled in order.
pub async fn serve<H, Fut, S>(
    listener: TcpListener,
    handler: H,
    shutdown: S,
) -> Result<(), LocalError>
where
    H: Fn(Request) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
    S: Future<Output = ()>,
{
    serve_with(listener, None, handler, shutdown).await
}

/// [`serve`], over HTTPS when `tls` is given (the handshake must finish within
/// [`HEADER_READ_TIMEOUT`]; a failed one drops the connection, as werkzeug's).
pub async fn serve_with<H, Fut, S>(
    listener: TcpListener,
    tls: Option<Tls>,
    handler: H,
    shutdown: S,
) -> Result<(), LocalError>
where
    H: Fn(Request) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
    S: Future<Output = ()>,
{
    let handler = Arc::new(handler);
    let local = listener.local_addr()?;
    tokio::pin!(shutdown);
    loop {
        let (stream, remote) = tokio::select! {
            r = listener.accept() => r?,
            _ = &mut shutdown => return Ok(()),
        };
        let handler = handler.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            let svc = service_fn(move |req: hyper::Request<Incoming>| {
                let handler = handler.clone();
                async move {
                    let resp = match convert(req, local, remote).await {
                        Ok(req) => handler(req).await,
                        Err(resp) => resp,
                    };
                    Ok::<_, Infallible>(into_hyper(resp))
                }
            });
            // Review L1: a client that never finishes its headers is dropped.
            let mut http = hyper::server::conn::http1::Builder::new();
            http.title_case_headers(false)
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(HEADER_READ_TIMEOUT);
            match tls {
                None => {
                    let _ = http.serve_connection(TokioIo::new(stream), svc).await;
                }
                Some(acceptor) => {
                    let accepted =
                        tokio::time::timeout(HEADER_READ_TIMEOUT, acceptor.accept(stream)).await;
                    if let Ok(Ok(stream)) = accepted {
                        let _ = http.serve_connection(TokioIo::new(stream), svc).await;
                    }
                }
            }
        });
    }
}

/// How long a client may take to send its request headers (review L1, slowloris).
/// shortcut: werkzeug has no such limit; raise it if a slow debugger client needs more.
pub const HEADER_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Largest request body read (review L2): above API Gateway's 10 MB and Lambda's 6 MB
/// payload limits. A larger one is 413; werkzeug reads any size.
pub const MAX_BODY: usize = 16 * 1024 * 1024;

/// The request as handlers see it, or the error response for a body that cannot be read
/// (413 too large, 400 malformed, review L2/L3).
async fn convert(
    req: hyper::Request<Incoming>,
    local: SocketAddr,
    remote: SocketAddr,
) -> Result<Request, Response> {
    let (parts, body) = req.into_parts();
    let body = match http_body_util::Limited::new(body, MAX_BODY).collect().await {
        Ok(b) => b.to_bytes().to_vec(),
        Err(e) if e.is::<http_body_util::LengthLimitError>() => {
            return Err(Response::new(413, "Request body too large\n"));
        }
        Err(_) => return Err(Response::new(400, "Malformed request body\n")),
    };
    let headers: Vec<(String, String)> = parts
        .headers
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_owned(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    let host = parts
        .headers
        .get(hyper::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .unwrap_or_else(|| local.to_string());
    Ok(Request {
        method: parts.method.as_str().to_owned(),
        path: parts.uri.path().to_owned(),
        query: parts.uri.query().map(str::to_owned),
        headers,
        body,
        host,
        remote_addr: remote.ip().to_string(),
        server_port: local.port(),
        version: format!("{:?}", parts.version),
    })
}

impl Response {
    /// Whether hyper can send it as is: status 100-999, valid header names and values.
    /// shortcut: werkzeug sends any int status (1000 included) and header names hyper
    /// rejects; callers answer those with their own error instead (start-api: 502).
    pub fn is_sendable(&self) -> bool {
        hyper::StatusCode::from_u16(self.status).is_ok()
            && self.headers.iter().all(|(k, v)| {
                hyper::header::HeaderName::from_bytes(k.as_bytes()).is_ok()
                    && hyper::header::HeaderValue::from_str(v).is_ok()
            })
    }
}

fn into_hyper(r: Response) -> hyper::Response<Full<Bytes>> {
    let mut b = hyper::Response::builder().status(r.status);
    for (k, v) in &r.headers {
        b = b.header(k.as_str(), v.as_str());
    }
    b.body(Full::new(Bytes::from(r.body))).unwrap_or_else(|_| {
        let mut e = hyper::Response::new(Full::new(Bytes::new()));
        *e.status_mut() = hyper::StatusCode::INTERNAL_SERVER_ERROR;
        e
    })
}

/// What werkzeug's dev server prints on startup (`run_simple` + `log_startup`), through
/// sam's root logging format (`%(asctime)s %(message)s`): the development-server warning,
/// the URL and the quit hint.
pub fn startup_banner(host: &str, port: u16) -> String {
    let shown = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let t = asctime();
    format!(
        "{t} \x1b[31m\x1b[1mWARNING: This is a development server. Do not use it in a production deployment. Use a production WSGI server instead.\x1b[0m\n * Running on http://{shown}:{port}\n{t} \x1b[33mPress CTRL+C to quit\x1b[0m\n"
    )
}

/// [`startup_banner`] for an HTTPS listener (` * Running on https://...`).
pub fn startup_banner_tls(host: &str, port: u16) -> String {
    startup_banner(host, port).replacen(" * Running on http://", " * Running on https://", 1)
}

/// werkzeug's per-request log line (`WSGIRequestHandler.log_request`), with the status
/// colours and sam's `%(asctime)s ` prefix; `size` is always `-` as werkzeug's.
pub fn request_log_line(req: &Request, status: u16) -> String {
    // http.server reduces a leading `//` to one `/` (gh-87389) before werkzeug sees it.
    let path = if req.path.starts_with("//") {
        format!("/{}", req.path.trim_start_matches('/'))
    } else {
        req.path.clone()
    };
    let mut target = uri_to_iri_part(&path, b"/?#");
    if let Some(q) = req.query.as_deref().filter(|q| !q.is_empty()) {
        target.push('?');
        target.push_str(&uri_to_iri_part(q, b"&=+#"));
    }
    // `msg.translate(_control_char_table)`: C0/C1 controls as `\xNN`, `\` doubled.
    let mut msg = String::new();
    for c in format!("{} {target} {}", req.method, req.version).chars() {
        match c as u32 {
            0x5c => msg.push_str("\\\\"),
            n if n < 0x20 || (0x7f..0xa0).contains(&n) => msg.push_str(&format!("\\x{n:02x}")),
            _ => msg.push(c),
        }
    }
    let code = status.to_string();
    let styled = match code.as_str() {
        c if c.starts_with('1') => format!("\x1b[1m{msg}\x1b[0m"),
        "200" => msg,
        "304" => format!("\x1b[36m{msg}\x1b[0m"),
        c if c.starts_with('3') => format!("\x1b[32m{msg}\x1b[0m"),
        "404" => format!("\x1b[33m{msg}\x1b[0m"),
        c if c.starts_with('4') => format!("\x1b[31m\x1b[1m{msg}\x1b[0m"),
        _ => format!("\x1b[35m\x1b[1m{msg}\x1b[0m"),
    };
    format!(
        "{} {} - - [{}] \"{styled}\" {code} -\n",
        asctime(),
        req.remote_addr,
        log_date_time()
    )
}

/// Write `line` to stderr in one call (log lines from concurrent requests stay whole).
pub fn log_stderr(line: &str) {
    use std::io::Write;
    let mut e = std::io::stderr().lock();
    let _ = e.write_all(line.as_bytes());
    let _ = e.flush();
}

/// werkzeug's `uri_to_iri` for one URL part: percent escapes are decoded unless they encode
/// a control character, space, `%`, DEL or one of `keep`; a result that is not UTF-8 is
/// left as sent.
fn uri_to_iri_part(raw: &str, keep: &[u8]) -> String {
    let b = raw.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                if v > 0x20 && v != b'%' && v != 0x7f && !keep.contains(&v) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| raw.to_owned())
}

/// `%Y-%m-%d %H:%M:%S` (Python logging's `asctime` with sam's `datefmt`).
///
/// shortcut: UTC, not the local time zone (no time-zone database without a new crate).
fn asctime() -> String {
    let (y, mo, d, h, mi, s) = utc_now();
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
}

/// `BaseHTTPRequestHandler.log_date_time_string`: `25/Nov/2026 23:04:06` (UTC, see
/// [`asctime`]).
fn log_date_time() -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (y, mo, d, h, mi, s) = utc_now();
    format!(
        "{d:02}/{}/{y:04} {h:02}:{mi:02}:{s:02}",
        MONTHS[(mo - 1) as usize]
    )
}

fn utc_now() -> (i64, u32, u32, u32, u32, u32) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (
        y,
        m,
        d,
        (rem / 3600) as u32,
        (rem % 3600 / 60) as u32,
        (rem % 60) as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn werkzeug_request_line() {
        let req = Request {
            method: "POST".into(),
            path: "/2015-03-31/functions/arn%3Aaws%3As3%3A%3A%3Abucket/bad%20name%21%2F/x".into(),
            query: Some("Qualifier=1%262".into()),
            remote_addr: "127.0.0.1".into(),
            version: "HTTP/1.1".into(),
            ..Default::default()
        };
        let line = request_log_line(&req, 404);
        let tail = line.split_once("] ").unwrap().1;
        assert_eq!(
            tail,
            "\"\x1b[33mPOST /2015-03-31/functions/arn:aws:s3:::bucket/bad%20name!%2F/x?Qualifier=1%262 HTTP/1.1\x1b[0m\" 404 -\n"
        );
        assert!(request_log_line(&req, 200).ends_with("HTTP/1.1\" 200 -\n"));
        // Review M2: werkzeug's view of `//x`, `%C3%A9`, `%2e%2e`, `%5c`.
        for (raw, shown) in [
            ("//template.yaml", "/template.yaml"),
            ("/me/caf%C3%A9", "/me/café"),
            ("/%2e%2e/t.yaml", "/../t.yaml"),
            ("/..%5ct.yaml", "/..\\\\t.yaml"),
            ("/a%2541.txt", "/a%2541.txt"),
        ] {
            let r = Request {
                method: "GET".into(),
                path: raw.into(),
                version: "HTTP/1.1".into(),
                ..Default::default()
            };
            let line = request_log_line(&r, 200);
            assert!(
                line.contains(&format!("\"GET {shown} HTTP/1.1\"")),
                "{raw}: {line}"
            );
        }
        assert!(startup_banner("::1", 3001).contains(" * Running on http://[::1]:3001\n"));
    }

    #[test]
    fn only_loopback_hosts() {
        assert!(check_host("127.0.0.1").is_ok());
        assert!(check_host("localhost").is_ok());
        assert!(check_host("::1").is_ok());
        assert!(check_host("0.0.0.0").is_err());
        assert!(check_host("::").is_err());
        assert!(check_host("10.0.0.1").is_err());
        assert!(check_host("example.com").is_err());
    }

    #[tokio::test]
    async fn serves_and_stops() {
        let l = bind("127.0.0.1", 0).await.unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let srv = tokio::spawn(serve(
            l,
            |r: Request| async move {
                Response::new(201, format!("{} {} {:?}", r.method, r.path, r.query))
                    .with_header("X-A", "1")
                    .with_header("X-A", "2")
            },
            async {
                let _ = rx.await;
            },
        ));
        let resp = reqwest::get(format!("http://{addr}/a%20b?x=1"))
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 201);
        assert_eq!(resp.headers().get_all("x-a").iter().count(), 2);
        assert_eq!(resp.text().await.unwrap(), "GET /a%20b Some(\"x=1\")");
        tx.send(()).unwrap();
        srv.await.unwrap().unwrap();
    }

    /// HTTPS with a certificate generated here: the handshake and one request.
    #[tokio::test]
    async fn serves_https() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let ck = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into(), "localhost".into()])
            .unwrap();
        let (cert, key) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
        std::fs::write(&cert, ck.cert.pem()).unwrap();
        std::fs::write(&key, ck.signing_key.serialize_pem()).unwrap();
        let acceptor = load_tls(&cert, &key).unwrap();
        let bad = load_tls(&key, &key).err().unwrap().to_string();
        assert!(bad.starts_with("SSL Error: "), "{bad}");
        assert!(load_tls(&dir.path().join("none"), &key).is_err());

        let l = bind("127.0.0.1", 0).await.unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let srv = tokio::spawn(serve_with(
            l,
            Some(acceptor),
            |r: Request| async move { Response::new(200, r.path) },
            async {
                let _ = rx.await;
            },
        ));
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ck.cert.der().clone()).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let client = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client));
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let name = rustls_pki_types::ServerName::try_from("127.0.0.1").unwrap();
        let mut s = connector.connect(name, tcp).await.unwrap();
        s.write_all(b"GET /tls HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out).await;
        let out = String::from_utf8_lossy(&out);
        assert!(
            out.starts_with("HTTP/1.1 200") && out.ends_with("/tls"),
            "{out}"
        );
        assert!(startup_banner_tls("127.0.0.1", 3443)
            .contains(" * Running on https://127.0.0.1:3443\n"));
        tx.send(()).unwrap();
        srv.await.unwrap().unwrap();
    }

    /// Review L2/L3: a malformed chunked body is 400 (not an empty body), an oversized one
    /// 413; neither reaches the handler.
    #[tokio::test]
    async fn bad_and_oversized_bodies_are_refused() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = bind("127.0.0.1", 0).await.unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let srv = tokio::spawn(serve(
            l,
            |r: Request| async move { Response::new(200, format!("{}", r.body.len())) },
            async {
                let _ = rx.await;
            },
        ));
        let send = |raw: Vec<u8>| async move {
            let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
            s.write_all(&raw).await.unwrap();
            let mut out = Vec::new();
            let _ = s.read_to_end(&mut out).await;
            String::from_utf8_lossy(&out).into_owned()
        };
        let bad = send(
            b"POST / HTTP/1.1\r\nHost: x\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n"
                .to_vec(),
        )
        .await;
        assert!(bad.starts_with("HTTP/1.1 400"), "{bad}");
        let mut big = format!(
            "POST / HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY + 1
        )
        .into_bytes();
        big.resize(big.len() + MAX_BODY + 1, b'a');
        let r = send(big).await;
        assert!(r.starts_with("HTTP/1.1 413"), "{}", &r[..r.len().min(80)]);
        let ok = send(
            b"POST / HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 2\r\n\r\nab"
                .to_vec(),
        )
        .await;
        assert!(
            ok.starts_with("HTTP/1.1 200") && ok.ends_with("\r\n\r\n2"),
            "{ok}"
        );
        tx.send(()).unwrap();
        srv.await.unwrap().unwrap();
    }
}
