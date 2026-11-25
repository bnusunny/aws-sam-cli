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

#[cfg(test)]
mod tests {
    use super::*;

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
