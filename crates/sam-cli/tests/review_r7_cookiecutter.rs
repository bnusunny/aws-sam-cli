//! Review r7: sam_cli::cookiecutter (minijinja) vs Python cookiecutter 2.7.1 / Jinja2 on small
//! purpose-built templates (tests/review-r7-cookiecutter/make_templates.py). The Python oracle
//! runs under `unshare -rn` with HOME pointed into target/review-scratch.
//!
//! Run: cargo test -p sam-cli --test review_r7_cookiecutter -- --nocapture

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use sam_cli::cookiecutter::{cookiecutter, Options};
use serde_json::{json, Value};

fn here() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/review-r7-cookiecutter")
}

fn scratch() -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/review-scratch/cc")
        .canonicalize()
        .unwrap_or_else(|_| {
            let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/review-scratch/cc");
            std::fs::create_dir_all(&p).unwrap();
            p.canonicalize().unwrap()
        });
    p
}

fn b64(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn tree(root: &Path) -> BTreeMap<String, Value> {
    use std::os::unix::fs::PermissionsExt;
    let mut out = BTreeMap::new();
    fn rec(root: &Path, dir: &Path, out: &mut BTreeMap<String, Value>, depth: usize) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            if rel.starts_with("home") {
                continue;
            }
            let ft = e.file_type().unwrap();
            if ft.is_symlink() {
                out.insert(
                    rel,
                    json!({"kind": "link", "to": std::fs::read_link(&p).unwrap().to_string_lossy()}),
                );
            } else if ft.is_dir() {
                out.insert(rel, json!({"kind": "dir"}));
                if depth < 40 {
                    rec(root, &p, out, depth + 1);
                }
            } else {
                let bytes = std::fs::read(&p).unwrap();
                let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
                out.insert(
                    rel,
                    json!({"kind": "file", "b64": b64(&bytes), "mode": format!("0o{mode:o}")}),
                );
            }
        }
    }
    rec(root, root, &mut out, 0);
    out
}

fn dec(s: &str) -> String {
    let val = |c: u8| match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        _ => 63,
    } as u32;
    let bytes: Vec<u8> = s.bytes().filter(|&c| c != b'=').collect();
    let mut out = Vec::new();
    for ch in bytes.chunks(4) {
        let n = ch
            .iter()
            .enumerate()
            .fold(0u32, |a, (i, &x)| a | (val(x) << (18 - 6 * i)));
        out.push((n >> 16) as u8);
        if ch.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if ch.len() > 3 {
            out.push(n as u8);
        }
    }
    format!("{:?}", String::from_utf8_lossy(&out))
}

fn show(v: Option<&Value>) -> String {
    match v {
        None => "<absent>".into(),
        Some(v) if v["kind"] == "file" => {
            format!("file {} {}", v["mode"], dec(v["b64"].as_str().unwrap()))
        }
        Some(v) => v.to_string(),
    }
}

#[test]
#[ignore = "review r7 probe: run with --ignored"]
fn cookiecutter_vs_python() {
    let s = scratch();
    // keep the replay file / ~/.cookiecutters in scratch (set once; single test in this binary)
    std::env::set_var("HOME", s.join("rust-home"));
    let templates = s.join("templates");
    let st = Command::new("python3")
        .arg("-I")
        .arg(here().join("make_templates.py"))
        .arg(&templates)
        .status()
        .unwrap();
    assert!(st.success());
    let out = Command::new("unshare")
        .args(["-rn", "python3", "-I"])
        .arg(here().join("oracle.py"))
        .arg(&templates)
        .arg(s.join("py"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let abs = templates.join("..").join("ABS_ESCAPE.txt");
    let mut report = String::new();
    let mut equal = 0;
    for line in String::from_utf8(out.stdout).unwrap().lines() {
        let py: Value = serde_json::from_str(line).unwrap();
        let name = py["name"].as_str().unwrap().to_owned();
        let w = s.join("rs").join(&name);
        let _ = std::fs::remove_dir_all(&w);
        let out_dir = w.join("out/a/b");
        std::fs::create_dir_all(&out_dir).unwrap();
        let _ = std::fs::remove_file(&abs);
        let tpl = templates.join(&name).display().to_string();
        let (tx, rx) = mpsc::channel();
        let od = out_dir.clone();
        std::thread::spawn(move || {
            let r = std::panic::catch_unwind(|| {
                cookiecutter(&Options {
                    template: tpl,
                    output_dir: od,
                    no_input: true,
                    extra_context: None,
                    ..Default::default()
                })
                .map(|_| ())
                .map_err(|e| format!("{e:?} / {e}"))
            });
            let _ = tx.send(r.map_err(|p| {
                p.downcast_ref::<String>()
                    .cloned()
                    .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default()
            }));
        });
        let rs = match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(Ok(Ok(()))) => "ok".to_owned(),
            Ok(Ok(Err(e))) => format!("ERR {e}"),
            Ok(Err(p)) => format!("PANIC {p}"),
            Err(_) => "HANG".to_owned(),
        };
        let rs_abs = abs.exists();
        let rs_tree = tree(&w);
        let py_tree: BTreeMap<String, Value> = serde_json::from_value(py["tree"].clone()).unwrap();
        let py_res = if py["ok"].as_bool().unwrap() {
            "ok".to_owned()
        } else {
            format!("ERR {}", py["exc"].as_str().unwrap())
        };
        let same_status = (py_res == "ok") == (rs == "ok");
        let mut diffs = Vec::new();
        let keys: std::collections::BTreeSet<_> = py_tree.keys().chain(rs_tree.keys()).collect();
        for k in keys {
            let (a, b) = (py_tree.get(k), rs_tree.get(k));
            if a != b {
                diffs.push(format!(
                    "    {k}:\n      py: {}\n      rs: {}",
                    show(a),
                    show(b)
                ));
            }
        }
        if same_status && diffs.is_empty() && py["abs_escape"] == rs_abs {
            equal += 1;
            report += &format!("EQUAL {name} ({py_res:.80})\n");
        } else {
            report += &format!(
                "DIFF {name}\n  py: {py_res:.300}\n  rs: {rs:.300}\n  abs_escape py={} rs={rs_abs}\n{}\n",
                py["abs_escape"],
                diffs.join("\n")
            );
        }
    }
    report = format!("equal templates: {equal}\n{report}");
    std::fs::write(s.join("cookiecutter_report.txt"), &report).unwrap();
    println!("{report}");
}
