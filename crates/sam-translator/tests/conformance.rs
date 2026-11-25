//! Translator conformance against upstream's golden fixtures (milestones.md M1).
//!
//! Mirrors `tests/translator/test_translator.py` of serverless-application-model:
//!
//! * success fixtures (`input/*.yaml` not starting with `error_`, `translate_`,
//!   `feature_toggle_`) run once per partition: aws/ap-southeast-1, aws-cn/cn-north-1,
//!   aws-us-gov/us-gov-west-1, against `output/[<partition>/]<name>.json`;
//!   `parameter_values = {param1: value1, param2: value2}`, the mocked managed-policy map
//!   and SAR of the upstream test (`sam_common::aws` fakes), feature toggles off;
//!   compared after `deep_sort_lists` (lists sorted by upstream's comparator except under
//!   `Layers`) with Python `==` semantics;
//! * `error_*` fixtures (aws/ap-southeast-1) must fail with `InvalidDocumentException`
//!   whose joined, cause-sorted message equals `errorMessage` (after upstream's
//!   `u'x'` -> `'x'` substitution);
//! * a panic, a missing expected file or a case running over 30 s is a failure.
//!
//! Denominator: 581 x 3 + 321 = 2064. Run:
//!
//! ```text
//! cargo test -p sam-translator --test conformance -- --nocapture
//! ```
//!
//! Fixtures are read in place from `SAM_UPSTREAM_DIR` (the directory holding
//! `serverless-application-model`), else from the first ancestor with
//! `upstream/serverless-application-model`; without either the test prints SKIP (and fails
//! under `SAM_RS_STRICT=1`, `make check-strict`).
//! Set `CONFORMANCE_VERBOSE=1` to list every failing case.
//!
//! Ratchet: `tests/conformance-passing.txt` lists case IDs that must pass. A listed case
//! that fails, or a passing case that is not listed, fails the test, so the list (and
//! the pass count) only grows.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use sam_common::aws::{
    FixtureManagedPolicies, FixtureServerlessRepo, StaticAwsContext, TEST_PARTITIONS,
};
use sam_template::pyjson::{self, DumpOptions};
use sam_template::yaml::{self, LoadMode};
use sam_translator::{transform, AllFeaturesOff, TransformContext, TransformError};
use serde_json::{Map, Value};

const EXPECTED_TOTAL: usize = 2064;
const CASE_TIMEOUT: Duration = Duration::from_secs(30);

fn upstream_dir() -> Option<PathBuf> {
    let rel = Path::new("serverless-application-model/tests/translator");
    if let Ok(d) = std::env::var("SAM_UPSTREAM_DIR") {
        return Some(Path::new(&d).join(rel)).filter(|p| p.is_dir());
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .map(|a| a.join("upstream").join(rel))
        .find(|p| p.is_dir())
}

// ---------------------------------------------------------------------------------------
// Upstream comparison semantics.

/// Python `==` between JSON-loaded objects (`1 == 1.0 == True`, dicts unordered).
fn py_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| py_eq(p, q))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| py_eq(v, w)))
        }
        _ => match (num(a), num(b)) {
            (Some(x), Some(y)) => x.partial_cmp(&y) == Some(Ordering::Equal),
            _ => false,
        },
    }
}

/// Numeric view (bool is an int in Python). Integers compare exactly via i128.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Num {
    Int(i128),
    Float(f64),
}

impl Num {
    fn partial_cmp(&self, other: &Num) -> Option<Ordering> {
        match (self, other) {
            (Num::Int(a), Num::Int(b)) => Some(a.cmp(b)),
            (a, b) => a.as_f64().partial_cmp(&b.as_f64()),
        }
    }
    fn as_f64(&self) -> f64 {
        match self {
            Num::Int(i) => *i as f64,
            Num::Float(f) => *f,
        }
    }
}

