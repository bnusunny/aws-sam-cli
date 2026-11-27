//! Review r7: extra adversarial corpus for the ruamel.yaml round-trip port, plus a no-panic
//! sweep. Inputs: tests/review-r7-ruamel/inputs/*.yaml (made by make_inputs.py); oracle:
//! tests/review-r7-ruamel/oracle.py (samcli 1.174.1 modifiers, run under `unshare -rn`).
//!
//! Classes per (input, variant):
//!   EQUAL         both succeed, byte-equal output
//!   BOTH_ERR      both fail (class compared and reported separately)
//!   REFUSED       Rust Error::Unsupported, Python succeeded (acceptable per author §4)
//!   RUST_ERR      Rust fails with a non-Unsupported error, Python succeeded
//!   SILENT        Rust succeeds but output differs, or Rust succeeds where Python raised
//!   PANIC / HANG
//!
//! Run: cargo test -p sam-cli --test review_r7_ruamel_extra -- --nocapture

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use sam_cli::commands::init::modifiers::{self, Modifier};
use serde_json::Value;

fn upstream_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .map(|a| a.join("upstream"))
        .find(|p| p.join("aws-sam-cli").is_dir())
        .or_else(|| std::env::var("SAM_UPSTREAM_DIR").ok().map(PathBuf::from))
        .expect("upstream dir")
}

fn here() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/review-r7-ruamel")
}

fn scratch() -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/review-scratch");
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn oracle(args: &[&str]) -> Vec<Value> {
    let out = Command::new("unshare")
        .args(["-rn", "python3", "-I"])
        .arg(here().join("oracle.py"))
        .arg(upstream_dir())
        .arg(scratch().join(format!("oracle-{}", args[0])))
        .args(args)
        .output()
        .expect("unshare python3");
    assert!(
        out.status.success(),
        "oracle failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

const VARIANTS: [(&str, &[Modifier]); 4] = [
    ("tracing", &[Modifier::Tracing]),
    ("application_insights", &[Modifier::ApplicationInsights]),
    ("structured_logging", &[Modifier::StructuredLogging]),
    (
        "all",
        &[
            Modifier::Tracing,
            Modifier::ApplicationInsights,
            Modifier::StructuredLogging,
        ],
    ),
];

enum RustOut {
    Ok(Vec<u8>, Vec<String>),
    Err(&'static str, String, bool),
    Panic(String),
    Hang,
}

/// The real file path: `modifiers::apply` on a scratch file holding the raw bytes.
fn run_rust(raw: Vec<u8>, mods: &'static [Modifier], tag: String) -> RustOut {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let r = std::panic::catch_unwind(move || {
            let dir = scratch().join("rust").join(&tag);
            std::fs::create_dir_all(&dir).unwrap();
            let f = dir.join("template.yaml");
            std::fs::write(&f, &raw).unwrap();
            let mut warns = Vec::new();
            for m in mods {
                // warning via modify() on universal-newline text (apply() only prints it)
                let text = std::fs::read_to_string(&f)
                    .map(|t| t.replace("\r\n", "\n").replace('\r', "\n"));
                if let Ok(t) = &text {
                    if let Ok(r) = modifiers::modify(t, *m) {
                        if let Some(w) = r.warning {
                            warns.push(w.to_string());
                        }
                    }
                }
                if let Err((class, msg)) = modifiers::apply(&f, *m) {
                    let unsupported = msg.contains("not implemented yet in sam-rs");
                    return RustOut::Err(class, msg, unsupported);
                }
            }
            RustOut::Ok(std::fs::read(&f).unwrap(), warns)
        });
        let _ = tx.send(match r {
            Ok(o) => o,
            Err(p) => RustOut::Panic(
                p.downcast_ref::<String>()
                    .cloned()
                    .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default(),
            ),
        });
    });
    rx.recv_timeout(Duration::from_secs(10))
        .unwrap_or(RustOut::Hang)
}

/// Standard base64 decode (no extra dev-dependency).
fn b64(s: &str) -> Vec<u8> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => panic!("bad b64"),
    };
    let bytes: Vec<u8> = s.bytes().filter(|&c| c != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let v: Vec<u32> = chunk.iter().map(|&c| val(c) as u32).collect();
        let n = v
            .iter()
            .enumerate()
            .fold(0u32, |a, (i, x)| a | (x << (18 - 6 * i)));
        out.push((n >> 16) as u8);
        if v.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if v.len() > 3 {
            out.push(n as u8);
        }
    }
    out
}

