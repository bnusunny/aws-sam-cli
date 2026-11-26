//! A small AWS fake on `127.0.0.1` for the M2 checks: the CloudFormation query API, the
//! S3 REST calls and the AWS Signer jobs that `sam package`, `sam deploy` and `sam delete`
//! make. Python sam
//! (botocore) and sam-rs (aws-sdk-rust) both reach it through `AWS_ENDPOINT_URL`, so the
//! two see the same responses. It never forwards anything anywhere.
//!
//! Behaviour: a change set is created complete at once, listing the template's top-level
//! resources (no SAM transform); executing it completes the stack and records one event
//! per resource. Request ids and ARNs are fixed. Unknown requests get a 400 naming the
//! request, so a missing operation shows up in the diff instead of as a hang.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

const ACCOUNT: &str = "123456789012";
/// The account STS `GetCallerIdentity` reports: not the default `AWS::AccountId`, so a case
/// shows whether the CLI resolved it.
pub const STS_ACCOUNT: &str = "111122223333";
const NS: &str = "http://cloudformation.amazonaws.com/doc/2010-05-15/";

#[derive(Default)]
struct StackState {
    id: String,
    status: String,
    template: String,
    parameters: Vec<(String, String)>,
    tags: Vec<(String, String)>,
    events: Vec<Event>,
    outputs: Vec<(String, String)>,
}

struct Event {
    id: String,
    logical_id: String,
    ty: String,
    status: String,
    time: String,
}

struct ChangeSet {
    id: String,
    stack: String,
    kind: String,
    template: String,
    parameters: Vec<(String, String)>,
    tags: Vec<(String, String)>,
    resources: Vec<(String, String)>,
    action: String,
}

#[derive(Default)]
struct State {
    stacks: BTreeMap<String, StackState>,
    change_sets: Vec<ChangeSet>,
    objects: BTreeMap<(String, String), Vec<u8>>,
    log: Vec<String>,
    /// Access key ids seen in SigV4 `Authorization` headers (which credentials signed).
    access_keys: std::collections::BTreeSet<String>,
    /// `GetCallerIdentity` fails (`InvalidClientTokenId`) instead of answering.
    sts_fails: bool,
    /// `127.0.0.1:<port>` of the case's local registry (ECR's proxy endpoint).
    registry: Option<String>,
    /// IAM OIDC identity provider ARNs (`ListOpenIDConnectProviders`).
    oidc_providers: Vec<String>,
    counter: u64,
    /// Seconds of the last event timestamp: every event is at least a second after the
    /// previous one, as `sam deploy` filters events by "after the last one seen".
    clock: i64,
    /// AWS Signer (see the Signer section).
    signer: SignerState,
}

impl State {
    fn tick(&mut self) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or_default();
        self.clock = now.max(self.clock + 1);
        iso(self.clock)
    }
}

/// A running fake. Dropping it leaves the listener thread parked on `accept`; the
/// process ends it.
#[derive(Clone)]
pub struct FakeAws {
    pub addr: SocketAddr,
    state: Arc<Mutex<State>>,
}

impl FakeAws {
    /// Binds `127.0.0.1:0` and serves on background threads.
    pub fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let addr = listener.local_addr()?;
        let state = Arc::new(Mutex::new(State::default()));
        let st = state.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let st = st.clone();
                std::thread::spawn(move || {
                    let _ = serve(conn, &st);
                });
            }
        });
        Ok(FakeAws { addr, state })
    }

    pub fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Adds a bucket object (e.g. a pre-existing artifact).
    pub fn put_object(&self, bucket: &str, key: &str, body: &[u8]) {
        self.state
            .lock()
            .unwrap()
            .objects
            .insert((bucket.into(), key.into()), body.to_vec());
    }

    /// Creates a complete stack with `template` (for delete cases).
    pub fn put_stack(&self, name: &str, template: &str) {
        let mut s = self.state.lock().unwrap();
        let id = stack_arn(name);
        s.stacks.insert(
            name.into(),
            StackState {
                id,
                status: "CREATE_COMPLETE".into(),
                template: template.into(),
                ..Default::default()
            },
        );
    }

    /// A stack as a SAM CLI managed-stack deploy leaves it: `ManagedStackSource=AwsSamCli`
    /// tag, the given parameters, and the outputs evaluated from them.
    pub fn put_managed_stack(&self, name: &str, template: &str, parameters: &[(String, String)]) {
        let mut s = self.state.lock().unwrap();
        s.stacks.insert(
            name.into(),
            StackState {
                id: stack_arn(name),
                status: "CREATE_COMPLETE".into(),
                template: template.into(),
                parameters: parameters.to_vec(),
                tags: vec![("ManagedStackSource".into(), "AwsSamCli".into())],
                outputs: template_outputs(template, name, parameters),
                ..Default::default()
            },
        );
    }

    /// `bucket/key` of every stored object, sorted.
    pub fn object_keys(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .objects
            .keys()
            .map(|(b, k)| format!("{b}/{k}"))
            .collect()
    }

    /// Stack names that exist, with their status.
    pub fn stacks(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .stacks
            .iter()
            .map(|(n, s)| format!("{n} {}", s.status))
            .collect()
    }

    /// Access key ids that signed requests, sorted.
    pub fn access_keys(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .access_keys
            .iter()
            .cloned()
            .collect()
    }

    /// Adds an IAM OIDC identity provider (listed by `ListOpenIDConnectProviders`).
    pub fn put_oidc_provider(&self, arn: &str) {
        self.state.lock().unwrap().oidc_providers.push(arn.into());
    }

    /// Makes STS `GetCallerIdentity` fail, as it does with no or bad credentials.
    pub fn fail_sts(&self) {
        self.state.lock().unwrap().sts_fails = true;
    }

    /// Makes every AWS Signer job end `Failed` (see the Signer section).
    pub fn fail_signer(&self) {
        self.state.lock().unwrap().signer.fails = true;
    }

    /// One line per signing job (see the Signer section); empty when none ran.
    pub fn signing_jobs(&self) -> Vec<String> {
        signing_jobs(&self.state.lock().unwrap())
    }

    /// The local registry ECR's `GetAuthorizationToken` points at (`127.0.0.1:<port>`).
    pub fn set_registry(&self, addr: &str) {
        assert!(
            addr.starts_with("127.0.0.1:"),
            "registry must be on loopback"
        );
        self.state.lock().unwrap().registry = Some(addr.to_owned());
    }

    /// One line per request served (`CFN <Action>` / `S3 <METHOD> <path>`).
    pub fn log(&self) -> Vec<String> {
        self.state.lock().unwrap().log.clone()
    }
}

