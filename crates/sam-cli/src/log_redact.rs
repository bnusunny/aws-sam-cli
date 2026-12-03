//! Logging that never prints AWS secrets.
//!
//! The leak this closes: with `--debug` (or `SAM_LOG=debug`) the old filter turned on DEBUG
//! for every crate, including bollard, whose `serialize_payload` (bollard 0.19.4
//! `src/docker.rs:1319`, `debug!("{}", payload)`) logs the container-create JSON with the
//! container's `Env` (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`), and
//! whose `decode_response` (`src/docker.rs:1536`) logs inspect responses that carry the same
//! list. Upstream's `--debug` turns on DEBUG for samcli's own loggers only and never logs a
//! container's environment, so sam-rs now does the same:
//!
//! 1. [`filter`]: `--debug` is DEBUG for the sam-rs crates only; dependencies stay at WARN.
//!    `SAM_LOG` may widen it, but bollard, hyper, reqwest and the AWS SDK's HTTP layers are
//!    always capped at INFO: [`Cap`] drops their DEBUG/TRACE events after the filter, so a
//!    module-level directive (`SAM_LOG=bollard::docker=debug`, more specific than the
//!    crate-level cap) cannot re-enable them (r24 F03).
//! 2. [`Redacting`]: every formatted log line goes through [`redact`] before it reaches stderr,
//!    so a secret that still reaches a log line (any crate, any level) is masked.

use std::io::{self, Write};
use std::sync::OnceLock;

use regex::Regex;
use tracing::subscriber::Interest;
use tracing::{Level, Metadata, Subscriber};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::Context;
use tracing_subscriber::{EnvFilter, Layer};

const MASK: &str = "*****";

/// Crates whose DEBUG/TRACE output carries request/response bodies or headers.
const CAPPED: &[&str] = &[
    "bollard",
    "hyper",
    "hyper_util",
    "reqwest",
    "h2",
    "aws_smithy_runtime",
    "aws_smithy_runtime_api",
    "aws_smithy_http",
    "aws_smithy_http_client",
    "aws_sigv4",
    "aws_config",
    "aws_runtime",
];

const OWN: &[&str] = &[
    "sam_cli",
    "sam_common",
    "sam_template",
    "sam_translator",
    "lambda_builders",
    "sam_providers",
    "sam_local",
    "sam_deploy",
    "sam_hook_terraform",
];

/// The log filter: `SAM_LOG` when set, else upstream's levels; the capped crates never go
/// below INFO either way.
pub fn filter(debug: bool, sam_log: Option<&str>) -> EnvFilter {
    let base = match sam_log {
        Some(s) => s.to_owned(),
        None if debug => {
            let own: Vec<String> = OWN.iter().map(|c| format!("{c}=debug")).collect();
            format!("warn,{}", own.join(","))
        }
        None => "warn,sam_cli=info,sam_providers=info,sam_local=info,lambda_builders=info,sam_hook_terraform=info"
            .to_owned(),
    };
    let mut f = EnvFilter::try_new(&base).unwrap_or_else(|_| EnvFilter::new("warn"));
    // The built-in filters leave the capped crates at `warn`; an `info` directive there would
    // raise them (aws-config's INFO lines would reach stderr, unlike upstream). Only a
    // user-supplied SAM_LOG can enable more than `info`, so only it is capped.
    if sam_log.is_none() {
        return f;
    }
    for c in CAPPED {
        if let Ok(d) = format!("{c}=info").parse() {
            f = f.add_directive(d);
        }
    }
    f
}

/// The INFO cap on the [`CAPPED`] crates, applied after the user's filter: an `EnvFilter`
/// picks the most specific directive, so `bollard=info` loses to `bollard::docker=debug`.
/// This layer disables every span and event above INFO whose target is a capped crate or one
/// of its modules, whatever the filter enabled.
pub struct Cap;

fn capped(meta: &Metadata<'_>) -> bool {
    let target = meta.target();
    *meta.level() > Level::INFO
        && CAPPED.iter().any(|c| {
            target
                .strip_prefix(c)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
        })
}

impl<S: Subscriber> Layer<S> for Cap {
    fn register_callsite(&self, meta: &'static Metadata<'static>) -> Interest {
        if capped(meta) {
            Interest::never()
        } else {
            Interest::always()
        }
    }

    fn enabled(&self, meta: &Metadata<'_>, _: Context<'_, S>) -> bool {
        !capped(meta)
    }
}