fn num(v: &Value) -> Option<Num> {
    match v {
        Value::Bool(b) => Some(Num::Int(i128::from(*b))),
        Value::Number(n) => Some(if let Some(i) = n.as_i64() {
            Num::Int(i128::from(i))
        } else if let Some(u) = n.as_u64() {
            Num::Int(i128::from(u))
        } else {
            Num::Float(n.as_f64().unwrap_or(f64::NAN))
        }),
        _ => None,
    }
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Python `a < b`; `Err` is a `TypeError`.
fn py_lt(a: &Value, b: &Value) -> Result<bool, ()> {
    match (a, b) {
        (Value::String(x), Value::String(y)) => Ok(x < y),
        (Value::Array(x), Value::Array(y)) => {
            for (p, q) in x.iter().zip(y) {
                if !py_eq(p, q) {
                    return py_lt(p, q);
                }
            }
            Ok(x.len() < y.len())
        }
        _ => match (num(a), num(b)) {
            (Some(x), Some(y)) => Ok(x.partial_cmp(&y) == Some(Ordering::Less)),
            _ => Err(()),
        },
    }
}

/// `custom_list_data_comparator`.
fn compare(a: &Value, b: &Value) -> i32 {
    let (sa, sb);
    let (a, b) = if a.is_object() && b.is_object() {
        sa = Value::String(pyjson::dumps(a, &DumpOptions::sorted()));
        sb = Value::String(pyjson::dumps(b, &DumpOptions::sorted()));
        (&sa, &sb)
    } else {
        (a, b)
    };
    match (py_lt(b, a), py_lt(a, b)) {
        (Ok(gt), Ok(lt)) => i32::from(gt) - i32::from(lt),
        _ => {
            let (s1, s2) = (type_name(a), type_name(b));
            i32::from(s1 > s2) - i32::from(s1 < s2)
        }
    }
}

/// CPython `list.sort` with a `cmp_to_key` key: `count_run` + binary insertion sort,
/// which is the whole algorithm below 64 elements.
// shortcut: lists of 64+ elements use a stable merge sort instead of the full timsort
// merge logic; identical whenever the comparator is a consistent total preorder.
fn py_sort(items: &mut [Value]) {
    let lt = |x: &Value, y: &Value| compare(x, y) < 0;
    let n = items.len();
    if n < 2 {
        return;
    }
    if n >= 64 {
        let mut v = items.to_vec();
        merge_sort(&mut v, &lt);
        items.clone_from_slice(&v);
        return;
    }
    // count_run
    let mut run = 2;
    if lt(&items[1], &items[0]) {
        while run < n && lt(&items[run], &items[run - 1]) {
            run += 1;
        }
        items[..run].reverse();
    } else {
        while run < n && !lt(&items[run], &items[run - 1]) {
            run += 1;
        }
    }
    // binarysort
    for start in run..n {
        let (mut l, mut r) = (0, start);
        while l < r {
            let p = l + ((r - l) >> 1);
            if lt(&items[start], &items[p]) {
                r = p;
            } else {
                l = p + 1;
            }
        }
        items[l..=start].rotate_right(1);
    }
}

fn merge_sort(v: &mut Vec<Value>, lt: &dyn Fn(&Value, &Value) -> bool) {
    if v.len() < 2 {
        return;
    }
    let mut right = v.split_off(v.len() / 2);
    merge_sort(v, lt);
    merge_sort(&mut right, lt);
    let left = std::mem::take(v);
    let (mut i, mut j) = (left.into_iter().peekable(), right.into_iter().peekable());
    while let (Some(a), Some(b)) = (i.peek(), j.peek()) {
        if lt(b, a) {
            v.push(j.next().unwrap());
        } else {
            v.push(i.next().unwrap());
        }
    }
    v.extend(i);
    v.extend(j);
}

/// `deep_sort_lists`. Upstream's `DO_NOT_SORT = ["Layers"]` is declared but its
/// `deep_sort_lists` sorts every list; lists under `Layers` are kept in order here only
/// if upstream starts honouring it (it does not at the pinned commit).
fn deep_sort_lists(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, x)| (k.clone(), deep_sort_lists(x)))
                .collect::<Map<_, _>>(),
        ),
        Value::Array(a) => {
            let mut items: Vec<Value> = a.iter().map(deep_sort_lists).collect();
            py_sort(&mut items);
            Value::Array(items)
        }
        other => other.clone(),
    }
}