fn stack_arn(name: &str) -> String {
    format!("arn:aws:cloudformation:us-east-1:{ACCOUNT}:stack/{name}/00000000-0000-0000-0000-000000000001")
}

struct Request {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn read_request(r: &mut BufReader<TcpStream>) -> std::io::Result<Option<Request>> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let target = parts.next().unwrap_or("/").to_owned();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (target, String::new()),
    };
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        r.read_line(&mut h)?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    let mut req = Request {
        method,
        path,
        query,
        headers,
        body: Vec::new(),
    };
    if req
        .header("transfer-encoding")
        .is_some_and(|t| t.eq_ignore_ascii_case("chunked"))
    {
        req.body = read_chunked(r)?;
    } else if let Some(n) = req.header("content-length").and_then(|n| n.parse().ok()) {
        let mut body = vec![0; n];
        r.read_exact(&mut body)?;
        req.body = body;
    }
    if req
        .header("content-encoding")
        .is_some_and(|e| e.contains("aws-chunked"))
    {
        req.body = decode_aws_chunked(&req.body);
    }
    Ok(Some(req))
}

fn read_chunked(r: &mut BufReader<TcpStream>) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut size = String::new();
        r.read_line(&mut size)?;
        let n =
            usize::from_str_radix(size.trim().split(';').next().unwrap_or("0"), 16).unwrap_or(0);
        if n == 0 {
            // Trailers until the blank line.
            loop {
                let mut t = String::new();
                if r.read_line(&mut t)? == 0 || t.trim().is_empty() {
                    break;
                }
            }
            return Ok(out);
        }
        let mut chunk = vec![0; n + 2];
        r.read_exact(&mut chunk)?;
        out.extend_from_slice(&chunk[..n]);
    }
}

/// `Content-Encoding: aws-chunked` (SigV4 streaming / flexible checksums): `<hex>[;ext]\r\n
/// <data>\r\n ... 0\r\n<trailers>\r\n\r\n`.
fn decode_aws_chunked(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < body.len() {
        let Some(nl) = body[i..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let head = String::from_utf8_lossy(&body[i..i + nl]).into_owned();
        let n =
            usize::from_str_radix(head.split(';').next().unwrap_or("0").trim(), 16).unwrap_or(0);
        i += nl + 2;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&body[i..(i + n).min(body.len())]);
        i += n + 2;
    }
    out
}

fn serve(conn: TcpStream, state: &Mutex<State>) -> std::io::Result<()> {
    let mut w = conn.try_clone()?;
    let mut r = BufReader::new(conn);
    while let Some(req) = read_request(&mut r)? {
        if req
            .header("expect")
            .is_some_and(|e| e.eq_ignore_ascii_case("100-continue"))
        {
            // The body was already read above only if the client sent it; botocore and
            // the Rust SDK send it without waiting, so no interim response is needed.
        }
        let (status, headers, body) = handle(&req, state);
        let mut head = format!(
            "HTTP/1.1 {status} {}\r\nContent-Length: {}\r\nx-amzn-RequestId: 00000000-0000-0000-0000-000000000000\r\n",
            reason(status),
            body.len()
        );
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        w.write_all(head.as_bytes())?;
        if req.method != "HEAD" {
            w.write_all(&body)?;
        }
        w.flush()?;
    }
    Ok(())
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Status",
    }
}

type Response = (u16, Vec<(String, String)>, Vec<u8>);

fn handle(req: &Request, state: &Mutex<State>) -> Response {
    let form = if req.method == "POST" && req.path == "/" {
        parse_form(&String::from_utf8_lossy(&req.body))
    } else {
        Vec::new()
    };
    if let Some(cred) = req
        .header("authorization")
        .and_then(|a| a.split("Credential=").nth(1))
        .and_then(|c| c.split('/').next())
    {
        state.lock().unwrap().access_keys.insert(cred.to_owned());
    }
    if req.path == "/signing-jobs" || req.path.starts_with("/signing-jobs/") {
        return signer(req, state);
    }
    if let Some(op) = req
        .header("x-amz-target")
        .and_then(|t| t.strip_prefix("AmazonEC2ContainerRegistry_V20150921."))
    {
        state.lock().unwrap().log.push(format!("ECR {op}"));
        return ecr(op, &req.body, state);
    }
    // Secrets Manager (JSON 1.1): only `GetSecretValue` of the pipeline user's key secret,
    // which the stage stack "creates" with a fixed access key pair.
    if let Some(op) = req
        .header("x-amz-target")
        .and_then(|t| t.strip_prefix("secretsmanager."))
    {
        let op = op.to_owned();
        state
            .lock()
            .unwrap()
            .log
            .push(format!("SecretsManager {op}"));
        let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        let id = body["SecretId"].as_str().unwrap_or("").to_owned();
        let json = |status: u16, v: Value| -> Response {
            (
                status,
                vec![("Content-Type".into(), "application/x-amz-json-1.1".into())],
                v.to_string().into_bytes(),
            )
        };
        if op == "GetSecretValue" && id.starts_with("arn:aws:secretsmanager:") {
            let secret = serde_json::json!({
                "aws_access_key_id": "AKIAM2PIPELINEUSER01",
                "aws_secret_access_key": "m2/pipeline/user/secret/access/key/000"
            });
            return json(
                200,
                serde_json::json!({
                    "ARN": id,
                    "Name": id.rsplit(':').next().unwrap_or(""),
                    "VersionId": "00000000-0000-0000-0000-000000000001",
                    "SecretString": secret.to_string(),
                    "VersionStages": ["AWSCURRENT"],
                    "CreatedDate": 1714979289.0
                }),
            );
        }
        return json(
            400,
            serde_json::json!({
                "__type": "ResourceNotFoundException",
                "message": "Secrets Manager can't find the specified secret."
            }),
        );
    }
    if let Some(action) = get(&form, "Action") {
        let action = action.to_owned();
        if action == "ListOpenIDConnectProviders" {
            let mut st = state.lock().unwrap();
            st.log.push("IAM ListOpenIDConnectProviders".into());
            let list: String = st
                .oidc_providers
                .iter()
                .map(|a| format!("<member><Arn>{}</Arn></member>", xml_escape(a)))
                .collect();
            return cfn_ok(
                &action,
                &format!("<OpenIDConnectProviderList>{list}</OpenIDConnectProviderList>"),
            );
        }
        if action == "GetCallerIdentity" {
            let mut st = state.lock().unwrap();
            st.log.push("STS GetCallerIdentity".into());
            if st.sts_fails {
                return cfn_err(
                    "InvalidClientTokenId",
                    "The security token included in the request is invalid.",
                );
            }
            return cfn_ok(
                &action,
                &format!("<Arn>arn:aws:iam::{STS_ACCOUNT}:user/m2</Arn><UserId>AIDAM2FAKE</UserId><Account>{STS_ACCOUNT}</Account>"),
            );
        }
        state.lock().unwrap().log.push(format!("CFN {action}"));
        return cloudformation(&action, &form, state);
    }
    state
        .lock()
        .unwrap()
        .log
        .push(format!("S3 {} {}", req.method, req.path));
    s3(req, state)
}