fn patterns() -> &'static [(Regex, &'static str)] {
    static P: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    P.get_or_init(|| {
        [
            // `AWS_SECRET_ACCESS_KEY=...` (container Env lists, env dumps), `"AWS_SESSION_TOKEN":
            // "..."`, `AWS_ACCESS_KEY_ID: ...`.
            (
                r#"(?i)((?:AWS_)?(?:SECRET_ACCESS_KEY|SESSION_TOKEN|SECURITY_TOKEN|ACCESS_KEY_ID)["']?\s*[=:]\s*(?:Some\()?["']?)[^"'\s,}\]\\]+"#,
                "${1}*****",
            ),
            // SDK / credential-process shapes (`SecretAccessKey`, `SessionToken`) and Rust `Debug`
            // of credential structs (`session_token: Some("...")`).
            (
                r#"(?i)(["']?(?:secret_?access_?key|session_?token|aws_?secret)["']?\s*[=:]\s*(?:Some\()?["']?)[^"'\s,}\])\\]+"#,
                "${1}*****",
            ),
            // STS / SSO XML bodies: `<SecretAccessKey>...</SecretAccessKey>`, `<SessionToken>`,
            // `<AccessKeyId>`.
            (
                r"(?i)(<(?:SecretAccessKey|SessionToken|SecurityToken|AccessKeyId)>)[^<]+",
                "${1}*****",
            ),
            // SSO cache / OIDC JSON: `"accessToken": "..."`, `"refreshToken"`, `"clientSecret"`,
            // and the `secret: Some("...")` field of a credential struct's `Debug`.
            (
                r#"(?i)(["']?\b(?:access_?token|refresh_?token|client_?secret|secret)["']?\s*[=:]\s*(?:Some\()?["']?)[^"'\s,}\])\\]+"#,
                "${1}*****",
            ),
            // `Authorization: Bearer ...` (and any other scheme's credentials).
            (r"(?i)(\bauthorization\s*[=:]\s*(?:bearer|basic)?\s*)[^\s,}\]]+", "${1}*****"),
            // Environment-style names holding secrets (`DB_PASSWORD=...` in a container `Env`
            // list, `"API_TOKEN": "..."`): an upper-case name containing PASSWORD, SECRET,
            // TOKEN or KEY.
            (
                r#"\b([A-Z0-9_]*(?:PASSWORD|SECRET|TOKEN|KEY)[A-Z0-9_]*["']?\s*[=:]\s*["']?)[^"'\s,}\]\\]+"#,
                "${1}*****",
            ),
            // `X-Amz-Security-Token` header values.
            (r#"(?i)(x-amz-security-token["']?\s*[=:]\s*["']?)[^"'\s,}\]\\]+"#, "${1}*****"),
            // Bare access key ids anywhere.
            (r"\b(?:AKIA|ASIA|AROA|AIDA)[A-Z0-9]{16}\b", MASK),
        ]
        .into_iter()
        .map(|(re, to)| (Regex::new(re).expect("static regex"), to))
        .collect()
    })
}

/// Mask AWS credential values in one log line.
pub fn redact(line: &str) -> String {
    let mut s = line.to_owned();
    for (re, to) in patterns() {
        s = re.replace_all(&s, *to).into_owned();
    }
    s
}

/// A `MakeWriter` whose writers redact each formatted event before passing it on.
pub struct Redacting<M>(pub M);

impl<'a, M: MakeWriter<'a>> MakeWriter<'a> for Redacting<M> {
    type Writer = RedactingWriter<M::Writer>;
    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter {
            inner: self.0.make_writer(),
            buf: Vec::new(),
        }
    }
}

/// Buffers one event (tracing-subscriber's fmt layer makes one writer per event) and writes
/// it redacted on drop or flush.
pub struct RedactingWriter<W: Write> {
    inner: W,
    buf: Vec<u8>,
}

impl<W: Write> Write for RedactingWriter<W> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            let text = redact(&String::from_utf8_lossy(&self.buf));
            self.buf.clear();
            self.inner.write_all(text.as_bytes())?;
        }
        self.inner.flush()
    }
}

