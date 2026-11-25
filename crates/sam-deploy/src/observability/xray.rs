//! `sam traces` and `sam logs --include-traces`: `XRayTracePuller`,
//! `XRayServiceGraphPuller`, the `xray_events` models and `xray_event_mappers`.

use aws_smithy_types::DateTime;
use indexmap::IndexMap;
use serde_json::{Map, Value};

use super::pyfmt::{iso_micros, py_float, py_json, secs_to_micros};
use super::{sdk_err, Clients, ObsError, Output, Sink};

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
fn format_trace(t: &aws_sdk_xray::types::Trace, revision: Option<i64>, output: Output) -> String {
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
    match output {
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
                iso_micros(secs_to_micros(ts), 'T'),
                t.duration().unwrap_or(0.0),
                format_segments(&segments, 0)
            )
        }
    }
}

fn dt(ms: i64) -> DateTime {
    DateTime::from_millis(ms)
}

/// `XRayTracePuller` (the `_previous_trace_ids` memory included).
#[derive(Debug, Default)]
pub struct TracePuller {
    previous: IndexMap<String, i64>,
}

impl TracePuller {
    /// `load_time_period`: trace summaries by trace id time, then the complete traces.
    pub async fn load_time_period(
        &mut self,
        c: &Clients,
        start_ms: Option<i64>,
        end_ms: i64,
        output: Output,
        sink: &mut dyn Sink,
    ) -> Result<(), ObsError> {
        let mut ids: IndexMap<String, i64> = IndexMap::new();
        let mut token: Option<String> = None;
        loop {
            let out = c
                .xray
                .get_trace_summaries()
                .set_start_time(start_ms.map(dt))
                .end_time(dt(end_ms))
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
        load_events(c, &list, output, sink).await
    }
}

/// `XRayTracePuller.load_events`: `batch_get_traces` in batches of five.
pub async fn load_events(
    c: &Clients,
    ids: &[(String, Option<i64>)],
    output: Output,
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
                let rev = batch
                    .iter()
                    .find(|(i, _)| Some(i.as_str()) == t.id())
                    .and_then(|(_, r)| *r);
                sink.echo(&format!("{}\n", format_trace(t, rev, output)));
            }
            token = out.next_token().map(str::to_owned);
            if token.is_none() {
                break;
            }
        }
    }
    Ok(())
}

/// `str(datetime)` of a botocore timestamp (UTC).
fn py_datetime(d: Option<&DateTime>) -> String {
    match d {
        None => "None".into(),
        Some(d) => format!(
            "{}+00:00",
            iso_micros(d.secs() * 1_000_000 + (d.subsec_nanos() / 1000) as i64, ' ')
        ),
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
// shortcut: JSON output of a service graph is upstream's whole botocore page, including
// `ResponseMetadata` (raw response headers); here only the modelled members are printed.
pub async fn load_service_graph(
    c: &Clients,
    start_ms: Option<i64>,
    end_ms: i64,
    output: Output,
    sink: &mut dyn Sink,
) -> Result<(), ObsError> {
    let mut seen: Vec<String> = Vec::new();
    let mut token: Option<String> = None;
    loop {
        let out = c
            .xray
            .get_service_graph()
            .set_start_time(start_ms.map(dt))
            .end_time(dt(end_ms))
            .set_next_token(token.clone())
            .send()
            .await
            .map_err(sdk_err("GetServiceGraph"))?;
        if !out.services().is_empty() {
            let hash = format!("{:?}", out.services());
            if !seen.contains(&hash) {
                let msg = match output {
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
                    Output::Json => {
                        let iso = |d: Option<&DateTime>| match d {
                            Some(d) => Value::String(format!(
                                "{}+00:00",
                                iso_micros(
                                    d.secs() * 1_000_000 + (d.subsec_nanos() / 1000) as i64,
                                    'T'
                                )
                            )),
                            None => Value::Null,
                        };
                        let services: Vec<Value> = out
                            .services()
                            .iter()
                            .map(|s| {
                                let mut m = Map::new();
                                if let Some(v) = s.reference_id() {
                                    m.insert("ReferenceId".into(), v.into());
                                }
                                if let Some(v) = s.name() {
                                    m.insert("Name".into(), v.into());
                                }
                                if let Some(v) = s.root() {
                                    m.insert("Root".into(), v.into());
                                }
                                if let Some(v) = s.r#type() {
                                    m.insert("Type".into(), v.into());
                                }
                                Value::Object(m)
                            })
                            .collect();
                        let mut m = Map::new();
                        m.insert("StartTime".into(), iso(out.start_time()));
                        m.insert("EndTime".into(), iso(out.end_time()));
                        m.insert("Services".into(), Value::Array(services));
                        py_json(&Value::Object(m))
                    }
                };
                sink.echo(&format!("{msg}\n"));
            }
            seen.push(hash);
        }
        token = out.next_token().map(str::to_owned);
        if token.is_none() {
            break;
        }
    }
    Ok(())
}

/// `sam traces` `do_cli`: given trace ids, or the time window (traces, then the service
/// graph).
pub async fn run_traces(
    c: &Clients,
    trace_ids: &[String],
    start_ms: Option<i64>,
    end_ms: i64,
    output: Output,
    sink: &mut dyn Sink,
) -> Result<(), ObsError> {
    if !trace_ids.is_empty() {
        let ids: Vec<(String, Option<i64>)> = trace_ids.iter().map(|i| (i.clone(), None)).collect();
        return load_events(c, &ids, output, sink).await;
    }
    TracePuller::default()
        .load_time_period(c, start_ms, end_ms, output, sink)
        .await?;
    load_service_graph(c, start_ms, end_ms, output, sink).await
}