/// ECR (JSON 1.1). `GetAuthorizationToken` hands out a dummy token whose proxy endpoint is
/// the case's local registry (`registry` in case.json), so `docker login` / `push` stay on
/// 127.0.0.1; without a registry it fails as an account without ECR access would.
fn ecr(op: &str, body: &[u8], state: &Mutex<State>) -> Response {
    let json = |status: u16, body: String| -> Response {
        (
            status,
            vec![("Content-Type".into(), "application/x-amz-json-1.1".into())],
            body.into_bytes(),
        )
    };
    let err = |code: &str, msg: &str| {
        json(
            400,
            format!("{{\"__type\":\"{code}\",\"message\":\"{msg}\"}}"),
        )
    };
    match op {
        "GetAuthorizationToken" => {
            let st = state.lock().unwrap();
            match &st.registry {
                // base64("AWS:m2-dummy-token")
                Some(r) => json(
                    200,
                    format!(
                        "{{\"authorizationData\":[{{\"authorizationToken\":\"QVdTOm0yLWR1bW15LXRva2Vu\",\"expiresAt\":4102444800.0,\"proxyEndpoint\":\"http://{r}\"}}]}}"
                    ),
                ),
                None => err(
                    "AccessDeniedException",
                    "m2 fake: no local registry for this case",
                ),
            }
        }
        "DeleteRepository" => {
            // Every repository "exists" (the companion stack's are not tracked here).
            let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            let name = v["repositoryName"].as_str().unwrap_or("").to_owned();
            json(
                200,
                format!(
                    "{{\"repository\":{{\"repositoryName\":{},\"registryId\":\"{ACCOUNT}\",\"repositoryArn\":\"arn:aws:ecr:us-east-1:{ACCOUNT}:repository/{}\",\"repositoryUri\":\"{ACCOUNT}.dkr.ecr.us-east-1.amazonaws.com/{}\"}}}}",
                    Value::String(name.clone()),
                    name,
                    name
                ),
            )
        }
        other => err(
            "InvalidAction",
            &format!("m2 fake: unsupported ECR operation {other}"),
        ),
    }
}

fn parse_form(s: &str) -> Vec<(String, String)> {
    s.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (url_decode(k), url_decode(v))
        })
        .collect()
}

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                let h = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(h, 16) {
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

fn get<'a>(form: &'a [(String, String)], key: &str) -> Option<&'a str> {
    form.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// `Prefix.member.N.<Field>` lists.
