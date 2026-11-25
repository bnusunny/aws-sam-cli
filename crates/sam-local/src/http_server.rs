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
    let handler = Arc::new(handler);
    let local = listener.local_addr()?;
    tokio::pin!(shutdown);
    loop {
        let (stream, remote) = tokio::select! {
            r = listener.accept() => r?,
            _ = &mut shutdown => return Ok(()),
        };
        let handler = handler.clone();
        tokio::spawn(async move {
            let svc = service_fn(move |req: hyper::Request<Incoming>| {
                let handler = handler.clone();
                async move {
                    let req = convert(req, local, remote).await;
                    let resp = handler(req).await;
                    Ok::<_, Infallible>(into_hyper(resp))
                }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .title_case_headers(false)
                .serve_connection(TokioIo::new(stream), svc)
                .await;
        });
    }
}

async fn convert(req: hyper::Request<Incoming>, local: SocketAddr, remote: SocketAddr) -> Request {
    let (parts, body) = req.into_parts();
    let body = body
        .collect()
        .await
        .map(|b| b.to_bytes().to_vec())
        .unwrap_or_default();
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
    Request {
        method: parts.method.as_str().to_owned(),
        path: parts.uri.path().to_owned(),
        query: parts.uri.query().map(str::to_owned),
        headers,
        body,
        host,
        remote_addr: remote.ip().to_string(),
        server_port: local.port(),
        version: format!("{:?}", parts.version),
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

/// werkzeug's per-request log line (`WSGIRequestHandler.log_request`), with the status
/// colours and sam's `%(asctime)s ` prefix; `size` is always `-` as werkzeug's.
pub fn request_log_line(req: &Request, status: u16) -> String {
    let mut target = uri_to_iri_part(&req.path, b"/?#");
    if let Some(q) = req.query.as_deref().filter(|q| !q.is_empty()) {
        target.push('?');
        target.push_str(&uri_to_iri_part(q, b"&=+#"));
    }
    let msg = format!("{} {target} {}", req.method, req.version);
    let code = status.to_string();
    let styled = match status {
        100..=199 => format!("\x1b[1m{msg}\x1b[0m"),
        200 => msg,
        304 => format!("\x1b[36m{msg}\x1b[0m"),
        300..=399 => format!("\x1b[32m{msg}\x1b[0m"),
        404 => format!("\x1b[33m{msg}\x1b[0m"),
        400..=499 => format!("\x1b[31m\x1b[1m{msg}\x1b[0m"),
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
}
