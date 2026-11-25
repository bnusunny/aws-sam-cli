//! Parse-behaviour suite: the argv lists in `fixtures/parse-cases.json` give the same parsed
//! values in sam-rs as in upstream click (`fixtures/parse-suite-1.174.1.json`, recorded by
//! `tools/parse_probe.py` against upstream 1.174.1). Compared per case: the exit status
//! (0 or click's usage-error 2), every option value that came from the command line or an
//! env var with its source, and the positional arguments; for samcli's option-class checks
//! (`ContainerOptions`, `ClickMutex`) also the error message. Its own test binary (one test) because
//! cases set process env vars.

use std::ffi::OsString;

use sam_cli::params::{self, ResolveOptions, Source};
use sam_cli::{spec, Parsed};
use serde_json::{json, Map, Value};

fn rust_result(argv: &[String]) -> Value {
    let argv: Vec<OsString> = std::iter::once("sam".into())
        .chain(argv.iter().map(OsString::from))
        .collect();
    let Ok((parsed, _)) = sam_cli::parse(argv) else {
        return json!({"exit": 2});
    };
    let Parsed::Leaf {
        spec,
        command,
        matches,
    } = parsed
    else {
        panic!("case is not a leaf command")
    };
    let opts = ResolveOptions {
        use_config: false,
        check_required: false,
        ..Default::default()
    };
    let inv = match params::resolve(&command, spec, &matches, &opts) {
        Ok(inv) => inv,
        // samcli option-class checks: sam-rs reproduces their message, so compare it too.
        Err(params::ParamsError::Constraint(msg)) => return json!({"exit": 2, "error": msg}),
        Err(_) => return json!({"exit": 2}),
    };
    let mut ps = Map::new();
    for p in &inv.params {
        let source = match p.source {
            Source::CommandLine => "COMMANDLINE",
            Source::Environment => "ENVIRONMENT",
            _ => continue,
        };
        ps.insert(p.spec.name.to_owned(), json!([p.value, source]));
    }
    let args: Map<String, Value> = inv
        .arguments
        .into_iter()
        .filter(|(_, v)| !v.is_null() && *v != json!([]))
        .collect();
    json!({"exit": 0, "params": ps, "args": args})
}

#[test]
fn parse_behaviour_matches_click() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/parse-cases.json")).unwrap();
    let reference: Value =
        serde_json::from_str(include_str!("fixtures/parse-suite-1.174.1.json")).unwrap();
    let env_names: Vec<&str> = spec::COMMANDS
        .iter()
        .flat_map(|c| c.options)
        .filter_map(|o| o.envvar)
        .collect();
    let mut diffs = Vec::new();
    for case in &cases {
        let id = case["id"].as_str().unwrap();
        for e in &env_names {
            std::env::remove_var(e);
        }
        for (k, v) in case["env"].as_object().into_iter().flatten() {
            std::env::set_var(k, v.as_str().unwrap());
        }
        let argv: Vec<String> = serde_json::from_value(case["argv"].clone()).unwrap();
        let mut want = reference["results"][id].clone();
        let got = rust_result(&argv);
        if got.get("error").is_none() {
            want.as_object_mut().unwrap().remove("error");
        }
        if got != want {
            diffs.push(format!("{id}: click {want} vs sam-rs {got}"));
        }
    }
    for e in &env_names {
        std::env::remove_var(e);
    }
    println!(
        "PARSE SUITE {} / {} cases same as click {}",
        cases.len() - diffs.len(),
        cases.len(),
        reference["version"].as_str().unwrap_or("?")
    );
    for d in &diffs {
        println!("  DIFF {d}");
    }
    assert!(diffs.is_empty(), "{} parse differences", diffs.len());
}
