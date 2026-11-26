//! `sam traces` and `sam logs --include-traces`: `XRayTracePuller`,
//! `XRayServiceGraphPuller`, the `xray_events` models and `xray_event_mappers`.

use std::sync::{Arc, Mutex};

use aws_sdk_xray::config::interceptors::AfterDeserializationInterceptorContextRef;
use aws_sdk_xray::config::{ConfigBag, Intercept, RuntimeComponents};
use aws_sdk_xray::primitives::DateTime;
use indexmap::IndexMap;
use serde_json::{Map, Value};

use super::pyfmt::{iso_micros, py_float, py_json, secs_to_micros};
use super::{sdk_err, Clients, ObsError, Output, PullState, Puller, Sink};

/// `XRayTraceSegment`.
#[derive(Debug, Clone)]
struct Segment {
    document: Value,
    name: String,
    start_time: f64,
    end_time: f64,
    http_status: Value,
    subs: Vec<Segment>,
}

fn sort_by_start(v: &mut [Segment]) {
    v.sort_by(|a, b| {
        a.start_time
            .partial_cmp(&b.start_time)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
}

impl Segment {
    /// `get_latest_event_time`: the latest end time in the segment tree.
    fn latest(&self) -> f64 {
        self.subs
            .iter()
            .map(Segment::latest)
            .fold(self.end_time, f64::max)
    }

    fn new(doc: Value) -> Self {
        let mut subs: Vec<Segment> = doc["subsegments"]
            .as_array()
            .into_iter()
            .flatten()
            .cloned()
            .map(Segment::new)
            .collect();
        sort_by_start(&mut subs);
        Segment {
            name: doc["name"].as_str().unwrap_or_default().to_owned(),
            start_time: doc["start_time"].as_f64().unwrap_or(0.0),
            end_time: doc["end_time"].as_f64().unwrap_or(0.0),
            http_status: doc["http"]["response"]["status"].clone(),
            subs,
            document: doc,
        }
    }
}

/// Python truthiness of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `str(value)` of a JSON value as Python holds it.
fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::Number(n) => super::pyfmt::py_number(n),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn format_segments(segs: &[Segment], level: usize) -> String {
    let mut s = String::new();
    for seg in segs {
        s.push_str(&format!(
            "\n{} - {:.3}s - {}",
            "  ".repeat(level),
            seg.end_time - seg.start_time,
            seg.name
        ));
        if truthy(&seg.http_status) {
            s.push_str(&format!(" [HTTP: {}]", py_str(&seg.http_status)));
        }
        s.push_str(&format_segments(&seg.subs, level + 1));
    }
    s
}

/// One `batch_get_traces` trace: `XRayTraceEvent` through the console or JSON mapper.
fn format_trace(
    t: &aws_sdk_xray::types::Trace,
    revision: Option<i64>,
    output: Output,
) -> (String, f64) {
    let mut segments: Vec<Segment> = t
        .segments()
        .iter()
        .map(|s| {
            let doc = serde_json::from_str(s.document().unwrap_or("{}")).unwrap_or(Value::Null);
            Segment::new(doc)
        })
        .collect();
    sort_by_start(&mut segments);
    let id = t.id().unwrap_or_default();
    let latest = segments.iter().map(Segment::latest).fold(0.0, f64::max);
    let msg = match output {
        Output::Json => {
            let mut m = Map::new();
            if let Some(v) = t.id() {
                m.insert("Id".into(), v.into());
            }
            if let Some(v) = t.duration() {
                m.insert("Duration".into(), v.into());
            }
            if let Some(v) = t.limit_exceeded() {
                m.insert("LimitExceeded".into(), v.into());
            }
            m.insert(
                "Segments".into(),
                Value::Array(segments.iter().map(|s| s.document.clone()).collect()),
            );
            py_json(&Value::Object(m))
        }
        Output::Text => {
            let ts = segments.first().map(|s| s.start_time).unwrap_or(0.0);
            let rev = match revision {
                Some(r) if r != 0 => format!("[revision {r}] "),
                _ => String::new(),
            };
            format!(
                "\nXRay Event {rev}at ({}) with id ({id}) and duration ({:.3}s){}",
                iso_micros(crate::deployer::to_local_micros(secs_to_micros(ts)).0, 'T'),
                t.duration().unwrap_or(0.0),
                format_segments(&segments, 0)
            )
        }
    };
    (msg, latest)
}

fn dt(ms: i64) -> DateTime {
    DateTime::from_millis(ms)
}

/// `XRayTracePuller` (the `_previous_trace_ids` memory included).
#[derive(Debug, Clone)]
pub struct TracePuller {
    pub output: Output,
    pub state: PullState,
    previous: IndexMap<String, i64>,
}

impl TracePuller {
    pub fn new(output: Output) -> Self {
        TracePuller {
            output,
            state: PullState::default(),
            previous: IndexMap::new(),
        }
    }

    /// `load_time_period`: trace summaries by trace id time, then the complete traces.
    pub async fn load_time_period(
        &mut self,
        c: &Clients,
        start_ms: Option<i64>,
        end_ms: Option<i64>,
        sink: &mut dyn Sink,
    ) -> Result<(), ObsError> {
        let mut ids: IndexMap<String, i64> = IndexMap::new();
        let mut token: Option<String> = None;
        loop {
            let out = c
                .xray
                .get_trace_summaries()
                .set_start_time(start_ms.map(dt))
                .set_end_time(end_ms.map(dt))
                .time_range_type(aws_sdk_xray::types::TimeRangeType::TraceId)
                .set_next_token(token.clone())
                .send()
                .await
                .map_err(sdk_err("GetTraceSummaries"))?;
            for s in out.trace_summaries() {
                let id = s.id().unwrap_or_default().to_owned();
                let rev = s.revision() as i64;
                if s.is_partial().unwrap_or(false) {
                    continue;
                }
                if !self.previous.contains_key(&id) || rev > self.previous[&id] {
                    ids.insert(id.clone(), rev);
                    self.previous.insert(id, rev);
                }
            }
            token = out.next_token().map(str::to_owned);
            if token.is_none() {
                break;
            }
        }
        let list: Vec<(String, Option<i64>)> = ids.into_iter().map(|(k, v)| (k, Some(v))).collect();
        self.load_events(c, &list, sink).await
    }

    /// `XRayTracePuller.load_events`: `batch_get_traces` in batches of five.
    pub async fn load_events(
        &mut self,
        c: &Clients,
        ids: &[(String, Option<i64>)],
        sink: &mut dyn Sink,
    ) -> Result<(), ObsError> {
        for batch in ids.chunks(5) {
            let trace_ids: Vec<String> = batch.iter().map(|(i, _)| i.clone()).collect();
            let mut token: Option<String> = None;
            loop {
                let out = c
                    .xray
                    .batch_get_traces()
                    .set_trace_ids(Some(trace_ids.clone()))
                    .set_next_token(token.clone())
                    .send()
                    .await
                    .map_err(sdk_err("BatchGetTraces"))?;
                for t in out.traces() {
                    self.state.had_data = true;
                    let rev = batch
                        .iter()
                        .find(|(i, _)| Some(i.as_str()) == t.id())
                        .and_then(|(_, r)| *r);
                    let (msg, latest) = format_trace(t, rev, self.output);
                    // upstream compares the segments' end time (seconds) with the
                    // millisecond cursor, so this rarely moves it.
                    self.state.latest = self.state.latest.max(latest as i64);
                    sink.echo(&format!("{msg}\n"));
                }
                token = out.next_token().map(str::to_owned);
                if token.is_none() {
                    break;
                }
            }
        }
        Ok(())
    }
}

/// `XRayServiceGraphPuller` (the seen-graph hashes included).
#[derive(Debug, Clone)]
pub struct GraphPuller {
    pub output: Output,
    pub state: PullState,
    seen: Vec<String>,
}

impl GraphPuller {
    pub fn new(output: Output) -> Self {
        GraphPuller {
            output,
            state: PullState::default(),
            seen: Vec::new(),
        }
    }
}

/// `generate_trace_puller`: the trace puller and the service-graph puller.
pub fn trace_pullers(output: Output) -> [Puller; 2] {
    [
        Puller::Trace(TracePuller::new(output)),
        Puller::Graph(GraphPuller::new(output)),
    ]
}

/// `str(datetime)` of a botocore timestamp (an epoch number, parsed with `tzlocal()`).
fn py_datetime(d: Option<&DateTime>) -> String {
    match d {
        None => "None".into(),
        Some(d) => {
            let (local, off) = crate::deployer::to_local_micros(
                d.secs() * 1_000_000 + (d.subsec_nanos() / 1000) as i64,
            );
            format!(
                "{}{}",
                iso_micros(local, ' '),
                crate::deployer::utc_offset_text(off, true)
            )
        }
    }
}

fn format_service(s: &aws_sdk_xray::types::Service) -> String {
    let mut out = format!(
        "\n  Reference Id: {}",
        s.reference_id().map(|i| i.to_string()).unwrap_or_default()
    );
    out.push_str(if s.root().unwrap_or(false) {
        " - (Root)"
    } else {
        " -"
    });
    out.push_str(&format!(
        " {} - {}",
        s.r#type().unwrap_or("None"),
        s.name().unwrap_or_default()
    ));
    let edges: Vec<String> = s
        .edges()
        .iter()
        .map(|e| e.reference_id().unwrap_or(-1).to_string())
        .collect();
    out.push_str(&format!(" - Edges: [{}]", edges.join(", ")));
    let st = s.summary_statistics();
    let ok = st.and_then(|x| x.ok_count()).unwrap_or(0);
    let err = st
        .and_then(|x| x.error_statistics())
        .and_then(|e| e.total_count())
        .unwrap_or(0);
    let fault = st
        .and_then(|x| x.fault_statistics())
        .and_then(|e| e.total_count())
        .unwrap_or(0);
    let total = st.and_then(|x| x.total_count()).unwrap_or(0);
    let rt = st
        .and_then(|x| x.total_response_time())
        .map(py_float)
        .unwrap_or_else(|| "0".into());
    out.push_str("\n   Summary_statistics:");
    out.push_str(&format!("\n     - total requests: {total}"));
    out.push_str(&format!("\n     - ok count(2XX): {ok}"));
    out.push_str(&format!("\n     - error count(4XX): {err}"));
    out.push_str(&format!("\n     - fault count(5XX): {fault}"));
    out.push_str(&format!("\n     - total response time: {rt}"));
    out
}

/// `XRayServiceGraphPuller.load_time_period`.
impl GraphPuller {
    pub async fn load_time_period(
        &mut self,
        c: &Clients,
        start_ms: Option<i64>,
        end_ms: Option<i64>,
        sink: &mut dyn Sink,
    ) -> Result<(), ObsError> {
        let mut token: Option<String> = None;
        let raw = RawResponse::default();
        loop {
            let out = c
                .xray
                .get_service_graph()
                .set_start_time(start_ms.map(dt))
                .set_end_time(end_ms.map(dt))
                .set_next_token(token.clone())
                .customize()
                .interceptor(raw.clone())
                .send()
                .await
                .map_err(sdk_err("GetServiceGraph"))?;
            if !out.services().is_empty() {
                if let Some(e) = out.end_time() {
                    let ms = e.to_millis().unwrap_or(0);
                    if ms > self.state.latest {
                        self.state.latest = ms + 1;
                    }
                }
                self.state.had_data = true;
                let hash = format!("{:?}", out.services());
                if !self.seen.contains(&hash) {
                    let msg = match self.output {
                        Output::Text => {
                            let mut m = String::from("\nNew XRay Service Graph");
                            m.push_str(&format!(
                                "\n  Start time: {}",
                                py_datetime(out.start_time())
                            ));
                            m.push_str(&format!("\n  End time: {}", py_datetime(out.end_time())));
                            for s in out.services() {
                                m.push_str(&format_service(s));
                            }
                            m
                        }
                        Output::Json => graph_json(&raw.take()),
                    };
                    sink.echo(&format!("{msg}\n"));
                }
                self.seen.push(hash);
            }
            token = out.next_token().map(str::to_owned);
            if token.is_none() {
                break;
            }
        }
        Ok(())
    }
}

/// The raw HTTP response of the last call (status, headers, body): upstream's JSON
/// service graph is the whole botocore page, `ResponseMetadata` included.
#[derive(Debug, Default, Clone)]
struct RawResponse(Arc<Mutex<Option<RawParts>>>);

type RawParts = (u16, Vec<(String, String)>, Vec<u8>);

impl RawResponse {
    fn take(&self) -> Option<RawParts> {
        self.0.lock().ok().and_then(|mut g| g.take())
    }
}

impl Intercept for RawResponse {
    fn name(&self) -> &'static str {
        "SamRawResponse"
    }

    fn read_after_deserialization(
        &self,
        ctx: &AfterDeserializationInterceptorContextRef<'_>,
        _rc: &RuntimeComponents,
        _cfg: &mut ConfigBag,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let r = ctx.response();
        let headers = r
            .headers()
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.to_owned()))
            .collect();
        let body = r.body().bytes().unwrap_or_default().to_vec();
        if let Ok(mut g) = self.0.lock() {
            *g = Some((r.status().as_u16(), headers, body));
        }
        Ok(())
    }
}

