//! A durable-execution emulator fake on `127.0.0.1:0` for the `sam local callback` and
//! `sam local execution` M2 cases. Both sides reach it through
//! `DURABLE_EXECUTIONS_EXTERNAL_EMULATOR_PORT` (upstream's external-emulator mode), so neither
//! starts Docker. It speaks the Lambda REST-JSON durable API the emulator serves (the paths
//! botocore's `lambda` client calls) and records every request it receives.
//!
//! State comes from the case's `durable` key:
//! - `executions`: `{arn: GetDurableExecution response body}`;
//! - `history`: `{arn: GetDurableExecutionHistory response body}` (default `{"Events": []}`
//!   for a known execution);
//! - `callbacks`: callback ids the fake knows;
//! - `error`: `{"status", "code", "message"}` returned for every request instead.
//!
//! Unknown ids get upstream Lambda's 404 `ResourceNotFoundException`.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

const PREFIX: &str = "/2025-12-01/";

#[derive(Clone)]
pub struct FakeDurable {
    pub addr: SocketAddr,
    spec: Arc<Value>,
    log: Arc<Mutex<Vec<Value>>>,
    /// Dropping the last handle's loop closes the listener; `None` in the serving copy, so
    /// the accept thread does not keep its own listener alive.
    accept: Option<Arc<super::fake_aws::AcceptLoop>>,
}

impl FakeDurable {
    pub fn start(spec: &Value) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let addr = listener.local_addr()?;
        let mut fake = FakeDurable {
            addr,
            spec: Arc::new(spec.clone()),
            log: Arc::default(),
            accept: None,
        };
        let f = fake.clone();
        fake.accept = Some(super::fake_aws::serve_until_dropped(
            listener,
            move |conn| {
                let _ = f.serve(conn);
            },
        )?);
        Ok(fake)
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// Every request received, in order: `{"method", "path" (with query), "body"}`.
    pub fn requests(&self) -> Vec<Value> {
        self.log.lock().unwrap().clone()
    }

    fn serve(&self, conn: TcpStream) -> std::io::Result<()> {
        let mut w = conn.try_clone()?;
        let mut r = BufReader::new(conn);
        loop {
            let mut line = String::new();
            if r.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let mut parts = line.split_whitespace();
            let method = parts.next().unwrap_or("").to_owned();
            let target = parts.next().unwrap_or("/").to_owned();
            let mut len = 0usize;
            loop {
                let mut h = String::new();
                r.read_line(&mut h)?;
                let h = h.trim_end();
                if h.is_empty() {
                    break;
                }
                if let Some((k, v)) = h.split_once(':') {
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0; len];
            r.read_exact(&mut body)?;
            self.log.lock().unwrap().push(json!({
                "method": method,
                "path": target,
                "body": String::from_utf8_lossy(&body),
            }));
            let (status, extra, resp) = self.handle(&method, &target);
            let mut head = format!(
                "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nx-amzn-RequestId: 00000000-0000-0000-0000-000000000000\r\n",
                if status == 200 { "OK" } else { "Error" },
                resp.len()
            );
            for (k, v) in extra {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            head.push_str("\r\n");
            w.write_all(head.as_bytes())?;
            w.write_all(resp.as_bytes())?;
            w.flush()?;
        }
    }

    fn handle(&self, method: &str, target: &str) -> (u16, Vec<(String, String)>, String) {
        if let Some(e) = self.spec.get("error") {
            return error(
                e["status"].as_u64().unwrap_or(400) as u16,
                e["code"]
                    .as_str()
                    .unwrap_or("InvalidParameterValueException"),
                e["message"].as_str().unwrap_or(""),
            );
        }
        let path = target.split('?').next().unwrap_or("");
        let rest = path.strip_prefix(PREFIX).unwrap_or("");
        let segs: Vec<String> = rest.split('/').map(url_decode).collect();
        let segs: Vec<&str> = segs.iter().map(String::as_str).collect();
        let execs = &self.spec["executions"];
        let not_found = |what: &str| error(404, "ResourceNotFoundException", what);
        match (method, segs.as_slice()) {
            ("GET", ["durable-executions", arn]) => match execs.get(*arn) {
                Some(v) => (200, vec![], v.to_string()),
                None => not_found(&format!("Execution {arn} not found")),
            },
            ("GET", ["durable-executions", arn, "history"]) => {
                match (self.spec["history"].get(*arn), execs.get(*arn)) {
                    (Some(h), _) => (200, vec![], h.to_string()),
                    (None, Some(_)) => (200, vec![], r#"{"Events": []}"#.into()),
                    _ => not_found(&format!("Execution {arn} not found")),
                }
            }
            ("POST", ["durable-executions", arn, "stop"]) => match execs.get(*arn) {
                Some(_) => (200, vec![], r#"{"StopTimestamp": 1767225600.25}"#.into()),
                None => not_found(&format!("Execution {arn} not found")),
            },
            ("POST", ["durable-execution-callbacks", id, "succeed" | "fail" | "heartbeat"]) => {
                let known = self.spec["callbacks"]
                    .as_array()
                    .is_some_and(|c| c.iter().any(|v| v.as_str() == Some(*id)));
                if known {
                    (200, vec![], "{}".into())
                } else {
                    not_found(&format!("Callback {id} not found"))
                }
            }
            _ => error(
                400,
                "UnknownOperationException",
                &format!("{method} {target}"),
            ),
        }
    }
}

fn error(status: u16, code: &str, message: &str) -> (u16, Vec<(String, String)>, String) {
    (
        status,
        vec![("x-amzn-ErrorType".into(), code.into())],
        json!({"Type": "User", "message": message}).to_string(),
    )
}

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
