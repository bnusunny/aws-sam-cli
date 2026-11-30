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

#[test]
fn columns_parse_like_python_int() {
    assert_eq!(py_int("1_000"), Some(1000));
    assert_eq!(py_int(" 120\n"), Some(120));
    assert_eq!(py_int("+90"), Some(90));
    assert_eq!(py_int("-3"), Some(-3));
    for bad in ["", "_1", "1_", "1__0", "abc", "12a", "1 0", "+"] {
        assert_eq!(py_int(bad), None, "{bad:?}");
    }
}

/// rich 15 `Console.size` (`rich/console.py`), the console writing to stdout.
#[test]
fn rich_width_follows_rich() {
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    };
    // A dumb terminal wins over COLUMNS, but only when stdout is a terminal.
    let dumb = env(&[("TERM", "dumb"), ("COLUMNS", "150")]);
    assert_eq!(rich_width_with(&dumb, true, Some(200)), 80);
    assert_eq!(rich_width_with(&dumb, false, Some(200)), 150);
    let dumb = env(&[("TERM", "Unknown")]);
    assert_eq!(rich_width_with(&dumb, false, Some(200)), 200);
    assert_eq!(rich_width_with(&dumb, false, None), 80);
    assert_eq!(rich_width_with(&dumb, true, Some(200)), 80);
    // COLUMNS and LINES both set: COLUMNS, even on a dumb terminal.
    let both = env(&[("TERM", "dumb"), ("COLUMNS", "150"), ("LINES", "40")]);
    assert_eq!(rich_width_with(&both, true, None), 150);
    // TTY_COMPATIBLE / FORCE_COLOR decide `is_terminal`.
    let forced = env(&[("TERM", "dumb"), ("FORCE_COLOR", "1"), ("COLUMNS", "150")]);
    assert_eq!(rich_width_with(&forced, false, None), 80);
    let off = env(&[
        ("TERM", "dumb"),
        ("TTY_COMPATIBLE", "0"),
        ("FORCE_COLOR", "1"),
    ]);
    assert_eq!(rich_width_with(&off, true, Some(120)), 120);
    // COLUMNS=0 is taken as is; a 0-wide terminal falls back to 80.
    assert_eq!(
        rich_width_with(&env(&[("COLUMNS", "0")]), false, Some(200)),
        0
    );
    assert_eq!(rich_width_with(&env(&[]), false, Some(0)), 80);
    // Not all digits: ignored.
    assert_eq!(
        rich_width_with(&env(&[("COLUMNS", "1_000")]), false, None),
        80
    );
}

/// review-r12-help F5: a command added to `spec_data.rs` without re-running
/// `tools/dump_help.sh` would have no page.
#[test]
fn every_command_has_a_recorded_page() {
    let mut todo = vec![crate::spec::find(&[]).expect("root")];
    let mut seen = 0;
    while let Some(c) = todo.pop() {
        assert!(
            has_page(c.path),
            "no recorded help page for `sam {}`",
            c.path.join(" ")
        );
        seen += 1;
        for sub in c.subcommands {
            let mut path = c.path.to_vec();
            path.push(sub);
            todo.push(crate::spec::find(&path).expect("subcommand in table"));
        }
    }
    // root, 9 groups, 37 leaves (upstream 1.174.1).
    assert_eq!(seen, 47);
}

#[test]
fn rich_crops_lines_at_its_width() {
    assert_eq!(crop_lines("abc\nde", 2), "ab\nde");
    // `Console.render` yields nothing below width 1.
    assert_eq!(crop_lines("abc\nde", 0), "");
}