/// Members of the shapes under `GetServiceGraphResult`, in model order (botocore builds
/// its dicts in this order and drops unmodelled keys). A `Some(shape)` member is a
/// structure, or a list of them.
fn members(shape: &str) -> &'static [(&'static str, Option<&'static str>)] {
    match shape {
        "GetServiceGraphResult" => &[
            ("StartTime", None),
            ("EndTime", None),
            ("Services", Some("Service")),
            ("ContainsOldGroupVersions", None),
            ("NextToken", None),
        ],
        "Service" => &[
            ("ReferenceId", None),
            ("Name", None),
            ("Names", None),
            ("Root", None),
            ("AccountId", None),
            ("Type", None),
            ("State", None),
            ("StartTime", None),
            ("EndTime", None),
            ("Edges", Some("Edge")),
            ("SummaryStatistics", Some("Statistics")),
            ("DurationHistogram", Some("HistogramEntry")),
            ("ResponseTimeHistogram", Some("HistogramEntry")),
        ],
        "Edge" => &[
            ("ReferenceId", None),
            ("StartTime", None),
            ("EndTime", None),
            ("SummaryStatistics", Some("Statistics")),
            ("ResponseTimeHistogram", Some("HistogramEntry")),
            ("Aliases", Some("Alias")),
            ("EdgeType", None),
            ("ReceivedEventAgeHistogram", Some("HistogramEntry")),
        ],
        "Statistics" => &[
            ("OkCount", None),
            ("ErrorStatistics", Some("ErrorStatistics")),
            ("FaultStatistics", Some("FaultStatistics")),
            ("TotalCount", None),
            ("TotalResponseTime", None),
        ],
        "ErrorStatistics" => &[
            ("ThrottleCount", None),
            ("OtherCount", None),
            ("TotalCount", None),
        ],
        "FaultStatistics" => &[("OtherCount", None), ("TotalCount", None)],
        "HistogramEntry" => &[("Value", None), ("Count", None)],
        "Alias" => &[("Name", None), ("Names", None), ("Type", None)],
        _ => &[],
    }
}