impl<W: Write> Drop for RedactingWriter<W> {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// r24 F03 PoC (`sam_log_cap::module_level_directive_bypasses_cap`): with
    /// `SAM_LOG=warn,bollard::docker=debug` bollard's DEBUG was enabled. The cap holds for
    /// module paths, leaves INFO and the uncapped crates alone, and does not catch a crate
    /// whose name only starts with a capped one (`hyper_util` is capped on its own,
    /// `hyperx` is not).
    #[test]
    fn cap_holds_for_module_level_directives() {
        let enabled = |sam_log: &str, target: &str| {
            let buf = Buf::default();
            tracing::subscriber::with_default(subscriber(Some(sam_log), &buf), || match target {
                "bollard::docker" => tracing::enabled!(target: "bollard::docker", Level::DEBUG),
                "bollard::docker/info" => tracing::enabled!(target: "bollard::docker", Level::INFO),
                "aws_smithy_runtime::client" => {
                    tracing::enabled!(target: "aws_smithy_runtime::client", Level::TRACE)
                }
                "hyperx::y" => tracing::enabled!(target: "hyperx::y", Level::DEBUG),
                _ => tracing::enabled!(target: "sam_local::docker", Level::DEBUG),
            })
        };
        assert!(!enabled("warn,bollard::docker=debug", "bollard::docker"));
        assert!(!enabled("bollard=trace", "bollard::docker"));
        assert!(!enabled(
            "aws_smithy_runtime::client=trace",
            "aws_smithy_runtime::client"
        ));
        assert!(enabled(
            "warn,bollard::docker=debug",
            "bollard::docker/info"
        ));
        assert!(enabled("hyperx=debug", "hyperx::y"));
        assert!(enabled("warn,sam_local=debug", "sam_local::docker"));
    }
    use std::sync::{Arc, Mutex};

    // Fabricated, well-formed-looking values: never real credentials.
    const KEY: &str = "ASIAFAKEFAKEFAKE0000";
    const SECRET: &str = "fakeSecret/0000000000000000000000000000000";
    const TOKEN: &str = "FakeSessionToken0000+/000000000000==";

    #[test]
    fn container_env_payload_is_masked() {
        let payload = format!(
            r#"{{"Image":"x","Env":["AWS_ACCESS_KEY_ID={KEY}","AWS_SECRET_ACCESS_KEY={SECRET}","AWS_SESSION_TOKEN={TOKEN}","AWS_REGION=us-east-1"]}}"#
        );
        let out = redact(&payload);
        for v in [KEY, SECRET, TOKEN] {
            assert!(!out.contains(v), "{v} leaked: {out}");
        }
        assert!(out.contains("AWS_REGION=us-east-1"));
        assert!(out.contains("AWS_SECRET_ACCESS_KEY=*****"));
    }