// ---------------------------------------------------------------------------------------
// Cases.

#[derive(Debug, Clone)]
enum Kind {
    Success {
        partition: &'static str,
        region: &'static str,
    },
    Error,
}

#[derive(Debug, Clone)]
struct Case {
    name: String,
    kind: Kind,
}

impl Case {
    fn id(&self) -> String {
        match &self.kind {
            Kind::Success { partition, .. } => format!("{}[{partition}]", self.name),
            Kind::Error => self.name.clone(),
        }
    }
}

fn params() -> Map<String, Value> {
    Map::from_iter([
        ("param1".to_owned(), Value::from("value1")),
        ("param2".to_owned(), Value::from("value2")),
    ])
}

fn run_case(dir: &Path, case: &Case) -> Result<(), String> {
    let text = std::fs::read_to_string(dir.join("input").join(format!("{}.yaml", case.name)))
        .map_err(|e| format!("read input: {e}"))?;
    let (input, non_string_keys) =
        yaml::load_keyed(&text, LoadMode::Translator).map_err(|e| format!("load input: {e}"))?;
    let (partition, region) = match case.kind {
        Kind::Success { partition, region } => (partition, region),
        Kind::Error => ("aws", "ap-southeast-1"),
    };
    let expected_path = match case.kind {
        Kind::Success {
            partition: "aws", ..
        }
        | Kind::Error => dir.join("output").join(format!("{}.json", case.name)),
        Kind::Success { partition, .. } => dir
            .join("output")
            .join(partition)
            .join(format!("{}.json", case.name)),
    };
    let expected: Value = serde_json::from_str(
        &std::fs::read_to_string(&expected_path)
            .map_err(|e| format!("read {}: {e}", expected_path.display()))?,
    )
    .map_err(|e| format!("parse expected: {e}"))?;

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
    let result = transform(input, &params(), &ctx);
    match (&case.kind, result) {
        (Kind::Success { .. }, Ok(out)) => {
            if py_eq(&deep_sort_lists(&out), &deep_sort_lists(&expected)) {
                Ok(())
            } else {
                Err("output differs".into())
            }
        }
        (Kind::Success { .. }, Err(e)) => Err(e.to_string()),
        (Kind::Error, Ok(_)) => Err("expected InvalidDocumentException, got a template".into()),
        (Kind::Error, Err(TransformError::InvalidDocument(doc))) => {
            let got = strip_u_prefix(&sorted_error_message(&doc));
            let want = expected["errorMessage"].as_str().unwrap_or_default();
            if got == want {
                Ok(())
            } else {
                Err(format!(
                    "message differs:\n    got:  {got}\n    want: {want}"
                ))
            }
        }
        (Kind::Error, Err(e)) => Err(e.to_string()),
    }
}

/// `re.sub(r"u'([A-Za-z0-9]*)'", r"'\1'", message)`.
fn strip_u_prefix(s: &str) -> String {
    let re = regex_lite(s);
    re.unwrap_or_else(|| s.to_owned())
}

