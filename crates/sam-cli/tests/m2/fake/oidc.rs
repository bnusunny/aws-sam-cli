//! The m2 fake's OIDC identity provider, for `sam pipeline bootstrap` creating a new IAM
//! OIDC identity provider (upstream `Stage.generate_thumbprint`).
//!
//! - `GET <any prefix>/.well-known/openid-configuration` on the AWS fake's address answers
//!   `{"issuer": ..., "jwks_uri": "https://127.0.0.1/keys"}`. A case passes the provider URL
//!   as `--oidc-provider-url <FAKE>/oidc` (plain HTTP to the fake, as `requests` allows).
//! - A TLS server on `127.0.0.1` presents a fixed chain, `oidc/leaf.der` then the
//!   self-signed `oidc/ca.der`; both sides hash the last one, so the thumbprint is
//!   `sha1(ca.der)`. Upstream connects to port 443, which only a netns root may bind: the
//!   oracle (`unshare -rn`) gets 443; elsewhere the server takes a free port and the harness
//!   hands it to sam-rs as `SAM_RS_OIDC_TLS_PORT` ([`tls_port`]). One server serves every
//!   case of the process (it is stateless). The chain and key are throwaway test fixtures
//!   for `127.0.0.1`; nothing verifies them.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, OnceLock};

use super::*;

const LEAF: &[u8] = include_bytes!("oidc/leaf.der");
const CA: &[u8] = include_bytes!("oidc/ca.der");
const KEY: &[u8] = include_bytes!("oidc/leaf-key.pk8.der");

/// The `openid-configuration` document, or `None` for any other request.
pub(super) fn handle(req: &Request) -> Option<Response> {
    if req.method != "GET" || !req.path.ends_with("/.well-known/openid-configuration") {
        return None;
    }
    tls_port();
    Some(json_ok(
        200,
        &json!({"issuer": "https://127.0.0.1", "jwks_uri": "https://127.0.0.1/keys"}),
    ))
}

/// The TLS server's port, starting it on first use: 443 when this process may bind it,
/// else a free one.
pub fn tls_port() -> u16 {
    static PORT: OnceLock<u16> = OnceLock::new();
    *PORT.get_or_init(|| {
        let listener = TcpListener::bind(("127.0.0.1", 443))
            .or_else(|_| TcpListener::bind(("127.0.0.1", 0)))
            .expect("bind the fake OIDC TLS server");
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
        let config = Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![LEAF.to_vec().into(), CA.to_vec().into()],
                    rustls::pki_types::PrivatePkcs8KeyDer::from(KEY.to_vec()).into(),
                )
                .expect("fake OIDC TLS config"),
        );
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let config = config.clone();
                std::thread::spawn(move || {
                    let _ = conn.set_read_timeout(Some(std::time::Duration::from_secs(10)));
                    let Ok(tls) = rustls::ServerConnection::new(config) else {
                        return;
                    };
                    let mut s = rustls::StreamOwned::new(tls, conn);
                    let mut buf = [0u8; 512];
                    if s.read(&mut buf).is_ok() {
                        let _ = s.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n");
                        s.conn.send_close_notify();
                        let _ = s.flush();
                    }
                });
            }
        });
        port
    })
}
