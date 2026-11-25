//! `pyjson` against the installed CPython (`python3`), when there is one.
//!
//! * `random_values_match_json_dumps`: proptest generates JSON values (Unicode incl.
//!   astral and control characters, ints, floats, nesting); Python `json.dumps` writes
//!   each with four option sets; the bytes must match.
//! * `random_floats_match_repr`: Python generates random IEEE-754 bit patterns and their
//!   `repr`; `float_repr` must match.
//!
//! Without `python3` both tests print SKIP and pass (fail under `SAM_RS_STRICT=1`).

use std::io::Write;
use std::process::{Command, Stdio};

use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
use sam_template::logical_id::sha1_hex;
use sam_template::pyjson::{self, DumpOptions};
use serde_json::{Map, Number, Value};

fn python(script: &str, stdin: &str) -> Option<String> {
    let mut child = Command::new("python3")
        .args(["-I", "-c", script])
        .env("PYTHONIOENCODING", "utf-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .ok()?;
    // Feed stdin from a thread: Python answers line by line, and a full stdout pipe
    // would otherwise block both sides.
    let mut pipe = child.stdin.take().unwrap();
    let data = stdin.to_owned();
    let writer = std::thread::spawn(move || pipe.write_all(data.as_bytes()));
    let out = child.wait_with_output().ok()?;
    writer.join().unwrap().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8(out.stdout).unwrap())
}

fn arb_string() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-zA-Z0-9 _:/.${}-]{0,12}",
        any::<String>(),
        prop::collection::vec(
            prop_oneof![
                Just('\u{0}'),
                Just('\u{1f}'),
                Just('\u{7f}'),
                Just('"'),
                Just('\\'),
                Just('\n'),
                Just('é'),
                Just('\u{2028}'),
                Just('\u{ffff}'),
                Just('😀'),
                Just('\u{10ffff}'),
            ],
            0..6
        )
        .prop_map(|v| v.into_iter().collect()),
    ]
}

fn arb_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(|i| Value::Number(i.into())),
        any::<u64>().prop_map(|u| Value::Number(u.into())),
        any::<f64>()
            .prop_filter_map("finite", Number::from_f64)
            .prop_map(Value::Number),
        prop_oneof![Just(1e16), Just(1e-5), Just(0.1), Just(-0.0), Just(1e22)]
            .prop_map(|f| Value::Number(Number::from_f64(f).unwrap())),
        arb_string().prop_map(Value::String),
    ];
    leaf.prop_recursive(4, 32, 6, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(Value::Array),
            prop::collection::vec((arb_string(), inner), 0..6)
                .prop_map(|kv| Value::Object(kv.into_iter().collect::<Map<_, _>>())),
        ]
    })
}

const DUMPS: &str = r#"
import sys, json
for line in sys.stdin:
    v = json.loads(line)
    print(json.dumps(v))
    print(json.dumps(v, separators=(",", ":"), sort_keys=True))
    print(json.dumps(v, ensure_ascii=False, sort_keys=True))
    print(json.dumps(v, indent=2).replace("\n", "\\n"))
"#;

#[test]
fn random_values_match_json_dumps() {
    // Fixed seed so a failure reproduces; float edge cases (ties) are covered
    // exhaustively-by-construction in `random_floats_match_repr`.
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::deterministic_rng(RngAlgorithm::ChaCha),
    );
    let strategy = arb_value();
    let mut values: Vec<Value> = (0..400)
        .map(|_| strategy.new_tree(&mut runner).unwrap().current())
        .collect();
    values.extend(regression_values());
    let input: String = values
        .iter()
        .map(|v| serde_json::to_string(v).unwrap() + "\n")
        .collect();
    let Some(out) = python(DUMPS, &input) else {
        skip("python3 not available");
        return;
    };
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), values.len() * 4);
    let opts = [
        DumpOptions::default(),
        DumpOptions::compact_sorted(),
        DumpOptions {
            ensure_ascii: false,
            sort_keys: true,
            ..Default::default()
        },
        DumpOptions::indented(2),
    ];
    let mut checked = 0;
    for (i, v) in values.iter().enumerate() {
        for (j, o) in opts.iter().enumerate() {
            let mut got = pyjson::dumps(v, o);
            if j == 3 {
                got = got.replace('\n', "\\n");
            }
            assert_eq!(got, lines[i * 4 + j], "value {v} options {o:?}");
            checked += 1;
        }
        // The logical-ID hash input is the compact sorted form.
        assert_eq!(
            sha1_hex(pyjson::dumps_compact_sorted(v).as_bytes()),
            sha1_hex(lines[i * 4 + 1].as_bytes())
        );
    }
    println!("PYJSON-PARITY {checked} / {checked}");
}