fn short_diff(a: &[u8], b: &[u8]) -> String {
    let a = String::from_utf8_lossy(a);
    let b = String::from_utf8_lossy(b);
    let (al, bl): (Vec<_>, Vec<_>) = (
        a.split_inclusive('\n').collect(),
        b.split_inclusive('\n').collect(),
    );
    let mut out = String::new();
    let n = al.len().max(bl.len());
    let mut shown = 0;
    for i in 0..n {
        let (x, y) = (al.get(i), bl.get(i));
        if x != y {
            out += &format!("   line {}:\n     py: {:?}\n     rs: {:?}\n", i + 1, x, y);
            shown += 1;
            if shown >= 4 {
                break;
            }
        }
    }
    out
}

fn compare(recs: &[Value], label: &str) -> (BTreeMap<&'static str, usize>, Vec<String>) {
    let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut notes = Vec::new();
    for rec in recs {
        let name = rec["name"].as_str().unwrap().to_owned();
        let raw = b64(rec["input_b64"].as_str().unwrap());
        for (key, mods) in VARIANTS {
            let py = &rec[key];
            let tag = format!("{label}-{}-{key}", name.replace('/', "_"));
            let rs = run_rust(raw.clone(), mods, tag);
            let py_ok = py["ok"].as_bool().unwrap();
            let class = match (&rs, py_ok) {
                (RustOut::Panic(m), _) => {
                    notes.push(format!("PANIC {name} [{key}]: {m}"));
                    "PANIC"
                }
                (RustOut::Hang, _) => {
                    notes.push(format!("HANG {name} [{key}]"));
                    "HANG"
                }
                (RustOut::Ok(out, warns), true) => {
                    let want = b64(py["out_b64"].as_str().unwrap());
                    if *out == want {
                        let pyw: Vec<String> = py["warn"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|w| w.as_str().unwrap().to_owned())
                            .collect();
                        if pyw != *warns {
                            notes
                                .push(format!("WARN-DIFF {name} [{key}]: py={pyw:?} rs={warns:?}"));
                        }
                        "EQUAL"
                    } else {
                        notes.push(format!("SILENT {name} [{key}]\n{}", short_diff(&want, out)));
                        "SILENT"
                    }
                }
                (RustOut::Ok(..), false) => {
                    notes.push(format!(
                        "SILENT(rust-ok, python-raised) {name} [{key}]: py={}",
                        py["exc"]
                    ));
                    "SILENT"
                }
                (RustOut::Err(_, m, true), true) => {
                    notes.push(format!("REFUSED {name} [{key}]: {m}"));
                    "REFUSED"
                }
                (RustOut::Err(c, m, _), true) => {
                    notes.push(format!("RUST_ERR {name} [{key}]: {c}: {m}"));
                    "RUST_ERR"
                }
                (RustOut::Err(c, m, unsup), false) => {
                    let pyc = py["exc"]
                        .as_str()
                        .unwrap_or("")
                        .split(':')
                        .next()
                        .unwrap_or("");
                    if *c != pyc && !unsup {
                        notes.push(format!(
                            "BOTH_ERR(class differs) {name} [{key}]: py={} rs={c}: {m}",
                            py["exc"]
                        ));
                    } else if *unsup {
                        notes.push(format!(
                            "BOTH_ERR(rust refused) {name} [{key}]: py={}",
                            py["exc"]
                        ));
                    }
                    "BOTH_ERR"
                }
            };
            *counts.entry(class).or_default() += 1;
        }
    }
    (counts, notes)
}

#[test]
#[ignore = "review r7 probe: run with --ignored"]
fn adversarial_inputs_vs_ruamel() {
    let mut report = String::new();
    for (label, args) in [
        ("inputs", vec!["inputs", "inputs"]),
        ("corpus", vec!["corpus"]),
    ] {
        let mut a: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        if label == "inputs" {
            a[1] = here().join("inputs").display().to_string();
        }
        let refs: Vec<&str> = a.iter().map(String::as_str).collect();
        let recs = oracle(&refs);
        let (counts, notes) = compare(&recs, label);
        report += &format!("== {label}: {} files, {counts:?}\n", recs.len());
        for n in notes {
            report += &n;
            report += "\n";
        }
    }
    std::fs::write(scratch().join("ruamel_report.txt"), &report).unwrap();
    println!("{report}");
}

/// Deterministic xorshift.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

