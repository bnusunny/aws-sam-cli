//! M2 harness: `cargo run -p sam-cli --example m2 -- check [--docker] [--finch] [FILTER]` runs every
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
    // r11: Finch cases (the real finch-daemon at harness::FINCH_SOCKET).
    let finch = args.iter().any(|a| a == "--finch");
    let filter = args.iter().skip(1).find(|a| !a.starts_with("--")).cloned();
    let cases: Vec<_> = harness::cases()
        .into_iter()
        .filter(|c| filter.as_ref().is_none_or(|f| c.id.contains(f.as_str())))
        .collect();
    match mode {
        "record" => record(&cases, docker, finch),
        "check" => std::process::exit(check(&cases, docker, finch)),
        "show-rs" => show_rs(&cases, docker, finch),
        "show-py" => show_py(&cases),
        other => {
            eprintln!("unknown mode {other}: use check, record, show-rs or show-py");
            std::process::exit(2);
        }
    }
}

/// The sam-rs binary under test, and the header line naming it when `SAM_RS_BIN` overrides
/// it (r12: e.g. a static musl release binary from `make release-musl`; validated and shown,
/// see `harness::sam_rs_bin`). Exits 2 on a refused override.
fn bin() -> (PathBuf, Option<String>) {
    let exe = std::env::current_exe().expect("current exe");
    // target/<profile>/examples/m2 -> target/<profile>/sam
    let default = exe
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("sam"))
        .expect("target dir");
    match harness::sam_rs_bin(std::env::var_os("SAM_RS_BIN").as_deref(), default) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    }
}

fn check(cases: &[harness::Case], docker: bool, finch: bool) -> i32 {
    let (bin, header) = bin();
    if let Some(h) = &header {
        print!("{h}");
    }
    if !bin.exists() {
        eprintln!(
            "{} not built: run `cargo build -p sam-cli` first",
            bin.display()
        );
        return 2;
    }
    let t0 = std::time::SystemTime::now();
    let results: Vec<_> = cases
        .iter()
        .map(|c| (c.clone(), harness::check_with(c, &bin, docker, finch)))
        .collect();
    // Every container a sam-rs process of this run created must be gone by now, whatever
    // the case (a leak outside `count_containers` cases, or a create that failed client-side).
    let mut leaked = Vec::new();
    for (on, daemon) in [(docker, false), (finch, true)] {
        if on {
            match harness::own_leaked_containers(t0, daemon) {
                Ok(l) => leaked.extend(l),
                Err(e) => leaked.push(format!("could not list containers: {e}")),
            }
        }
    }
    // Review r13 m2: likewise every image tagged with this process's run token.
    let mut leaked_images = Vec::new();
    for (on, daemon) in [(docker, false), (finch, true)] {
        if on {
            match harness::own_leaked_images(daemon) {
                Ok(l) => leaked_images.extend(l),
                Err(e) => leaked_images.push(format!("could not list images: {e}")),
            }
        }
    }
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
    let mut reading = harness::report(&leaves, &results, &harness::required_coverage());
    if let Some(h) = header {
        reading.text.insert_str(0, &h);
    }
    print!("{}", reading.text);
    if !leaked.is_empty() {
        println!(
            "LEAKED CONTAINERS {} (sam-rs processes of this run left them; removed now):",
            leaked.len()
        );
        for l in &leaked {
            println!("  {l}");
        }
    }
    if !leaked_images.is_empty() {
        println!(
            "LEAKED IMAGES {} (tagged with this run's token; removed now):",
            leaked_images.len()
        );
        for l in &leaked_images {
            println!("  {l}");
        }
    }
    // Exit 1 only when a case's outcome contradicts its markers (an unmarked failure).
    let unexpected = results
        .iter()
        .filter(|r| !matches!(r.1, Outcome::Skip(_)))
        .any(|r| harness::as_expected(&r.0, &r.1).is_err());
    i32::from(unexpected || !leaked.is_empty() || !leaked_images.is_empty())
}

/// `show-rs <filter>` prints sam-rs's own normalized result for each case and writes
/// nothing: the reviewed source of a divergence case's `sam_rs_expect` pin. Docker cases only
/// with `--docker` (outside the netns; the harness isolates credentials in-process).
fn show_rs(cases: &[harness::Case], docker: bool, finch: bool) {
    let (bin, header) = bin();
    if let Some(h) = &header {
        print!("{h}");
    }
    for c in cases
        .iter()
        .filter(|c| (docker || !c.docker()) && (finch || !c.finch()))
    {
        match harness::run_case(c, &Side::Rust { bin: bin.clone() }) {
            Ok(v) => println!(
                "{}\n{}",
                c.id,
                serde_json::to_string_pretty(&v).expect("json")
            ),
            Err(e) => println!("ERROR {}: {e}", c.id),
        }
    }
}

/// `show-py <filter>` (netns oracle, `M2_ORACLE_MODE=show-py oracle.sh <filter>`) prints
/// Python sam's normalized result for each non-Docker case, stderr included even under
/// `ignore_stderr`, and writes nothing: a trace run never overwrites an expected.json.
fn show_py(cases: &[harness::Case]) {
    let upstream = std::env::var_os("SAM_UPSTREAM_DIR")
        .map(PathBuf::from)
        .expect("SAM_UPSTREAM_DIR (the directory holding the aws-sam-cli checkout) must be set");
    for c in cases.iter().filter(|c| !c.container()) {
        let mut c = c.clone();
        c.spec["ignore_stderr"] = serde_json::Value::Bool(false);
        match harness::run_case(
            &c,
            &Side::Python {
                upstream: upstream.clone(),
            },
        ) {
            Ok(v) => println!(
                "{}\n{}",
                c.id,
                serde_json::to_string_pretty(&v).expect("json")
            ),
            Err(e) => println!("ERROR {}: {e}", c.id),
        }
    }
}

/// `record` (netns oracle, `oracle.sh`) records every case except the Docker ones; `record
/// --docker` (`oracle_docker.sh`, outside the netns, so Python sam can reach the Docker
/// daemon) records only the Docker cases; Python sam's AWS calls go to the fake (see
/// harness.rs). A netns run never drives Docker from Python sam.
fn record(cases: &[harness::Case], docker: bool, finch: bool) {
    let upstream = std::env::var_os("SAM_UPSTREAM_DIR")
        .map(PathBuf::from)
        .expect("SAM_UPSTREAM_DIR (the directory holding the aws-sam-cli checkout) must be set");
    if (docker || finch) && std::env::var_os("M2_DOCKER_ORACLE").is_none() {
        eprintln!("record --docker / --finch runs only through tests/m2/oracle_docker.sh");
        std::process::exit(2);
    }
    for c in cases {
        let hand = c.spec["note"]
            .as_str()
            .is_some_and(|n| n.starts_with("Hand-recorded"));
        // `--docker` records the Docker cases, `--finch` the Finch cases, neither the rest.
        let wanted = if c.finch() {
            finch
        } else if c.docker() {
            docker
        } else {
            !docker && !finch
        };
        if !wanted || hand {
            if hand {
                println!(
                    "SKIP {} (expected.json is hand-recorded, see its case.json note)",
                    c.id
                );
            } else if c.finch() {
                println!("SKIP {} (Finch case: oracle_docker.sh --finch)", c.id);
            } else if c.docker() {
                println!("SKIP {} (Docker case: recorded by oracle_docker.sh)", c.id);
            }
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