fn regex_lite(s: &str) -> Option<String> {
    if !s.contains("u'") {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("u'") {
        let after = &rest[i + 2..];
        let word_len = after
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(after.len());
        if after[word_len..].starts_with('\'') {
            out.push_str(&rest[..i]);
            out.push('\'');
            out.push_str(&after[..word_len]);
            out.push('\'');
            rest = &after[word_len + 1..];
        } else {
            out.push_str(&rest[..i + 2]);
            rest = after;
        }
    }
    out.push_str(rest);
    Some(out)
}

fn run_guarded(dir: &Path, case: &Case) -> Result<(), String> {
    let (tx, rx) = mpsc::channel();
    let (dir, c) = (dir.to_owned(), case.clone());
    std::thread::spawn(move || {
        let r = std::panic::catch_unwind(|| run_case(&dir, &c))
            .unwrap_or_else(|_| Err("panicked".into()));
        let _ = tx.send(r);
    });
    rx.recv_timeout(CASE_TIMEOUT)
        .unwrap_or_else(|_| Err(format!("timed out after {CASE_TIMEOUT:?}")))
}

fn enumerate(dir: &Path) -> Vec<Case> {
    let mut names: Vec<String> = std::fs::read_dir(dir.join("input"))
        .unwrap()
        .filter_map(|e| {
            let p = e.ok()?.path();
            (p.extension()? == "yaml").then(|| p.file_stem().unwrap().to_string_lossy().into())
        })
        .collect();
    names.sort();
    let mut cases = Vec::new();
    for name in names {
        if name.starts_with("error_") {
            cases.push(Case {
                name,
                kind: Kind::Error,
            });
        } else if !name.starts_with("translate_") && !name.starts_with("feature_toggle_") {
            for (partition, region) in TEST_PARTITIONS {
                cases.push(Case {
                    name: name.clone(),
                    kind: Kind::Success { partition, region },
                });
            }
        }
    }
    cases
}

fn family(name: &str) -> &str {
    let n = name.strip_prefix("error_").unwrap_or(name);
    n.split('_').next().unwrap_or(n)
}

#[test]
fn translator_conformance() {
    let Some(dir) = upstream_dir() else {
        skip("upstream serverless-application-model not found (set SAM_UPSTREAM_DIR)");
        return;
    };
    let cases = enumerate(&dir);
    let verbose = std::env::var_os("CONFORMANCE_VERBOSE").is_some();
    let ratchet: BTreeSet<String> = include_str!("conformance-passing.txt")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_owned)
        .collect();

    let (mut pass_success, mut pass_error, mut n_success, mut n_error) = (0, 0, 0, 0);
    let mut by_family: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let (mut regressions, mut new_passes) = (Vec::new(), Vec::new());
    for case in &cases {
        let result = run_guarded(&dir, case);
        let ok = result.is_ok();
        match case.kind {
            Kind::Success { .. } => {
                n_success += 1;
                pass_success += usize::from(ok);
            }
            Kind::Error => {
                n_error += 1;
                pass_error += usize::from(ok);
            }
        }
        let f = by_family.entry(family(&case.name).to_owned()).or_default();
        f.0 += usize::from(ok);
        f.1 += 1;
        let id = case.id();
        match (ok, ratchet.contains(&id)) {
            (false, true) => regressions.push(id.clone()),
            (true, false) => new_passes.push(id.clone()),
            _ => {}
        }
        if let (true, Err(e)) = (verbose, &result) {
            println!("FAIL {id}: {e}");
        }
    }
    let ids: BTreeSet<String> = cases.iter().map(Case::id).collect();
    let stale: Vec<&String> = ratchet.difference(&ids).collect();
    let total = n_success + n_error;
    let pass = pass_success + pass_error;
    for (f, (p, n)) in &by_family {
        println!("  {f:<16} {p:>4} / {n}");
    }
    println!(
        "PASS {pass} / {total} (success {pass_success}/{n_success}, error {pass_error}/{n_error})"
    );
    assert_eq!(total, EXPECTED_TOTAL, "fixture denominator changed");
    assert!(
        stale.is_empty(),
        "conformance-passing.txt lists ids that are not cases:\n{}",
        stale
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(
        regressions.is_empty(),
        "cases in conformance-passing.txt now fail:\n{}",
        regressions.join("\n")
    );
    assert!(
        new_passes.is_empty(),
        "new passing cases; add them to tests/conformance-passing.txt:\n{}",
        new_passes.join("\n")
    );
}

// ---------------------------------------------------------------------------------------
// The comparison helpers themselves.

#[test]
fn deep_sort_matches_python() {
    use serde_json::json;
    // Expected orders computed with upstream's deep_sort_lists on CPython 3.12.
    let v = json!([3, "b", {"z": 1}, [2, 1], null, 1.5, "a", true, {"a": 2}]);
    assert_eq!(
        deep_sort_lists(&v),
        json!([null, true, {"a": 2}, {"z": 1}, 1.5, 3, [1, 2], "a", "b"])
    );
    assert!(py_eq(&json!({"a": [1, 2.0]}), &json!({"a": [true, 2]})));
    assert!(!py_eq(&json!({"a": 1}), &json!({"a": "1"})));
    let long: Vec<Value> = (0..100).rev().map(Value::from).collect();
    let sorted = deep_sort_lists(&Value::Array(long));
    assert_eq!(sorted[0], 0);
    assert_eq!(sorted[99], 99);
    assert_eq!(
        strip_u_prefix("Property u'Foo' and u'a-b' u'x'"),
        "Property 'Foo' and u'a-b' 'x'"
    );
}

/// Prints `deep_sort_lists` of every expected output as one JSON line per file, for a
/// one-off comparison against upstream's Python implementation
/// (`DEEP_SORT_DUMP=1 cargo test -p sam-translator --test conformance dump_deep_sort -- --nocapture`).
#[test]
fn dump_deep_sort() {
    let (Some(dir), true) = (upstream_dir(), std::env::var_os("DEEP_SORT_DUMP").is_some()) else {
        return;
    };
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir.join("output"))
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();
    for f in files {
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        println!(
            "DS {} {}",
            f.file_name().unwrap().to_string_lossy(),
            pyjson::dumps(&deep_sort_lists(&v), &DumpOptions::default())
        );
    }
}