fn members(form: &[(String, String)], prefix: &str, field: &str) -> Vec<String> {
    let mut out: Vec<(usize, String)> = form
        .iter()
        .filter_map(|(k, v)| {
            let rest = k.strip_prefix(prefix)?.strip_prefix(".member.")?;
            let (n, f) = rest.split_once('.').unwrap_or((rest, ""));
            (f == field).then(|| (n.parse().unwrap_or(0), v.clone()))
        })
        .collect();
    out.sort_by_key(|(n, _)| *n);
    out.into_iter().map(|(_, v)| v).collect()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn cfn_ok(action: &str, inner: &str) -> Response {
    let body = format!(
        "<{action}Response xmlns=\"{NS}\"><{action}Result>{inner}</{action}Result><ResponseMetadata><RequestId>00000000-0000-0000-0000-000000000000</RequestId></ResponseMetadata></{action}Response>"
    );
    (
        200,
        vec![("Content-Type".into(), "text/xml".into())],
        body.into_bytes(),
    )
}

fn cfn_err(code: &str, message: &str) -> Response {
    let body = format!(
        "<ErrorResponse xmlns=\"{NS}\"><Error><Type>Sender</Type><Code>{code}</Code><Message>{}</Message></Error><RequestId>00000000-0000-0000-0000-000000000000</RequestId></ErrorResponse>",
        xml_escape(message)
    );
    (
        400,
        vec![("Content-Type".into(), "text/xml".into())],
        body.into_bytes(),
    )
}

fn iso(s: i64) -> String {
    let (days, rem) = (s.div_euclid(86_400), s.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.000Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Top-level `(logical id, type)` of a template body.
fn template_resources(body: &str) -> Vec<(String, String)> {
    let Ok(doc) = sam_template::yaml::load_template(body, sam_template::yaml::LoadMode::Cli) else {
        return Vec::new();
    };
    doc.get("Resources")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(k, v)| {
            (
                k.clone(),
                v.get("Type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            )
        })
        .collect()
}

/// Top-level `(logical id, type, physical id)`: an ECR repository's physical id is its
/// `RepositoryName`, anything else `<logical id>-physical`.
fn template_resource_names(body: &str) -> Vec<(String, String, String)> {
    let Ok(doc) = sam_template::yaml::load_template(body, sam_template::yaml::LoadMode::Cli) else {
        return Vec::new();
    };
    doc.get("Resources")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(k, v)| {
            let ty = v
                .get("Type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let physical = v
                .get("Properties")
                .and_then(|p| p.get("RepositoryName"))
                .and_then(Value::as_str)
                .filter(|_| ty == "AWS::ECR::Repository")
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{k}-physical"));
            (k.clone(), ty, physical)
        })
        .collect()
}

/// The template's `Outputs` as the fake "deploys" them: plain strings as written; `Ref` to a
/// parameter is its value (`parameters`, else the parameter's `Default`); `Ref` to a resource
/// is a bucket-name-shaped `<id>-m2`; `Fn::GetAtt [X, Arn]` of an IAM user/role, S3
/// bucket, ECR repository or OIDC provider is a fixed ARN; `Fn::If` and `Conditions`
/// (`Fn::Equals`/`Not`/`And`/`Or`/`Condition`) are evaluated, and an output whose
/// `Condition` is false is left out. Anything else is `resolved:<json>`.
fn template_outputs(
    body: &str,
    stack: &str,
    parameters: &[(String, String)],
) -> Vec<(String, String)> {
    let Ok(doc) = sam_template::yaml::load_template(body, sam_template::yaml::LoadMode::Cli) else {
        return Vec::new();
    };
    let ev = Evaluator {
        doc: &doc,
        stack,
        parameters,
    };
    doc.get("Outputs")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, v)| {
            v.get("Condition")
                .and_then(Value::as_str)
                .is_none_or(|c| ev.condition(c))
        })
        .map(|(k, v)| {
            let value = match v.get("Value") {
                Some(other) => ev.value(other),
                None => String::new(),
            };
            (k.clone(), value)
        })
        .collect()
}

struct Evaluator<'a> {
    doc: &'a Value,
    stack: &'a str,
    parameters: &'a [(String, String)],
}

impl Evaluator<'_> {
    fn param(&self, name: &str) -> Option<String> {
        if let Some((_, v)) = self.parameters.iter().find(|(k, _)| k == name) {
            return Some(v.clone());
        }
        let p = self.doc.get("Parameters")?.get(name)?;
        Some(match p.get("Default") {
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => String::new(),
        })
    }

    fn condition(&self, name: &str) -> bool {
        self.doc
            .get("Conditions")
            .and_then(|c| c.get(name))
            .is_some_and(|c| self.truth(c))
    }

    fn truth(&self, v: &Value) -> bool {
        let Some(obj) = v.as_object() else {
            return false;
        };
        if let Some(c) = obj.get("Condition").and_then(Value::as_str) {
            return self.condition(c);
        }
        let args = |k: &str| {
            obj.get(k)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        if obj.contains_key("Fn::Equals") {
            let a = args("Fn::Equals");
            return a.len() == 2 && self.value(&a[0]) == self.value(&a[1]);
        }
        if obj.contains_key("Fn::Not") {
            return !args("Fn::Not").first().is_some_and(|x| self.truth(x));
        }
        if obj.contains_key("Fn::And") {
            return args("Fn::And").iter().all(|x| self.truth(x));
        }
        if obj.contains_key("Fn::Or") {
            return args("Fn::Or").iter().any(|x| self.truth(x));
        }
        false
    }

    fn value(&self, v: &Value) -> String {
        match v {
            Value::String(s) => s.clone(),
            Value::Object(o) => {
                if let Some(r) = o.get("Ref").and_then(Value::as_str) {
                    return match self.param(r) {
                        Some(p) => p,
                        None => self.physical_id(r),
                    };
                }
                if let Some(a) = o.get("Fn::If").and_then(Value::as_array) {
                    if a.len() == 3 {
                        let c = a[0].as_str().unwrap_or("");
                        return self.value(if self.condition(c) { &a[1] } else { &a[2] });
                    }
                }
                if let Some(a) = o.get("Fn::GetAtt") {
                    let parts: Vec<String> = match a {
                        Value::Array(x) => x
                            .iter()
                            .filter_map(|p| p.as_str().map(str::to_owned))
                            .collect(),
                        Value::String(s) => s.splitn(2, '.').map(str::to_owned).collect(),
                        _ => Vec::new(),
                    };
                    if parts.len() == 2 && parts[1] == "Arn" {
                        if let Some(arn) = self.arn(&parts[0]) {
                            return arn;
                        }
                    }
                }
                format!("resolved:{v}")
            }
            other => format!("resolved:{other}"),
        }
    }

    fn resource_type(&self, id: &str) -> Option<&str> {
        self.doc.get("Resources")?.get(id)?.get("Type")?.as_str()
    }

    /// `Ref` of a resource: a Secrets Manager secret is its ARN, the rest `<id>-m2`.
    fn physical_id(&self, id: &str) -> String {
        match self.resource_type(id) {
            Some("AWS::SecretsManager::Secret") => format!(
                "arn:aws:secretsmanager:us-east-1:{ACCOUNT}:secret:{}-{id}-M2",
                self.stack
            ),
            _ => format!("{}-m2", id.to_lowercase()),
        }
    }

    fn arn(&self, id: &str) -> Option<String> {
        let stack = self.stack;
        Some(match self.resource_type(id)? {
            "AWS::IAM::User" => format!("arn:aws:iam::{ACCOUNT}:user/{stack}-{id}-M2"),
            "AWS::IAM::Role" => format!("arn:aws:iam::{ACCOUNT}:role/{stack}-{id}-M2"),
            "AWS::S3::Bucket" => format!("arn:aws:s3:::{}-{}-m2", stack, id.to_lowercase()),
            "AWS::ECR::Repository" => format!(
                "arn:aws:ecr:us-east-1:{ACCOUNT}:repository/{}-{}-m2",
                stack,
                id.to_lowercase()
            ),
            _ => return None,
        })
    }
}

fn stack_xml(name: &str, s: &StackState) -> String {
    let mut x = format!(
        "<member><StackName>{name}</StackName><StackId>{}</StackId><CreationTime>2024-05-06T07:08:09.000Z</CreationTime><StackStatus>{}</StackStatus><DisableRollback>false</DisableRollback><EnableTerminationProtection>false</EnableTerminationProtection>",
        s.id, s.status
    );
    x.push_str("<Parameters>");
    for (k, v) in &s.parameters {
        x.push_str(&format!(
            "<member><ParameterKey>{}</ParameterKey><ParameterValue>{}</ParameterValue></member>",
            xml_escape(k),
            xml_escape(v)
        ));
    }
    x.push_str("</Parameters><Outputs>");
    for (k, v) in &s.outputs {
        x.push_str(&format!(
            "<member><OutputKey>{}</OutputKey><OutputValue>{}</OutputValue><Description>{}</Description></member>",
            xml_escape(k),
            xml_escape(v),
            xml_escape(k)
        ));
    }
    x.push_str("</Outputs><Tags>");
    for (k, v) in &s.tags {
        x.push_str(&format!(
            "<member><Key>{}</Key><Value>{}</Value></member>",
            xml_escape(k),
            xml_escape(v)
        ));
    }
    x.push_str("</Tags></member>");
    x
}

fn cloudformation(action: &str, form: &[(String, String)], state: &Mutex<State>) -> Response {
    let mut st = state.lock().unwrap();
    let name = get(form, "StackName").unwrap_or("").to_owned();
    let name = st
        .stacks
        .iter()
        .find(|(_, s)| s.id == name)
        .map(|(n, _)| n.clone())
        .unwrap_or(name);
    let missing = || {
        cfn_err(
            "ValidationError",
            &format!("Stack with id {name} does not exist"),
        )
    };
    match action {
        "DescribeStacks" => match st.stacks.get(&name) {
            Some(s) => cfn_ok(action, &format!("<Stacks>{}</Stacks>", stack_xml(&name, s))),
            None => missing(),
        },
        "CreateChangeSet" => {
            let template = match (get(form, "TemplateBody"), get(form, "TemplateURL")) {
                (Some(b), _) => b.to_owned(),
                (None, Some(url)) => {
                    // `https://s3.<region>.amazonaws.com/<bucket>/<key>` or virtual-hosted.
                    let found = st
                        .objects
                        .iter()
                        .find(|((b, k), _)| url.contains(b.as_str()) && url.ends_with(k.as_str()))
                        .map(|(_, v)| String::from_utf8_lossy(v).into_owned());
                    match found {
                        Some(t) => t,
                        None => return cfn_err("ValidationError", "TemplateURL must reference a valid S3 object to which you have access."),
                    }
                }
                _ => return cfn_err("ValidationError", "Either Template URL or Template Body must be specified."),
            };
            let cs_name = get(form, "ChangeSetName").unwrap_or("cs").to_owned();
            let kind = get(form, "ChangeSetType").unwrap_or("UPDATE").to_owned();
            st.counter += 1;
            let id = format!(
                "arn:aws:cloudformation:us-east-1:{ACCOUNT}:changeSet/{cs_name}/00000000-0000-0000-0000-{:012}",
                st.counter
            );
            let keys = members(form, "Parameters", "ParameterKey");
            let values = members(form, "Parameters", "ParameterValue");
            let parameters: Vec<(String, String)> = keys.into_iter().zip(values).collect();
            let tags: Vec<(String, String)> = members(form, "Tags", "Key")
                .into_iter()
                .zip(members(form, "Tags", "Value"))
                .collect();
            let resources = template_resources(&template);
            if kind == "CREATE"
                && st
                    .stacks
                    .get(&name)
                    .is_some_and(|s| s.status != "REVIEW_IN_PROGRESS")
            {
                return cfn_err(
                    "AlreadyExistsException",
                    &format!("Stack [{name}] already exists and cannot be created again with the changeSet [{cs_name}]."),
                );
            }
            if kind == "CREATE" && !st.stacks.contains_key(&name) {
                let time = st.tick();
                st.stacks.insert(
                    name.clone(),
                    StackState {
                        id: stack_arn(&name),
                        status: "REVIEW_IN_PROGRESS".into(),
                        events: vec![Event {
                            id: "event-0".into(),
                            logical_id: name.clone(),
                            ty: "AWS::CloudFormation::Stack".into(),
                            status: "REVIEW_IN_PROGRESS".into(),
                            time,
                        }],
                        ..Default::default()
                    },
                );
            }
            let action_word = if kind == "CREATE" { "Add" } else { "Modify" };
            st.change_sets.push(ChangeSet {
                id: id.clone(),
                stack: name.clone(),
                kind,
                template,
                parameters,
                tags,
                resources,
                action: action_word.into(),
            });
            cfn_ok(
                action,
                &format!("<Id>{id}</Id><StackId>{}</StackId>", stack_arn(&name)),
            )
        }
        "DescribeChangeSet" => {
            let cs_name = get(form, "ChangeSetName").unwrap_or("");
            let Some(cs) = st
                .change_sets
                .iter()
                .find(|c| c.id == cs_name || c.id.contains(&format!("/{cs_name}/")))
            else {
                return cfn_err("ChangeSetNotFound", &format!("ChangeSet [{cs_name}] does not exist"));
            };
            let mut changes = String::new();
            for (lid, ty) in &cs.resources {
                let replacement = if cs.action == "Modify" {
                    "<Replacement>False</Replacement>"
                } else {
                    ""
                };
                changes.push_str(&format!(
                    "<member><Type>Resource</Type><ResourceChange><Action>{}</Action><LogicalResourceId>{}</LogicalResourceId><ResourceType>{}</ResourceType>{replacement}</ResourceChange></member>",
                    cs.action,
                    xml_escape(lid),
                    xml_escape(ty)
                ));
            }
            let (status, reason) = if cs.resources.is_empty() {
                (
                    "FAILED",
                    "<StatusReason>The submitted information didn't contain changes. Submit different information to create a change set.</StatusReason>",
                )
            } else {
                ("CREATE_COMPLETE", "")
            };
            let inner = format!(
                "<ChangeSetName>{}</ChangeSetName><ChangeSetId>{}</ChangeSetId><StackId>{}</StackId><StackName>{}</StackName><ExecutionStatus>AVAILABLE</ExecutionStatus><Status>{status}</Status>{reason}<Changes>{changes}</Changes>",
                cs.id.split('/').nth(1).unwrap_or(""),
                cs.id,
                stack_arn(&cs.stack),
                cs.stack
            );
            cfn_ok(action, &inner)
        }
        "ExecuteChangeSet" => {
            let cs_name = get(form, "ChangeSetName").unwrap_or("").to_owned();
            let Some(i) = st
                .change_sets
                .iter()
                .position(|c| c.id == cs_name || c.id.contains(&format!("/{cs_name}/")))
            else {
                return cfn_err("ChangeSetNotFound", &format!("ChangeSet [{cs_name}] does not exist"));
            };
            let cs = st.change_sets.remove(i);
            let (progress, done) = if cs.kind == "CREATE" {
                ("CREATE_IN_PROGRESS", "CREATE_COMPLETE")
            } else {
                ("UPDATE_IN_PROGRESS", "UPDATE_COMPLETE")
            };
            let mut events = st
                .stacks
                .get_mut(&cs.stack)
                .map(|s| std::mem::take(&mut s.events))
                .unwrap_or_default();
            let mut n = events.len();
            let mut ev = |st: &mut State, lid: &str, ty: &str, status: &str| {
                n += 1;
                Event {
                    id: format!("event-{n}"),
                    logical_id: lid.into(),
                    ty: ty.into(),
                    status: status.into(),
                    time: st.tick(),
                }
            };
            events.push(ev(&mut st, &cs.stack, "AWS::CloudFormation::Stack", progress));
            for (lid, ty) in &cs.resources {
                events.push(ev(&mut st, lid, ty, progress));
                events.push(ev(&mut st, lid, ty, done));
            }
            events.push(ev(&mut st, &cs.stack, "AWS::CloudFormation::Stack", done));
            let outputs = template_outputs(&cs.template, &cs.stack, &cs.parameters);
            let stack = st.stacks.entry(cs.stack.clone()).or_default();
            stack.id = stack_arn(&cs.stack);
            stack.status = done.into();
            stack.template = cs.template;
            stack.parameters = cs.parameters;
            stack.tags = cs.tags;
            stack.outputs = outputs;
            stack.events = events;
            cfn_ok(action, "")
        }
        "DescribeStackEvents" => match st.stacks.get(&name) {
            Some(s) => {
                let mut x = String::from("<StackEvents>");
                for e in s.events.iter().rev() {
                    x.push_str(&format!(
                        "<member><StackId>{}</StackId><EventId>{}</EventId><StackName>{name}</StackName><LogicalResourceId>{}</LogicalResourceId><PhysicalResourceId>{}</PhysicalResourceId><ResourceType>{}</ResourceType><Timestamp>{}</Timestamp><ResourceStatus>{}</ResourceStatus></member>",
                        s.id, e.id, xml_escape(&e.logical_id), if e.ty == "AWS::CloudFormation::Stack" { s.id.clone() } else { format!("{}-physical", xml_escape(&e.logical_id)) }, xml_escape(&e.ty), e.time, e.status
                    ));
                }
                x.push_str("</StackEvents>");
                cfn_ok(action, &x)
            }
            None => missing(),
        },
        "GetTemplate" => match st.stacks.get(&name) {
            Some(s) => cfn_ok(
                action,
                &format!(
                    "<TemplateBody>{}</TemplateBody><StagesAvailable><member>Original</member><member>Processed</member></StagesAvailable>",
                    xml_escape(&s.template)
                ),
            ),
            None => missing(),
        },
        "DeleteStack" => {
            st.stacks.remove(&name);
            cfn_ok(action, "")
        }
        "ListChangeSets" => cfn_ok(action, "<Summaries/>"),
        // `create_stack` (the `--resolve-image-repos` companion stack) completes at once;
        // `update_stack` (that companion stack, or `sam pipeline bootstrap` on an existing
        // stage stack) is applied at once, and the same template, parameters and tags is
        // CloudFormation's "No updates" error.
        "CreateStack" | "UpdateStack" => {
            let exists = st.stacks.contains_key(&name);
            if action == "CreateStack" && exists {
                return cfn_err("AlreadyExistsException", &format!("Stack [{name}] already exists"));
            }
            if action == "UpdateStack" && !exists {
                return missing();
            }
            let template = match (get(form, "TemplateBody"), get(form, "TemplateURL")) {
                (Some(b), _) => b.to_owned(),
                (None, Some(url)) => {
                    let found = st
                        .objects
                        .iter()
                        .find(|((b, k), _)| url.contains(b.as_str()) && url.ends_with(k.as_str()))
                        .map(|(_, v)| String::from_utf8_lossy(v).into_owned());
                    match found {
                        Some(t) => t,
                        None => return cfn_err("ValidationError", "TemplateURL must reference a valid S3 object to which you have access."),
                    }
                }
                _ => return cfn_err("ValidationError", "Either Template URL or Template Body must be specified."),
            };
            let parameters: Vec<(String, String)> = members(form, "Parameters", "ParameterKey")
                .into_iter()
                .zip(members(form, "Parameters", "ParameterValue"))
                .collect();
            let tags: Vec<(String, String)> = members(form, "Tags", "Key")
                .into_iter()
                .zip(members(form, "Tags", "Value"))
                .collect();
            if action == "UpdateStack"
                && st.stacks.get(&name).is_some_and(|s| {
                    s.template == template && s.parameters == parameters && s.tags == tags
                })
            {
                return cfn_err("ValidationError", "No updates are to be performed.");
            }
            let time = st.tick();
            let outputs = template_outputs(&template, &name, &parameters);
            let stack = st.stacks.entry(name.clone()).or_default();
            if action == "CreateStack" {
                stack.id = stack_arn(&name);
                stack.status = "CREATE_COMPLETE".into();
            } else {
                let n = stack.events.len();
                stack.events.push(Event {
                    id: format!("event-{}", n + 1),
                    logical_id: name.clone(),
                    ty: "AWS::CloudFormation::Stack".into(),
                    status: "UPDATE_COMPLETE".into(),
                    time,
                });
                stack.status = "UPDATE_COMPLETE".into();
            }
            stack.outputs = outputs;
            stack.template = template;
            stack.parameters = parameters;
            stack.tags = tags;
            let id = stack.id.clone();
            cfn_ok(action, &format!("<StackId>{id}</StackId>"))
        }
        "ListStackResources" => match st.stacks.get(&name) {
            Some(s) => {
                let mut x = String::from("<StackResourceSummaries>");
                for (lid, ty, physical) in template_resource_names(&s.template) {
                    x.push_str(&format!(
                        "<member><LogicalResourceId>{}</LogicalResourceId><PhysicalResourceId>{}</PhysicalResourceId><ResourceType>{}</ResourceType><LastUpdatedTimestamp>2024-05-06T07:08:09.000Z</LastUpdatedTimestamp><ResourceStatus>CREATE_COMPLETE</ResourceStatus></member>",
                        xml_escape(&lid), xml_escape(&physical), xml_escape(&ty)
                    ));
                }
                x.push_str("</StackResourceSummaries>");
                cfn_ok(action, &x)
            }
            None => missing(),
        },
        // Only the stage stack's `OidcProvider` (an `AWS::IAM::OIDCProvider` whose condition
        // held when it was deployed) is known: its physical id is the provider ARN.
        "DescribeStackResource" => {
            let lid = get(form, "LogicalResourceId").unwrap_or("").to_owned();
            let Some(stack) = st.stacks.get(&name) else {
                return missing();
            };
            let url = stack
                .parameters
                .iter()
                .find(|(k, _)| k == "OidcProviderUrl")
                .map(|(_, v)| v.trim_start_matches("https://").to_owned());
            let created = stack
                .parameters
                .iter()
                .any(|(k, v)| k == "CreateNewOidcProvider" && v == "true");
            match (lid.as_str(), url, created) {
                ("OidcProvider", Some(url), true) => cfn_ok(
                    action,
                    &format!(
                        "<StackResourceDetail><StackName>{name}</StackName><StackId>{}</StackId><LogicalResourceId>OidcProvider</LogicalResourceId><PhysicalResourceId>arn:aws:iam::{ACCOUNT}:oidc-provider/{}</PhysicalResourceId><ResourceType>AWS::IAM::OIDCProvider</ResourceType><LastUpdatedTimestamp>2024-05-06T07:08:09.000Z</LastUpdatedTimestamp><ResourceStatus>CREATE_COMPLETE</ResourceStatus></StackResourceDetail>",
                        stack.id,
                        xml_escape(&url)
                    ),
                ),
                _ => cfn_err(
                    "ValidationError",
                    &format!("Resource {lid} does not exist for stack {name}"),
                ),
            }
        }
        other => cfn_err("InvalidAction", &format!("m2 fake: unsupported CloudFormation action {other}")),
    }
}

fn s3_err(status: u16, code: &str, message: &str) -> Response {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Error><Code>{code}</Code><Message>{message}</Message><RequestId>0</RequestId></Error>"
    );
    (
        status,
        vec![("Content-Type".into(), "application/xml".into())],
        body.into_bytes(),
    )
}

