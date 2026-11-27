//! Reviewer (r10/w1) adversarial cases: `data/review_pyyaml.json`, recorded from PyYAML
//! 6.0.3 by `data/review_adversarial_gen.py` (deep nesting, tabs, bad unicode, duplicate
//! keys, unterminated strings). Rows where Python itself crashes (`<crash:...>`, e.g.
//! RecursionError on deep nesting) are not comparable; for those sam-rs must give a clean
//! error or a value, never a stack overflow.

use sam_template::{pyyaml, yaml, LoadMode};

fn rows() -> Vec<serde_json::Value> {
    serde_json::from_str(include_str!("data/review_pyyaml.json")).unwrap()
}

#[test]
fn adversarial_errors_match_pyyaml() {
    let mut failures = Vec::new();
    let rows = rows();
    for c in &rows {
        let text = c["yaml"].as_str().unwrap();
        let want = c["pyyaml"].as_str();
        if want.is_some_and(|w| w.starts_with("<crash:")) {
            continue;
        }
        let got = pyyaml::check(text).err();
        if got.as_deref() != want {
            let short: String = text.chars().take(80).collect();
            failures.push(format!(
                "{short:?} (len {})\n  rust:   {got:?}\n  pyyaml: {want:?}",
                text.len()
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} differ:\n{}",
        failures.len(),
        rows.len(),
        failures.join("\n")
    );
}

/// The whole loader (check + construction) on every row, on a main-thread-sized stack: it
/// must return (Ok or Err), never overflow.
#[test]
fn adversarial_loader_never_overflows() {
    let h = std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(|| {
            for c in &rows() {
                let text = c["yaml"].as_str().unwrap();
                let _ = yaml::load_template(text, LoadMode::Cli);
            }
        })
        .unwrap();
    h.join().unwrap();
}

/// Prints sam-rs's result and timing for the rows where Python crashes (report only).
#[test]
fn adversarial_python_crash_rows_report() {
    let h = std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(|| {
            for c in &rows() {
                let text = c["yaml"].as_str().unwrap();
                let want = c["pyyaml"].as_str().unwrap_or("null");
                let t = std::time::Instant::now();
                let chk = pyyaml::check(text).err();
                let dt_check = t.elapsed();
                let t = std::time::Instant::now();
                let load = yaml::load_template(text, LoadMode::Cli).err().map(|e| e.to_string());
                let dt_load = t.elapsed();
                if want.starts_with("<crash:") || dt_check.as_millis() > 200 {
                    let short: String = text.chars().take(24).collect();
                    eprintln!(
                        "{short:?} len={} py={want} check={chk:?} ({dt_check:?}) load={:?} ({dt_load:?})",
                        text.len(),
                        load.map(|s| s.chars().take(160).collect::<String>())
                    );
                }
            }
        })
        .unwrap();
    h.join().unwrap();
}

/// Report only: `pyyaml::check` cost over every translator input template, against the
/// existing construction (`load_template`), to see what the check adds to every load.
#[test]
#[ignore]
fn review_check_cost_on_translator_inputs() {
    let dir = std::env::var("REVIEW_INPUT_DIR").unwrap();
    let (mut tc, mut tl, mut n, mut big) =
        (std::time::Duration::ZERO, std::time::Duration::ZERO, 0, 0);
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        let Ok(text) = std::fs::read_to_string(&p) else {
            continue;
        };
        big = big.max(text.len());
        let t = std::time::Instant::now();
        let _ = pyyaml::check(&text);
        tc += t.elapsed();
        let t = std::time::Instant::now();
        let _ = yaml::load(&text, LoadMode::Cli);
        tl += t.elapsed();
        n += 1;
    }
    let big_text = "Resources:\n".to_owned()
        + &(0..20000)
            .map(|i| format!("  F{i}:\n    Type: AWS::Serverless::Function\n    Properties:\n      Handler: !Sub '${{A}}.h'\n      Events: {{E: {{Type: Api, Properties: {{Path: /x, Method: get}}}}}}\n"))
            .collect::<String>();
    let t = std::time::Instant::now();
    let _ = pyyaml::check(&big_text);
    let dbig = t.elapsed();
    eprintln!("{n} files (largest {big} B): check {tc:?}, load incl. check {tl:?}; synthetic {} B: check {dbig:?}", big_text.len());
}

/// Report only: `pyyaml::check` time against flow depth (PyYAML itself stops at ~490 with
/// RecursionError).
#[test]
#[ignore]
fn review_check_cost_by_depth() {
    for n in [1000usize, 5000, 10000, 20000] {
        for (k, t) in [
            ("closed", "[".repeat(n) + &"]".repeat(n)),
            ("open", "[".repeat(n)),
            (
                "block",
                (0..n).map(|i| "  ".repeat(i) + "k:\n").collect::<String>(),
            ),
        ] {
            let s = std::time::Instant::now();
            let _ = pyyaml::check(&t);
            eprintln!("depth {n} {k}: {:?}", s.elapsed());
        }
    }
}
