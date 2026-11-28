//! Every recorded page, replayed at the widths upstream rendered it at
//! (`tests/fixtures/help-rendered-1.174.1.json`, from `tools/dump_help.sh`).

use super::*;

fn rendered() -> Value {
    serde_json::from_str(include_str!(
        "../../tests/fixtures/help-rendered-1.174.1.json"
    ))
    .expect("rendered fixture")
}

/// `COLUMNS` as samcli turns it into the formatter width.
fn width_for(columns: &str) -> usize {
    (columns.parse::<usize>().expect("columns") - 5).max(60)
}

#[test]
fn every_page_matches_upstream_at_every_width() {
    let r = rendered();
    let mut checked = 0;
    for (path, by_width) in r["commands"].as_object().expect("commands") {
        let words: Vec<&str> = path.split(' ').filter(|w| !w.is_empty()).collect();
        for (columns, want) in by_width.as_object().expect("widths") {
            let rich = columns.parse().expect("columns");
            let got = render_with(&words, width_for(columns), rich, None).expect("recorded page");
            assert_eq!(
                got,
                want.as_str().expect("text"),
                "sam {path} --help at COLUMNS={columns}"
            );
            checked += 1;
        }
    }
    assert!(checked >= 47 * 5, "{checked}");
}

/// Expected values from Python 3.12 `TextWrapper().wordsep_re.split`.
#[test]
fn textwrap_chunks_like_python() {
    assert_eq!(split_chunks("account-id x"), ["account-", "id", " ", "x"]);
    assert_eq!(
        split_chunks("aws-cloudformation/cfn-lint"),
        ["aws-", "cloudformation/cfn-", "lint"]
    );
    assert_eq!(split_chunks("a--b"), ["a", "--", "b"]);
    assert_eq!(split_chunks("--no-x"), ["--no-x"]);
    assert_eq!(split_chunks("--no-progressbar"), ["--no-", "progressbar"]);
    assert_eq!(
        split_chunks("x-y-z long-word"),
        ["x-y-z", " ", "long-", "word"]
    );
}

#[test]
fn short_help_truncates_like_click() {
    assert_eq!(
        make_default_short_help("Fetch logs. More.", 45),
        "Fetch logs."
    );
    assert_eq!(
        make_default_short_help("one two three four five", 12),
        "one two..."
    );
    assert_eq!(make_default_short_help("one two", 45), "one two");
}

#[test]
fn ansi_is_stripped_like_click() {
    assert_eq!(strip_ansi("\x1b[1m\x1b[4mUsage:\x1b[0m x"), "Usage: x");
}