/// Prints our output and the expected output for one case, both deep-sorted, for
/// debugging (`CONFORMANCE_DUMP=<fixture>[:<partition>] cargo test -p sam-translator
/// --test conformance dump_case -- --nocapture`).
#[test]
fn dump_case() {
    let (Some(dir), Ok(spec)) = (upstream_dir(), std::env::var("CONFORMANCE_DUMP")) else {
        return;
    };
    let (name, partition) = spec.split_once(':').unwrap_or((&spec, "aws"));
    let (_, region) = TEST_PARTITIONS
        .iter()
        .find(|(p, _)| *p == partition)
        .copied()
        .unwrap();
    let text = std::fs::read_to_string(dir.join("input").join(format!("{name}.yaml"))).unwrap();
    let (input, non_string_keys) = yaml::load_keyed(&text, LoadMode::Translator).unwrap();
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
    let out = match transform(input, &params(), &ctx) {
        Ok(v) => deep_sort_lists(&v),
        Err(e) => Value::String(e.to_string()),
    };
    let sub = if partition == "aws" {
        String::new()
    } else {
        format!("{partition}/")
    };
    let exp: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join("output").join(format!("{sub}{name}.json"))).unwrap(),
    )
    .unwrap();
    let opts = DumpOptions::indented(2);
    let opts = DumpOptions {
        sort_keys: true,
        ..opts
    };
    std::fs::write(
        std::env::var("DUMP_GOT").unwrap_or("got.json".into()),
        pyjson::dumps(&out, &opts),
    )
    .unwrap();
    std::fs::write(
        std::env::var("DUMP_WANT").unwrap_or("want.json".into()),
        pyjson::dumps(&deep_sort_lists(&exp), &opts),
    )
    .unwrap();
}

/// A test's fixture or tool is missing: print SKIP for a dev run, fail the test when
/// `SAM_RS_STRICT=1` (`make check-strict`), so a missing tool cannot hide a regression.
fn skip(why: &str) {
    if std::env::var_os("SAM_RS_STRICT").is_some_and(|v| v == "1") {
        panic!("SAM_RS_STRICT=1 and {why}");
    }
    eprintln!("SKIP: {why}");
}

/// `get_exception_error_message` from upstream `test_translator.py`: the top message, then
/// each cause's message sorted by `_exception_sort_key` (stable), joined with spaces. Only
/// the test harness sorts; the library keeps raise order (`InvalidDocument::joined_message`).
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