fn s3(req: &Request, state: &Mutex<State>) -> Response {
    let path = url_decode(req.path.trim_start_matches('/'));
    let (bucket, key) = match path.split_once('/') {
        Some((b, k)) => (b.to_owned(), k.to_owned()),
        None => (path.clone(), String::new()),
    };
    let mut st = state.lock().unwrap();
    let xml = |body: String| -> Response {
        (
            200,
            vec![("Content-Type".into(), "application/xml".into())],
            body.into_bytes(),
        )
    };
    match (req.method.as_str(), key.is_empty()) {
        ("GET", false) if req.query.split('&').any(|q| q == "tagging" || q == "tagging=") => {
            match object_version(&st, &bucket, &key) {
                Some(v) => (
                    200,
                    vec![
                        ("Content-Type".into(), "application/xml".into()),
                        ("x-amz-version-id".into(), v),
                    ],
                    b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Tagging xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><TagSet/></Tagging>".to_vec(),
                ),
                None => s3_err(404, "NoSuchKey", "The specified key does not exist."),
            }
        }
        ("HEAD", false) | ("GET", false) => match st.objects.get(&(bucket.clone(), key.clone())) {
            Some(b) => (
                200,
                vec![
                    ("ETag".into(), format!("\"{}\"", md5_hex(b))),
                    ("Content-Type".into(), "binary/octet-stream".into()),
                ],
                if req.method == "GET" { b.clone() } else { Vec::new() },
            ),
            None if req.method == "HEAD" => (404, vec![], Vec::new()),
            None => s3_err(404, "NoSuchKey", "The specified key does not exist."),
        },
        ("PUT", false) => {
            let etag = md5_hex(&req.body);
            st.signer.versions += 1;
            let version = format!("v{}", st.signer.versions);
            st.signer
                .object_versions
                .insert((bucket.clone(), key.clone()), version);
            st.objects.insert((bucket, key), req.body.clone());
            (200, vec![("ETag".into(), format!("\"{etag}\""))], Vec::new())
        }
        ("DELETE", false) => {
            st.objects.remove(&(bucket, key));
            (204, vec![], Vec::new())
        }
        ("HEAD", true) => (200, vec![("x-amz-bucket-region".into(), "us-east-1".into())], Vec::new()),
        ("GET", true) if req.query.contains("location") => xml(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<LocationConstraint xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"/>".into(),
        ),
        ("GET", true) => {
            let q = parse_form(&req.query);
            let prefix = get(&q, "prefix").unwrap_or("").to_owned();
            let mut x = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>{bucket}</Name><Prefix>{}</Prefix><IsTruncated>false</IsTruncated>", xml_escape(&prefix));
            let mut n = 0;
            for ((b, k), v) in st.objects.iter() {
                if b == &bucket && k.starts_with(&prefix) {
                    n += 1;
                    x.push_str(&format!(
                        "<Contents><Key>{}</Key><Size>{}</Size><ETag>\"{}\"</ETag></Contents>",
                        xml_escape(k),
                        v.len(),
                        md5_hex(v)
                    ));
                }
            }
            x.push_str(&format!("<KeyCount>{n}</KeyCount></ListBucketResult>"));
            xml(x)
        }
        ("POST", true) if req.query.contains("delete") => {
            let body = String::from_utf8_lossy(&req.body).into_owned();
            let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">");
            for part in body.split("<Key>").skip(1) {
                let k = part.split("</Key>").next().unwrap_or("").to_owned();
                st.objects.remove(&(bucket.clone(), k.clone()));
                out.push_str(&format!("<Deleted><Key>{k}</Key></Deleted>"));
            }
            out.push_str("</DeleteResult>");
            xml(out)
        }
        _ => s3_err(
            400,
            "NotImplemented",
            &format!("m2 fake: unsupported S3 request {} /{path}?{}", req.method, req.query),
        ),
    }
}