const FLOATS: &str = r#"
import random, struct, math
r = random.Random(1234)
n = 0
while n < 3000:
    bits = r.getrandbits(64)
    f = struct.unpack("<d", struct.pack("<Q", bits))[0]
    if math.isfinite(f):
        print(bits, repr(f)); n += 1
# Values on a 0.25 / 0.5 grid near 2**50..2**53: 17-digit shortest-repr ties.
for _ in range(2000):
    f = r.randrange(2**48, 2**53) / 4.0
    print(struct.unpack("<Q", struct.pack("<d", f))[0], repr(f))
for e in range(-330, 309):
    f = float("1e%d" % e) if e > -324 else 5e-324
    print(struct.unpack("<Q", struct.pack("<d", f))[0], repr(f))
"#;

#[test]
fn random_floats_match_repr() {
    let Some(out) = python(FLOATS, "") else {
        skip("python3 not available");
        return;
    };
    let mut n = 0;
    for line in out.lines() {
        let (bits, want) = line.split_once(' ').unwrap();
        let f = f64::from_bits(bits.parse().unwrap());
        assert_eq!(pyjson::float_repr(f), want, "bits {bits}");
        n += 1;
    }
    assert!(n > 3000);
    println!("FLOAT-REPR-PARITY {n} / {n}");
}

/// Values that once failed under a random seed (before the runner was seeded). Each is
/// also checked against the Python output recorded at the time, so it runs without
/// `python3`.
const REGRESSIONS: &[(&str, &str)] = &[
    // Flake seen at main bce4263, 1 in ~51 runs: 1326886527249370.25 is an exact tie
    // between two shortest 17-digit strings; Python prints ...370.2, Rust's `{:e}`
    // printed ...370.3. Fixed in pyjson::float_repr (b304cfa).
    (
        r#"{"":1326886527249370.2,"n":null,"$@`𑨢¥ৎ𑲘𝌮ৗ\"𐒥�=?< O&్`":0.1,"\u0000😀 😀":false}"#,
        r#"{"": 1326886527249370.2, "n": null, "$@`\ud806\ude22\u00a5\u09ce\ud807\udc98\ud834\udf2e\u09d7\"\ud801\udca5\ufffd=?< O&\u0c4d`": 0.1, "\u0000\ud83d\ude00\u2028\ud83d\ude00": false}"#,
    ),
];

fn regression_values() -> Vec<Value> {
    REGRESSIONS
        .iter()
        .map(|(json, _)| serde_json::from_str(json).unwrap())
        .collect()
}

#[test]
fn regression_values_match_recorded_python() {
    for (json, python) in REGRESSIONS {
        let v: Value = serde_json::from_str(json).unwrap();
        assert_eq!(pyjson::dumps(&v, &DumpOptions::default()), *python);
    }
}

/// A test's fixture or tool is missing: print SKIP for a dev run, fail the test when
/// `SAM_RS_STRICT=1` (`make check-strict`), so a missing tool cannot hide a regression.
fn skip(why: &str) {
    if std::env::var_os("SAM_RS_STRICT").is_some_and(|v| v == "1") {
        panic!("SAM_RS_STRICT=1 and {why}");
    }
    eprintln!("SKIP: {why}");
}