    #[test]
    fn other_shapes_are_masked() {
        for line in [
            format!(r#"{{"SecretAccessKey": "{SECRET}", "SessionToken": "{TOKEN}"}}"#),
            format!("Credentials {{ access_key_id: \"{KEY}\", secret_access_key: \"{SECRET}\", session_token: \"{TOKEN}\" }}"),
            format!("x-amz-security-token: {TOKEN}"),
            format!("key {KEY} used"),
        ] {
            let out = redact(&line);
            for v in [KEY, SECRET, TOKEN] {
                assert!(!out.contains(v), "{v} leaked: {out}");
            }
        }
    }

    /// r24 F04 PoC (`redact_gaps::shapes_that_pass_unmasked`) plus the other shapes the review
    /// listed: each value is masked and the text around it is kept.
    #[test]
    fn f04_secret_shapes_are_masked() {
        for (line, want) in [
            (
                format!("AwsCreds {{ region: None, key: Some(\"x\"), secret: Some(\"{SECRET}\"), session_token: Some(\"{TOKEN}\") }}"),
                "AwsCreds { region: None, key: Some(\"x\"), secret: Some(\"*****\"), session_token: Some(\"*****\") }".to_owned(),
            ),
            (
                format!("<Credentials><AccessKeyId>{KEY}</AccessKeyId><SecretAccessKey>{SECRET}</SecretAccessKey><SessionToken>{TOKEN}</SessionToken></Credentials>"),
                "<Credentials><AccessKeyId>*****</AccessKeyId><SecretAccessKey>*****</SecretAccessKey><SessionToken>*****</SessionToken></Credentials>".to_owned(),
            ),
            (
                format!(r#"{{"accessToken": "{TOKEN}", "refreshToken": "{SECRET}", "clientSecret": "{SECRET}", "expiresAt": "2026-12-03T00:00:00Z"}}"#),
                r#"{"accessToken": "*****", "refreshToken": "*****", "clientSecret": "*****", "expiresAt": "2026-12-03T00:00:00Z"}"#.to_owned(),
            ),
            (
                format!(r#""Env":["DB_PASSWORD={SECRET}","API_TOKEN={TOKEN}","STRIPE_SECRET={SECRET}","SIGNING_KEY={SECRET}","TABLE_NAME=orders"]"#),
                r#""Env":["DB_PASSWORD=*****","API_TOKEN=*****","STRIPE_SECRET=*****","SIGNING_KEY=*****","TABLE_NAME=orders"]"#.to_owned(),
            ),
            (
                format!(r#"{{"DB_PASSWORD": "{SECRET}", "LOG_LEVEL": "debug"}}"#),
                r#"{"DB_PASSWORD": "*****", "LOG_LEVEL": "debug"}"#.to_owned(),
            ),
            (
                format!("Authorization: Bearer {TOKEN}"),
                "Authorization: Bearer *****".to_owned(),
            ),
        ] {
            let out = redact(&line);
            assert_eq!(out, want);
            for v in [KEY, SECRET, TOKEN] {
                assert!(!out.contains(v), "{v} leaked: {out}");
            }
        }
    }

    /// Ordinary sam-rs log and status lines pass through the redactor unchanged.
    #[test]
    fn f04_ordinary_lines_are_unchanged() {
        for line in [
            "Building codeuri: /tmp/app/hello_world runtime: python3.12 architecture: x86_64 functions: HelloWorldFunction",
            "Running PythonPipBuilder:ResolveDependencies",
            "Uploading to sam-app/0123456789abcdef0123456789abcdef  1234 / 1234.0  (100.00%)",
            "Mounting /tmp/app/.aws-sam/build/HelloWorldFunction as /var/task:ro,delegated, inside runtime container",
            "Invoking app.lambda_handler (python3.12)",
            "Local image is up-to-date",
            "Using local image: public.ecr.aws/lambda/python:3.12-rapid-x86_64.",
            "START RequestId: 5d2c1c7e-6b3a-4f0c-9b59-6f7c2e1a8d10 Version: $LATEST",
            "Configuration values are: {'stack_name': 'sam-app', 'region': 'us-east-1', 'confirm_changeset': True}",
            "Environment variables overrides data is standard format",
            r#"{"Parameters": {"TABLE_NAME": "orders", "Stage": "dev"}}"#,
            "S3 key: sam-app/template.yaml, KMS key id: alias/aws/s3",
            "Token bucket refilled; tokens available",
            "The authorization header is missing",
            "secret scanning is off for this repo",
            "2026-12-03 09:46:00,123 | Telemetry endpoint configured to be https://example.invalid",
        ] {
            assert_eq!(redact(line), line);
        }
    }

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl<'a> MakeWriter<'a> for Buf {
        type Writer = Buf;
        fn make_writer(&'a self) -> Buf {
            self.clone()
        }
    }

    /// The subscriber `init_logging` installs: the filter, then [`Cap`].
    fn subscriber(sam_log: Option<&str>, buf: &Buf) -> impl Subscriber + Send + Sync {
        use tracing_subscriber::layer::SubscriberExt;
        tracing_subscriber::fmt()
            .with_env_filter(filter(true, sam_log))
            .with_writer(Redacting(buf.clone()))
            .with_ansi(false)
            .finish()
            .with(Cap)
    }

    /// `--debug` and `SAM_LOG=debug`: bollard's DEBUG payload line is not emitted, and a secret
    /// logged by sam-rs itself is masked. r24 F03: module-level directives
    /// (`bollard::docker=debug`, `aws_smithy_runtime::client=trace`) are capped too.
    #[test]
    fn debug_logging_never_prints_secrets() {
        for sam_log in [
            None,
            Some("debug"),
            Some("trace,bollard=trace"),
            Some("warn,sam_local=debug,bollard::docker=debug"),
            Some("trace,bollard::docker=trace,aws_smithy_runtime::client=trace"),
        ] {
            let buf = Buf::default();
            let sub = subscriber(sam_log, &buf);
            tracing::subscriber::with_default(sub, || {
                tracing::debug!(target: "bollard::docker", "{{\"Env\":[\"AWS_SECRET_ACCESS_KEY={SECRET}\"]}}");
                tracing::trace!(target: "aws_smithy_runtime::client::orchestrator", "\"Env\" body");
                tracing::debug!(target: "sam_local::docker", "env AWS_SESSION_TOKEN={TOKEN} key {KEY}");
                tracing::debug!(target: "sam_local::docker", "visible marker");
            });
            let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
            assert!(out.contains("visible marker"), "{sam_log:?}: {out}");
            assert!(
                !out.contains("\"Env\""),
                "{sam_log:?}: capped debug emitted: {out}"
            );
            for v in [KEY, SECRET, TOKEN] {
                assert!(!out.contains(v), "{sam_log:?}: {v} leaked: {out}");
            }
        }
    }
}