fn md5_hex(b: &[u8]) -> String {
    use md5::{Digest, Md5};
    hex::encode(Md5::digest(b))
}

// ---------------------------------------------------------------------------------------
// AWS Signer (`--signing-profiles`): the REST-JSON `StartSigningJob` (POST /signing-jobs)
// and `DescribeSigningJob` (GET /signing-jobs/{jobId}). A job completes at once: it copies
// the source object version to `<destination prefix><jobId>.zip` in the same fake S3 and is
// `Succeeded`, or `Failed` with a reason when the case sets `signer_fails`. Job ids are
// deterministic and carry the profile name and owner, so the packaged template shows
// which profile signed what. Objects get a version id (`v<N>`) per PUT, reported by
// GetObjectTagging as `x-amz-version-id` (upstream's `get_version_of_artifact`).

#[derive(Default)]
struct SignerState {
    fails: bool,
    jobs: Vec<SigningJob>,
    /// Version ids of objects written by PUT (`put_object` objects get one on first use).
    object_versions: BTreeMap<(String, String), String>,
    versions: u64,
}

struct SigningJob {
    id: String,
    profile_name: String,
    profile_owner: Option<String>,
    bucket: String,
    key: String,
    version: String,
    dest_bucket: String,
    signed_key: Option<String>,
    status: &'static str,
    reason: Option<String>,
}

