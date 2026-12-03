//! r19 benchmark driver for the translator (bench/README.md, section E). Not shipped.
//!
//! Runs the M1 cases (`tests/conformance.rs`: 581 success fixtures x 3 partitions plus the 321
//! `error_*` fixtures) through [`sam_translator::transform`] with M1's fixtures: the mocked
//! managed-policy map and SAR of upstream's `test_translator.py`, `param1`/`param2`
//! parameter values, feature toggles off.
//!
//! ```text
//! translate_bench loop <translator-dir> <outputs.jsonl> <times.csv> <warmup> <measured>
//! translate_bench one <translator-dir> <fixture> <partition>
//! ```
//!
//! `loop` reads every input once, then runs `warmup` + `measured` passes over all cases in one
//! process; each case is timed from YAML text to transformed template (load + transform).
//! `times.csv` gets `pass,case,ns` for the measured passes; `outputs.jsonl` gets one
//! `{"id", "ok"|"err"|"fail"}` line per case from the last pass. `one` translates a single
//! fixture and prints the same record, for per-process timing.
//! The harness (bench/translator.py) runs both modes with dummy AWS settings; the
//! translator makes no AWS call with these fixtures.

use std::io::Write;
use std::path::Path;
use std::time::Instant;

use sam_common::aws::{
    FixtureManagedPolicies, FixtureServerlessRepo, StaticAwsContext, TEST_PARTITIONS,
};
use sam_template::yaml::{self, LoadMode};
use sam_translator::{transform, AllFeaturesOff, TransformContext, TransformError};
use serde_json::{json, Map, Value};

struct Case {
    name: String,
    /// `None`: an `error_*` fixture (aws/ap-southeast-1, as M1).
    partition: Option<&'static str>,
    text: String,
}

impl Case {
    fn id(&self) -> String {
        match self.partition {
            Some(p) => format!("{}[{p}]", self.name),
            None => self.name.clone(),
        }
    }
}

fn params() -> Map<String, Value> {
    Map::from_iter([
        ("param1".to_owned(), Value::from("value1")),
        ("param2".to_owned(), Value::from("value2")),
    ])
}

/// M1's error text: the top message, then each cause sorted by `sort_key`, space-joined.
fn sorted_error_message(doc: &sam_translator::InvalidDocument) -> String {
    let mut causes: Vec<&sam_translator::Cause> = doc.causes().iter().collect();
    causes.sort_by(|a, b| a.sort_key.cmp(&b.sort_key));
    let mut out = doc.message();
    for c in causes {
        out.push(' ');
        out.push_str(&c.message);
    }
    out
}

/// What one case produced.
enum Outcome {
    Template(Value),
    /// Upstream `InvalidDocumentException`, as M1's sorted message.
    Invalid(String),
    /// Anything else (a load error, not yet implemented).
    Failed(String),
}

/// Load + transform one case; the record is built outside the timed part by the caller.
fn translate(case: &Case) -> Outcome {
    let (partition, region) = match case.partition {
        Some(p) => match TEST_PARTITIONS.iter().copied().find(|(q, _)| *q == p) {
            Some(pr) => pr,
            None => return Outcome::Failed(format!("unknown partition {p}")),
        },
        None => ("aws", "ap-southeast-1"),
    };
    let (input, non_string_keys) = match yaml::load_keyed(&case.text, LoadMode::Translator) {
        Ok(v) => v,
        Err(e) => return Outcome::Failed(format!("load: {e}")),
    };
    let aws = StaticAwsContext::new(region);
    let policies = FixtureManagedPolicies::for_partition(partition);
    let sar = FixtureServerlessRepo::new();
    let ctx = TransformContext {
        aws: &aws,
        managed_policies: &policies,
        sar: &sar,
        feature_toggle: &AllFeaturesOff,
        passthrough_metadata: false,
        non_string_keys: Some(&non_string_keys),
    };
    match transform(input, &params(), &ctx) {
        Ok(v) => Outcome::Template(v),
        Err(TransformError::InvalidDocument(doc)) => Outcome::Invalid(sorted_error_message(&doc)),
        Err(e) => Outcome::Failed(e.to_string()),
    }
}

