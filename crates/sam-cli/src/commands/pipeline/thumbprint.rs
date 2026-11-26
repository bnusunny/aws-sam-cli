//! `Stage.generate_thumbprint` (upstream `samcli/lib/pipeline/bootstrap/stage.py`): the SHA-1
//! of the last certificate in the chain the OIDC provider's `jwks_uri` host presents on
//! port 443, for a new IAM OIDC identity provider's `ThumbprintList`.
//!
//! As upstream: GET `<url>/.well-known/openid-configuration` (5 s timeout), take the
//! `jwks_uri` host, open TLS 1.2+ to `(host, 443)` over IPv4 with the host as SNI and **no**
//! certificate verification (pyOpenSSL's bare context), send `HEAD / HTTP/1.0`, and hash the
//! DER of the chain's last certificate. Upstream crashes with a traceback on any failure;
//! here each is a clean `Error:` line (accepted divergence, see the M2 `oidc-*` cases).

use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha1::{Digest, Sha1};

use crate::commands::{user, CmdResult};

/// Internal, test-only: the port of the TLS connection to a loopback host. Upstream always
/// uses 443; the M2 harness's TLS fake can bind 443 only inside a network namespace, so
/// outside one it names its port here. Ignored for any other host, so it cannot redirect a
/// real provider's connection.
const TLS_PORT_ENV: &str = "SAM_RS_OIDC_TLS_PORT";

pub async fn generate(provider_url: &str) -> CmdResult<String> {
    let config_url = format!("{provider_url}/.well-known/openid-configuration");
    let body = get(&config_url).await?;
    let doc: serde_json::Value = serde_json::from_slice(&body).map_err(|e| {
        user(format!(
            "The OIDC provider configuration at {config_url} is not JSON: {e}"
        ))
    })?;
    let jwks_uri = doc["jwks_uri"].as_str().ok_or_else(|| {
        user(format!(
            "The OIDC provider configuration at {config_url} has no jwks_uri"
        ))
    })?;
    let host = hostname(jwks_uri)
        .ok_or_else(|| user(format!("The OIDC jwks_uri {jwks_uri} has no host name")))?;
    let loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1");
    let port = std::env::var(TLS_PORT_ENV)
        .ok()
        .filter(|_| loopback)
        .and_then(|p| p.parse().ok())
        .unwrap_or(443u16);
    tokio::task::spawn_blocking(move || last_cert_sha1(&host, port))
        .await
        .map_err(|e| user(e.to_string()))?
}

/// `requests.get(url, timeout=5).content`.
// shortcut: redirects are not followed (requests follows up to 30); provider
// configuration documents are served directly in practice.
async fn get(url: &str) -> CmdResult<Bytes> {
    if !url.contains("://") {
        return Err(user(format!(
            "Invalid URL '{url}': No scheme supplied. Perhaps you meant https://{url}?"
        )));
    }
    let uri: hyper::Uri = url
        .parse()
        .map_err(|e| user(format!("Invalid URL '{url}': {e}")))?;
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_native_roots()
        .map_err(|e| user(format!("Failed to load the system root certificates: {e}")))?
        .https_or_http()
        .enable_http1()
        .build();
    let client = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .build::<_, Empty<Bytes>>(https);
    let fetch = async {
        let resp = client.get(uri).await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(resp.into_body().collect().await?)
    };
    match tokio::time::timeout(Duration::from_secs(5), fetch).await {
        Ok(Ok(body)) => Ok(body.to_bytes()),
        Ok(Err(e)) => Err(user(format!("Failed to fetch {url}: {}", error_chain(&*e)))),
        Err(_) => Err(user(format!("Failed to fetch {url}: timed out after 5 s"))),
    }
}

fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut s = e.to_string();
    let mut src = e.source();
    while let Some(c) = src {
        s.push_str(&format!(": {c}"));
        src = c.source();
    }
    s
}

/// `urllib.parse.urlparse(u).hostname`: the authority's host, lower-cased, without user
/// info, port or IPv6 brackets.
fn hostname(u: &str) -> Option<String> {
    let rest = &u[u.find("//")? + 2..];
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next()?,
        None => host.split(':').next()?,
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

fn last_cert_sha1(host: &str, port: u16) -> CmdResult<String> {
    let fail = |e: &dyn std::fmt::Display| user(format!("TLS connection to {host}:{port}: {e}"));
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|e| fail(&e))?
        .find(|a| a.is_ipv4())
        .ok_or_else(|| fail(&"no IPv4 address"))?;
    let sock = TcpStream::connect_timeout(&addr, Duration::from_secs(10)).map_err(|e| fail(&e))?;
    let _ = sock.set_read_timeout(Some(Duration::from_secs(10)));
    let config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerify(
            rustls::crypto::CryptoProvider::get_default()
                .cloned()
                .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider())),
        )))
        .with_no_client_auth();
    let name = ServerName::try_from(host.to_owned()).map_err(|e| fail(&e))?;
    let conn = rustls::ClientConnection::new(Arc::new(config), name).map_err(|e| fail(&e))?;
    let mut tls = rustls::StreamOwned::new(conn, sock);
    tls.write_all(b"HEAD / HTTP/1.0\n\n")
        .and_then(|()| tls.flush())
        .map_err(|e| fail(&e))?;
    let last = tls
        .conn
        .peer_certificates()
        .and_then(|c| c.last())
        .ok_or_else(|| fail(&"the server sent no certificate"))?;
    Ok(hex::encode(Sha1::digest(last.as_ref())))
}

/// Accept any certificate: upstream's pyOpenSSL context verifies nothing (only the chain's
/// bytes are wanted).
#[derive(Debug)]
struct NoVerify(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::hostname;

    #[test]
    fn hostname_like_urlparse() {
        assert_eq!(
            hostname("https://Token.Example.com:8443/keys").as_deref(),
            Some("token.example.com")
        );
        assert_eq!(
            hostname("https://u:p@h.example/x?q").as_deref(),
            Some("h.example")
        );
        assert_eq!(hostname("https://[::1]:443/k").as_deref(), Some("::1"));
        assert_eq!(hostname("keys"), None);
    }
}
