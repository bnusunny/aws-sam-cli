//! Reviewer robustness probe for r10/w3b: hostile and large templates through
//! `modifiers::apply` (all three modifiers, sam init's order). Same inputs as
//! tests/review-w3b-ruamel/gen_hostile.py, where upstream's behaviour is recorded: deep
//! nesting is a `RecursionError` traceback upstream, the alias bomb does not finish in 20 s,
//! the large templates finish.
//!
//! Each case runs in a child copy of this test binary (so a stack overflow, which aborts,
//! is reported as that case's failure rather than killing the run) on a thread with the
//! main thread's 8 MiB stack. A case must exit cleanly (Ok or a Python-style error), never
//! panic or crash, and finish within its time budget.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use sam_cli::commands::init::modifiers::{self, Modifier};

const FN: &str =
    "  Fn:\n    Type: AWS::Serverless::Function\n    Properties:\n      Handler: app.handler\n";

fn input(name: &str) -> String {
    let (kind, n) = name.rsplit_once('_').unwrap();
    let n: usize = n.parse().unwrap();
    let res = format!("Resources:\n{FN}");
    match kind {
        "flow_seq" => format!("{res}      L: {}{}\n", "[".repeat(n), "]".repeat(n)),
        "flow_map" => format!("{res}      L: {}x{}\n", "{a: ".repeat(n), "}".repeat(n)),
        "block_map" => {
            let mut s = res;
            for i in 0..n {
                s += &format!("{}k:\n", " ".repeat(6 + i));
            }
            s + &" ".repeat(6 + n) + "v\n"
        }
        "block_seq" => {
            let mut s = res + "      L:\n";
            for i in 0..n {
                s += &format!("{}-\n", " ".repeat(8 + 2 * i));
            }
            s
        }
        "laughs" => {
            let mut s = String::new();
            for i in 0..n {
                let item = if i == 0 {
                    "x".to_owned()
                } else {
                    format!("*l{}", i - 1)
                };
                s += &format!("l{i}: &l{i} [{}]\n", vec![item; 10].join(", "));
            }
            s + &res
        }
        "big" => {
            let mut s = "AWSTemplateFormatVersion: '2010-09-09'\nGlobals:\n  Function:\n    Timeout: 3\nResources:\n".to_owned();
            for i in 0..n {
                s += &format!("  Fn{i}:  # fn {i}\n    Type: AWS::Serverless::Function\n    Properties:\n      Handler: app.h{i}\n      Code: |\n        line\n      Tags: {{a: '{i}', b: !Ref X}}\n      Events:\n        - &e{i} {{Type: Api}}\n");
            }
            s
        }
        "long_line" => format!("{res}      D: {}\n", "a".repeat(n)),
        "long_words" => format!("{res}      D: {}\n", "ab ".repeat(n)),
        "many_comments" => {
            let mut s = res;
            for i in 0..n {
                s += &format!("      # c{i}\n");
            }
            s + "      X: 1\n"
        }
        "many_anchors" => {
            let mut s = res;
            for i in 0..n {
                s += &format!("      K{i}: &a{i} v\n");
            }
            s
        }
        _ => panic!("{name}"),
    }
}

/// (case, budget in s, debug build). Upstream: laughs_6 does not finish in 20 s; the rest
/// finish (times in analysis/review-r10-w3b.md).
const CASES: &[(&str, u64)] = &[
    ("flow_seq_200", 5),
    ("flow_map_200", 5),
    ("block_map_200", 5),
    ("block_seq_200", 5),
    ("laughs_5", 20),
    ("big_5000", 60),
    ("long_line_1000000", 10),
    ("long_words_200000", 10),
    ("many_comments_50000", 10),
    ("many_anchors_20000", 60),
];

/// Deep nesting: upstream raises `RecursionError` (a traceback). sam-rs used to overflow the
/// stack and abort at about 1000 block levels / 2000 flow levels (review finding F8); it now
/// composes iteratively and fails at Python's depth (cases init/w3bfix-deep-*).
const DEEP: &[(&str, u64)] = &[
    ("flow_seq_2000", 10),
    ("flow_seq_100000", 20),
    ("flow_map_2000", 10),
    ("flow_map_100000", 20),
    ("block_map_2000", 10),
    ("block_map_5000", 20),
    ("block_seq_2000", 10),
    ("block_seq_5000", 20),
];

fn child(name: &str) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("template.yaml");
    std::fs::write(&file, input(name)).unwrap();
    let f = file.clone();
    let r = std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(move || {
            for m in [
                Modifier::Tracing,
                Modifier::ApplicationInsights,
                Modifier::StructuredLogging,
            ] {
                modifiers::apply(&f, m)?;
            }
            Ok::<(), (&str, String)>(())
        })
        .unwrap()
        .join();
    match r {
        Ok(Ok(())) => eprintln!("RESULT ok {}", std::fs::metadata(&file).unwrap().len()),
        Ok(Err((c, m))) => eprintln!(
            "RESULT err {c}: {}",
            m.chars().take(120).collect::<String>()
        ),
        Err(_) => {
            eprintln!("RESULT panic");
            std::process::exit(3)
        }
    }
}

#[test]
fn review_w3b_hostile_inputs_do_not_crash() {
    if let Ok(name) = std::env::var("REVIEW_W3B_HOSTILE_CASE") {
        child(&name);
        return;
    }
    run_cases("review_w3b_hostile_inputs_do_not_crash", CASES);
}

#[test]
fn review_w3b_deep_nesting_does_not_crash() {
    if let Ok(name) = std::env::var("REVIEW_W3B_HOSTILE_CASE") {
        child(&name);
        return;
    }
    run_cases("review_w3b_deep_nesting_does_not_crash", DEEP);
}

fn run_cases(test: &str, cases: &[(&str, u64)]) {
    let exe = std::env::current_exe().unwrap();
    let mut bad = Vec::new();
    let mut lines = Vec::new();
    for (name, budget) in cases {
        let t = Instant::now();
        let out = Command::new(&exe)
            .args([
                test,
                "--exact",
                "--include-ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("REVIEW_W3B_HOSTILE_CASE", name)
            .output()
            .unwrap();
        let took = t.elapsed();
        let stdout = String::from_utf8_lossy(&out.stderr);
        let result = stdout
            .lines()
            .find(|l| l.starts_with("RESULT"))
            .unwrap_or("RESULT none")
            .to_owned();
        lines.push(format!("{name}: {:?} {result} ({:?})", out.status, took));
        if !out.status.success() || result.contains("panic") || took > Duration::from_secs(*budget)
        {
            bad.push(lines.last().unwrap().clone());
        }
    }
    let report = lines.join("\n");
    if let Ok(p) = std::env::var("REVIEW_W3B_REPORT") {
        std::fs::write(Path::new(&p), &report).unwrap();
    }
    assert!(
        bad.is_empty(),
        "failed:\n{}\n\nall:\n{report}",
        bad.join("\n")
    );
}