fn record(case: &Case, r: Outcome) -> Value {
    match r {
        Outcome::Template(v) => json!({"id": case.id(), "ok": v}),
        Outcome::Invalid(e) => json!({"id": case.id(), "err": e}),
        Outcome::Failed(e) => json!({"id": case.id(), "fail": e}),
    }
}

fn enumerate(dir: &Path) -> std::io::Result<Vec<Case>> {
    let mut names: Vec<String> = std::fs::read_dir(dir.join("input"))?
        .filter_map(|e| {
            let p = e.ok()?.path();
            if p.extension()? != "yaml" {
                return None;
            }
            Some(p.file_stem()?.to_string_lossy().into_owned())
        })
        .collect();
    names.sort();
    let mut cases = Vec::new();
    for name in names {
        let text = std::fs::read_to_string(dir.join("input").join(format!("{name}.yaml")))?;
        if name.starts_with("error_") {
            cases.push(Case {
                name,
                partition: None,
                text,
            });
        } else if !name.starts_with("translate_") && !name.starts_with("feature_toggle_") {
            for (partition, _) in TEST_PARTITIONS {
                cases.push(Case {
                    name: name.clone(),
                    partition: Some(partition),
                    text: text.clone(),
                });
            }
        }
    }
    Ok(cases)
}

fn run_loop(args: &[String]) -> Result<(), String> {
    let [dir, outputs, times, warmup, measured] = args else {
        return Err("loop <translator-dir> <outputs.jsonl> <times.csv> <warmup> <measured>".into());
    };
    let warmup: usize = warmup.parse().map_err(|e| format!("warmup: {e}"))?;
    let measured: usize = measured.parse().map_err(|e| format!("measured: {e}"))?;
    let cases = enumerate(Path::new(dir)).map_err(|e| format!("read fixtures: {e}"))?;
    let mut csv = std::io::BufWriter::new(
        std::fs::File::create(times).map_err(|e| format!("create {times}: {e}"))?,
    );
    writeln!(csv, "pass,case,ns").map_err(|e| e.to_string())?;
    // Only the final pass keeps its outputs; every other result is dropped right after it is
    // timed (as one `sam validate` would). Holding every pass's outputs and freeing them at the
    // next pass start made the first case of each pass ~27 ms slower (allocator, not translator).
    let passes = warmup + measured;
    let mut last = Vec::with_capacity(cases.len());
    for pass in 0..passes {
        let started = Instant::now();
        for case in &cases {
            let t = Instant::now();
            let r = translate(case);
            let ns = t.elapsed().as_nanos();
            if pass >= warmup {
                writeln!(csv, "{},{},{ns}", pass - warmup, case.id()).map_err(|e| e.to_string())?;
            }
            if pass + 1 == passes {
                last.push(r);
            }
        }
        eprintln!(
            "pass {pass} ({}): {} cases in {:.3} s",
            if pass < warmup { "warm-up" } else { "measured" },
            cases.len(),
            started.elapsed().as_secs_f64()
        );
    }
    csv.flush().map_err(|e| e.to_string())?;
    let mut out = std::io::BufWriter::new(
        std::fs::File::create(outputs).map_err(|e| format!("create {outputs}: {e}"))?,
    );
    for (case, r) in cases.iter().zip(last) {
        writeln!(out, "{}", record(case, r)).map_err(|e| e.to_string())?;
    }
    out.flush().map_err(|e| e.to_string())
}

fn run_one(args: &[String]) -> Result<(), String> {
    let [dir, name, partition] = args else {
        return Err("one <translator-dir> <fixture> <partition>".into());
    };
    let text = std::fs::read_to_string(Path::new(dir).join("input").join(format!("{name}.yaml")))
        .map_err(|e| format!("read {name}: {e}"))?;
    let case = Case {
        name: name.clone(),
        partition: TEST_PARTITIONS
            .iter()
            .map(|(p, _)| *p)
            .find(|p| p == partition && !name.starts_with("error_")),
        text,
    };
    let r = translate(&case);
    println!("{}", record(&case, r));
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        Some("loop") => run_loop(&args[1..]),
        Some("one") => run_one(&args[1..]),
        _ => Err("usage: translate_bench loop|one ...".into()),
    };
    if let Err(e) = r {
        eprintln!("translate_bench: {e}");
        std::process::exit(2);
    }
}