#[test]
#[ignore = "review r7 probe: run with --ignored"]
fn no_panic_on_garbage() {
    // r7's inputs plus the W3b construct corpus (anchors, tags, directives, ...)
    let w3b = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/w3b-ruamel/inputs");
    let mut seeds: Vec<String> = [here().join("inputs"), w3b]
        .iter()
        .flat_map(|d| std::fs::read_dir(d).unwrap().flatten())
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .collect();
    seeds.sort();
    // a few real rendered templates too, if the app-templates checkout is there
    let tpl = upstream_dir().join("aws-sam-cli-app-templates");
    for p in [
        "python3.12/hello/{{cookiecutter.project_name}}/template.yaml",
        "nodejs20.x/hello/{{cookiecutter.project_name}}/template.yaml",
    ] {
        if let Ok(s) = std::fs::read_to_string(tpl.join(p)) {
            seeds.push(s.replace("{{ cookiecutter.project_name }}", "x"));
        }
    }
    const SPECIAL: &[&str] = &[
        ":",
        "-",
        "?",
        "#",
        "!",
        "&",
        "*",
        "|",
        ">",
        "'",
        "\"",
        "{",
        "}",
        "[",
        "]",
        ",",
        "%",
        "@",
        "`",
        "\t",
        "\n",
        "\r",
        " ",
        "  ",
        "---",
        "...",
        "\\",
        "\u{feff}",
        "\u{85}",
        "\u{2028}",
        "é",
        "🚀",
        "\0",
        "!Ref ",
        "&a ",
        "*a",
        "<<: ",
        "|-\n",
        ">+2\n",
        "%YAML 1.1\n---\n",
        "%TAG !e! tag:x:\n---\n",
        "!!",
        "!<x>",
        "!e!",
        "%2",
        "? ",
        "--- ",
        "...\n",
        "0x",
        "1e",
        ".inf",
        "2001-12-14 1:2:3",
        "| # c\n",
        "<<: [*a, *b]",
        "\\ud800",
    ];
    let mut rng = Rng(0x5eed_1234_abcd_0042);
    let mut panics = Vec::new();
    let mut hangs = Vec::new();
    let mut errs = 0;
    let mut oks = 0;
    let n = 6000;
    for i in 0..n {
        let base = &seeds[rng.below(seeds.len())];
        let chars: Vec<char> = base.chars().collect();
        let input: String = match i % 4 {
            0 => chars[..rng.below(chars.len() + 1)].iter().collect(),
            1 => {
                let mut c = chars.clone();
                for _ in 0..1 + rng.below(6) {
                    let at = rng.below(c.len() + 1);
                    let ins: Vec<char> = SPECIAL[rng.below(SPECIAL.len())].chars().collect();
                    c.splice(at..at, ins);
                }
                c.into_iter().collect()
            }
            2 => {
                let mut c = chars.clone();
                for _ in 0..1 + rng.below(6) {
                    if c.is_empty() {
                        break;
                    }
                    let at = rng.below(c.len());
                    let len = rng.below(8).min(c.len() - at);
                    c.drain(at..at + len);
                }
                c.into_iter().collect()
            }
            _ => (0..rng.below(300))
                .map(|_| {
                    if rng.below(3) == 0 {
                        SPECIAL[rng.below(SPECIAL.len())].to_owned()
                    } else {
                        char::from_u32(32 + rng.below(95) as u32)
                            .unwrap()
                            .to_string()
                    }
                })
                .collect(),
        };
        let m = [
            Modifier::Tracing,
            Modifier::ApplicationInsights,
            Modifier::StructuredLogging,
        ][i % 3];
        let (tx, rx) = mpsc::channel();
        let inp = input.clone();
        std::thread::spawn(move || {
            let r = std::panic::catch_unwind(|| modifiers::modify(&inp, m).map(|_| ()));
            let _ = tx.send(r.map_err(|p| {
                p.downcast_ref::<String>()
                    .cloned()
                    .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default()
            }));
        });
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(Ok(()))) => oks += 1,
            Ok(Ok(Err(_))) => errs += 1,
            Ok(Err(msg)) => {
                let f = scratch().join(format!("panic-{i}.yaml"));
                std::fs::write(&f, &input).unwrap();
                panics.push(format!("#{i} {m:?} {}: {msg}", f.display()));
            }
            Err(_) => {
                let f = scratch().join(format!("hang-{i}.yaml"));
                std::fs::write(&f, &input).unwrap();
                hangs.push(format!("#{i} {m:?} {}", f.display()));
            }
        }
    }
    let summary = format!(
        "no-panic sweep: {n} inputs, ok={oks} err={errs} panics={} hangs={}\n{}\n{}\n",
        panics.len(),
        hangs.len(),
        panics.join("\n"),
        hangs.join("\n")
    );
    std::fs::write(scratch().join("nopanic_report.txt"), &summary).unwrap();
    println!("{summary}");
    assert!(panics.is_empty() && hangs.is_empty(), "{summary}");
}