fn object_version(st: &State, bucket: &str, key: &str) -> Option<String> {
    let k = (bucket.to_owned(), key.to_owned());
    st.objects.contains_key(&k).then(|| {
        st.signer
            .object_versions
            .get(&k)
            .cloned()
            .unwrap_or_else(|| "v0".into())
    })
}

fn signing_jobs(st: &State) -> Vec<String> {
    st.signer
        .jobs
        .iter()
        .map(|j| {
            format!(
                "{} {} {}/{}@{} -> {}",
                j.id,
                j.status,
                j.bucket,
                j.key,
                j.version,
                j.signed_key
                    .as_ref()
                    .map(|k| format!("{}/{k}", j.dest_bucket))
                    .unwrap_or_else(|| j.reason.clone().unwrap_or_default())
            )
        })
        .collect()
}

fn signer_json(status: u16, body: Value) -> Response {
    (
        status,
        vec![("Content-Type".into(), "application/json".into())],
        body.to_string().into_bytes(),
    )
}

fn signer_err(status: u16, code: &str, message: &str) -> Response {
    let mut r = signer_json(
        status,
        serde_json::json!({ "message": message, "code": code }),
    );
    r.1.push(("x-amzn-ErrorType".into(), code.into()));
    r
}

/// Profile names are `[a-zA-Z0-9_]{2,64}`, owners 12 digits: both fit an id as they are.
fn signer(req: &Request, state: &Mutex<State>) -> Response {
    let mut st = state.lock().unwrap();
    if req.method == "POST" && req.path == "/signing-jobs" {
        st.log.push("SIGNER StartSigningJob".into());
        let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
            return signer_err(
                400,
                "ValidationException",
                "m2 fake: request body is not JSON",
            );
        };
        let s = |v: &Value| v.as_str().map(str::to_owned);
        let src = &body["source"]["s3"];
        let (Some(bucket), Some(key), Some(version)) =
            (s(&src["bucketName"]), s(&src["key"]), s(&src["version"]))
        else {
            return signer_err(
                400,
                "ValidationException",
                "source.s3 needs bucketName, key and version",
            );
        };
        let dest = &body["destination"]["s3"];
        let dest_bucket = s(&dest["bucketName"]).unwrap_or_default();
        let prefix = s(&dest["prefix"]).unwrap_or_default();
        let Some(profile_name) = s(&body["profileName"]) else {
            return signer_err(400, "ValidationException", "profileName is required");
        };
        let profile_owner = s(&body["profileOwner"]);
        let Some(current) = object_version(&st, &bucket, &key) else {
            return signer_err(
                404,
                "ResourceNotFoundException",
                "The source object does not exist.",
            );
        };
        if current != version {
            return signer_err(
                400,
                "ValidationException",
                "The source object version does not exist.",
            );
        }
        let n = st.signer.jobs.len() + 1;
        let id = format!(
            "{n:08}-{profile_name}-{}",
            profile_owner.as_deref().unwrap_or("self")
        );
        let (status, signed_key, reason) = if st.signer.fails {
            ("Failed", None, Some("m2 fake: signing failed".to_owned()))
        } else {
            let signed = format!("{prefix}{id}.zip");
            let data = st.objects[&(bucket.clone(), key.clone())].clone();
            st.objects
                .insert((dest_bucket.clone(), signed.clone()), data);
            ("Succeeded", Some(signed), None)
        };
        st.signer.jobs.push(SigningJob {
            id: id.clone(),
            profile_name,
            profile_owner,
            bucket,
            key,
            version,
            dest_bucket,
            signed_key,
            status,
            reason,
        });
        return signer_json(200, serde_json::json!({ "jobId": id, "jobOwner": ACCOUNT }));
    }
    if req.method == "GET" {
        st.log.push("SIGNER DescribeSigningJob".into());
        let id = url_decode(req.path.trim_start_matches("/signing-jobs/"));
        let Some(j) = st.signer.jobs.iter().find(|j| j.id == id) else {
            return signer_err(
                404,
                "ResourceNotFoundException",
                &format!("Job {id} does not exist."),
            );
        };
        let mut out = serde_json::json!({
            "jobId": j.id,
            "status": j.status,
            "profileName": j.profile_name,
            "source": {"s3": {"bucketName": j.bucket, "key": j.key, "version": j.version}},
            "platformId": "AWSLambda-SHA384-ECDSA",
        });
        if let Some(o) = &j.profile_owner {
            out["jobInvoker"] = Value::String(o.clone());
        }
        if let Some(k) = &j.signed_key {
            out["signedObject"] =
                serde_json::json!({"s3": {"bucketName": j.dest_bucket, "key": k}});
        }
        if let Some(r) = &j.reason {
            out["statusReason"] = Value::String(r.clone());
        }
        return signer_json(200, out);
    }
    signer_err(
        400,
        "ValidationException",
        &format!(
            "m2 fake: unsupported Signer request {} {}",
            req.method, req.path
        ),
    )
}
