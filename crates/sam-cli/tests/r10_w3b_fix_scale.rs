//! r10/w3b fix F9: loading a template is linear in the size of one mapping (it was
//! quadratic: a scan of the keys, and of the comment entries, for every key). A quadratic
//! load of these maps takes about a minute in a debug build; linear, about 2 s each.

use std::time::{Duration, Instant};

use sam_cli::commands::init::modifiers::{self, Modifier};

fn one_map(n: usize, item: impl Fn(usize) -> String) -> String {
    let mut s =
        "Resources:\n  F:\n    Type: AWS::Serverless::Function\n    Properties:\n".to_owned();
    for i in 0..n {
        s += &item(i);
    }
    s
}

#[test]
fn a_large_mapping_loads_in_linear_time() {
    for (what, text) in [
        (
            "plain keys",
            one_map(40_000, |i| format!("      K{i}: v\n")),
        ),
        (
            "anchored values",
            one_map(40_000, |i| format!("      K{i}: &a{i} v\n")),
        ),
        (
            "commented keys",
            one_map(40_000, |i| format!("      K{i}: v # c{i}\n")),
        ),
    ] {
        let t = Instant::now();
        let r = modifiers::modify(&text, Modifier::Tracing).unwrap();
        assert!(r.text.contains("      K39999: "), "{what}");
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "{what}: {:?}",
            t.elapsed()
        );
    }
}

#[test]
fn a_duplicate_key_in_a_large_mapping_is_still_found() {
    let mut text = one_map(20_000, |i| format!("      K{i}: v\n"));
    text += "      K7: again\n";
    let e = modifiers::modify(&text, Modifier::Tracing).unwrap_err();
    assert_eq!(e.class(), "DuplicateKeyError");
}
