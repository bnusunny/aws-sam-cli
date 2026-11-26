//! M2 harness: `cargo run -p sam-cli --example m2 -- check [--docker] [FILTER]` runs every
//! case in `tests/m2/cases` against the sam-rs binary and prints both readings,
//! `COMMANDS WORKING (strict) n / 37` and `COMMANDS CORE PATH m / 37` (see `harness::report`);
//! `record [FILTER]` regenerates `expected.json` from Python sam 1.174.1 (run it under
//! `unshare -rn`, see `tests/m2/oracle.sh`). See `tests/m2/harness.rs` for the case format.

#[path = "../tests/m2/harness.rs"]
mod harness;

use std::path::PathBuf;

use harness::{Outcome, Side};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map(String::as_str).unwrap_or("check");
    let docker = args.iter().any(|a| a == "--docker");
    let filter = args.iter().skip(1).find(|a| !a.starts_with("--")).cloned();
    let cases: Vec<_> = harness::cases()
        .into_iter()
        .filter(|c| filter.as_ref().is_none_or(|f| c.id.contains(f.as_str())))
        .collect();
    match mode {
        "record" => record(&cases, docker),
        "check" => std::process::exit(check(&cases, docker)),
        other => {
            eprintln!("unknown mode {other}: use check or record");
            std::process::exit(2);
        }
    }
}

fn bin() -> PathBuf {
    let exe = std::env::current_exe().expect("current exe");
    // target/<profile>/examples/m2 -> target/<profile>/sam
    exe.parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("sam"))
        .expect("target dir")
}

fn check(cases: &[harness::Case], docker: bool) -> i32 {
    let bin = bin();
    if !bin.exists() {
        eprintln!(
            "{} not built: run `cargo build -p sam-cli` first",
            bin.display()
        );
        return 2;
    }
    let results: Vec<_> = cases
        .iter()
        .map(|c| (c.clone(), harness::check(c, &bin, docker)))
        .collect();
    // Flag parity (criterion a) against the checked-in click tree of sam 1.174.1.
    let dump_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/click-tree-1.174.1.json");
    let dump: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&dump_path).expect("click tree dump"))
            .expect("click tree dump is JSON");
    let parity = sam_cli::parity::compare(
        &sam_cli::parity::python_tree(&dump),
        &sam_cli::parity::rust_tree(),
    );
    let leaves: Vec<harness::Leaf> = sam_cli::spec::leaves()
        .map(|l| {
            let name = l.path.join(" ");
            let tag = format!("`sam {name}`");
            harness::Leaf {
                flags_ok: !parity.differences.iter().any(|d| d.starts_with(&tag)),
                implemented: sam_cli::commands::is_implemented(l.path),
                refused: sam_cli::commands::refused_modes(l.path)
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                name,
            }
        })
        .collect();
    let reading = harness::report(&leaves, &results, &harness::required_coverage());
    print!("{}", reading.text);
    // Exit 1 only when a case's outcome contradicts its markers (an unmarked failure).
    let unexpected = results
        .iter()
        .filter(|r| !matches!(r.1, Outcome::Skip(_)))
        .any(|r| harness::as_expected(&r.0, &r.1).is_err());
    i32::from(unexpected)
}

/// `record` skips Docker cases; `record --docker` records only them, outside the netns
/// (`make m2-oracle-docker`): Python sam's AWS calls go to the fake (see harness.rs).
fn record(cases: &[harness::Case], docker: bool) {
    let upstream = std::env::var_os("SAM_UPSTREAM_DIR")
        .map(PathBuf::from)
        .expect("SAM_UPSTREAM_DIR (the directory holding the aws-sam-cli checkout) must be set");
    for c in cases {
        let hand = c.spec["note"]
            .as_str()
            .is_some_and(|n| n.starts_with("Hand-recorded"));
        if docker != c.docker() || hand {
            if docker && !hand {
                continue;
            }
            println!(
                "SKIP {} (Docker case: expected.json is hand-recorded, see its case.json note)",
                c.id
            );
            continue;
        }
        match harness::run_case(
            c,
            &Side::Python {
                upstream: upstream.clone(),
            },
        ) {
            Ok(v) => {
                let text = serde_json::to_string_pretty(&v).expect("json") + "\n";
                std::fs::write(c.expected_path(), text).expect("write expected.json");
                println!("recorded {} (exit {})", c.id, v["exit_code"]);
            }
            Err(e) => println!("ERROR {}: {e}", c.id),
        }
    }
}