/// `XRayServiceGraphJSONMapper` on the botocore view of `v`: model order, and the
/// `StartTime` / `EndTime` of the page, its services and their edges as ISO strings.
fn botocore_view(v: &Value, shape: &str) -> Value {
    let Some(obj) = v.as_object() else {
        return v.clone();
    };
    let timestamps = matches!(shape, "GetServiceGraphResult" | "Service" | "Edge");
    let mut out = Map::new();
    for (name, sub) in members(shape) {
        let Some(x) = obj.get(*name) else { continue };
        let x = match (sub, x) {
            (_, Value::Null) => continue,
            (Some(s), Value::Array(a)) => {
                Value::Array(a.iter().map(|e| botocore_view(e, s)).collect())
            }
            (Some(s), x) => botocore_view(x, s),
            (None, x) if timestamps && (*name == "StartTime" || *name == "EndTime") => {
                // to_utc -> utc_to_timestamp (whole milliseconds) -> timestamp_to_iso.
                let ms = (x.as_f64().unwrap_or(0.0) * 1000.0) as i64;
                Value::String(super::pyfmt::timestamp_to_iso(ms))
            }
            (None, x) => x.clone(),
        };
        out.insert((*name).to_owned(), x);
    }
    Value::Object(out)
}

/// `json.dumps` of the mapped botocore page.
fn graph_json(raw: &Option<RawParts>) -> String {
    let (status, headers, body) = raw.clone().unwrap_or_default();
    let mut meta = Map::new();
    let header = |n: &str| headers.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
    if let Some(id) = header("x-amzn-requestid").or_else(|| header("x-amz-request-id")) {
        meta.insert("RequestId".into(), id.into());
    }
    meta.insert("HTTPStatusCode".into(), status.into());
    let mut h = Map::new();
    for (k, v) in &headers {
        h.insert(k.clone(), v.clone().into());
    }
    meta.insert("HTTPHeaders".into(), Value::Object(h));
    meta.insert("RetryAttempts".into(), 0.into());
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let mut page = Map::new();
    page.insert("ResponseMetadata".into(), Value::Object(meta));
    if let Value::Object(m) = botocore_view(&parsed, "GetServiceGraphResult") {
        page.extend(m);
    }
    py_json(&Value::Object(page))
}

/// `sam traces` `do_cli` without `--tail`: given trace ids, or the time window (traces,
/// then the service graph).
pub async fn run_traces(
    c: &Clients,
    trace_ids: &[String],
    start_ms: Option<i64>,
    end_ms: i64,
    output: Output,
    sink: &mut dyn Sink,
) -> Result<(), ObsError> {
    let mut tp = TracePuller::new(output);
    if !trace_ids.is_empty() {
        let ids: Vec<(String, Option<i64>)> = trace_ids.iter().map(|i| (i.clone(), None)).collect();
        return tp.load_events(c, &ids, sink).await;
    }
    tp.load_time_period(c, start_ms, Some(end_ms), sink).await?;
    GraphPuller::new(output)
        .load_time_period(c, start_ms, Some(end_ms), sink)
        .await
}
