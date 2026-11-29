//! How a command line is split into option values, checked against click's parser
//! (`click/parser.py` 8.1 + upstream `OptionNargs`). Expected values are what Python sam
//! 1.174.1 puts in its parser `opts` for the same argv.

use std::ffi::OsString;

use sam_cli::params::{self, Invocation, ResolveOptions, Source};
use sam_cli::Parsed;
use serde_json::{json, Value};

fn resolve(argv: &[&str]) -> Result<Invocation, String> {
    let argv: Vec<OsString> = std::iter::once("sam")
        .chain(argv.iter().copied())
        .map(OsString::from)
        .collect();
    let (parsed, _) = sam_cli::parse(argv).map_err(|e| e.to_string())?;
    let Parsed::Leaf {
        spec,
        command,
        matches,
    } = parsed
    else {
        panic!("not a leaf")
    };
    let opts = ResolveOptions {
        use_config: false,
        check_required: false,
        ..ResolveOptions::default()
    };
    params::resolve(&command, spec, &matches, &opts).map_err(|e| format!("{e:?}"))
}

fn ok(argv: &[&str]) -> Invocation {
    resolve(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"))
}

#[test]
fn greedy_option_takes_tokens_up_to_the_next_option() {
    let inv = ok(&["build", "--parameter-overrides", "A=1", "B=2", "--cached"]);
    assert_eq!(inv.get("parameter_overrides"), &json!(["A=1", "B=2"]));
    assert_eq!(
        inv.param("parameter_overrides").unwrap().source,
        Source::CommandLine
    );
    assert!(inv.flag("cached"));
    // B=2 is not the RESOURCE_LOGICAL_ID positional.
    assert_eq!(inv.arguments["resource_logical_id"], Value::Null);
}

#[test]
fn deploy_with_two_greedy_options_parses() {
    let inv = ok(&[
        "deploy",
        "--stack-name",
        "s",
        "--parameter-overrides",
        "A=1",
        "B=2",
        "--capabilities",
        "CAPABILITY_IAM",
        "CAPABILITY_NAMED_IAM",
    ]);
    assert_eq!(inv.get("parameter_overrides"), &json!(["A=1", "B=2"]));
    assert_eq!(
        inv.get("capabilities"),
        &json!(["CAPABILITY_IAM", "CAPABILITY_NAMED_IAM"])
    );
    assert_eq!(inv.str("stack_name"), Some("s"));
}

#[test]
fn greedy_option_edge_cases_follow_click() {
    // `--x=v` keeps collecting after the attached value.
    let inv = ok(&["build", "--parameter-overrides=A=1", "B=2"]);
    assert_eq!(inv.get("parameter_overrides"), &json!(["A=1", "B=2"]));
    // The first value is taken unconditionally, even when it starts with `-`.
    let inv = ok(&["build", "--parameter-overrides", "-x", "B=2"]);
    assert_eq!(inv.get("parameter_overrides"), &json!(["-x", "B=2"]));
    // A trailing positional is swallowed too (click: there is no way to tell them apart).
    let inv = ok(&["build", "--parameter-overrides", "A=1", "Fn"]);
    assert_eq!(inv.get("parameter_overrides"), &json!(["A=1", "Fn"]));
    assert_eq!(inv.arguments["resource_logical_id"], Value::Null);
    // ... unless the positional comes first.
    let inv = ok(&["build", "Fn", "--parameter-overrides", "A=1"]);
    assert_eq!(inv.arguments["resource_logical_id"], json!("Fn"));
    // `--` and `-` stop collection (they start with `-`).
    let inv = ok(&["build", "--parameter-overrides", "A=1", "--", "Fn"]);
    assert_eq!(inv.get("parameter_overrides"), &json!(["A=1"]));
    assert_eq!(inv.arguments["resource_logical_id"], json!("Fn"));
    // Repeating a non-multiple greedy option: the last occurrence wins as a whole.
    let inv = ok(&[
        "build",
        "--parameter-overrides",
        "A=1",
        "B=2",
        "--parameter-overrides",
        "C=3",
    ]);
    assert_eq!(inv.get("parameter_overrides"), &json!(["C=3"]));
}

#[test]
fn unset_greedy_dict_default_is_an_empty_map() {
    let inv = ok(&["build"]);
    assert_eq!(inv.get("parameter_overrides"), &json!({}));
    let inv = ok(&["deploy"]);
    assert_eq!(inv.get("signing_profiles"), &json!({}));
}

#[test]
fn output_file_default_is_stdout_not_a_python_repr() {
    let inv = ok(&["remote", "test-event", "get", "fn"]);
    assert_eq!(inv.get("output_file"), &json!("-"));
}

#[test]
fn value_of_an_option_is_never_rewritten() {
    // `-ef` is build's `--container-env-var-file` short, but here it is --docker-network's value.
    let inv = ok(&["build", "--docker-network", "-ef"]);
    assert_eq!(inv.str("docker_network"), Some("-ef"));
    assert_eq!(inv.get("container_env_var_file"), &Value::Null);
    // `--x=v` values containing `=` stay intact.
    let inv = ok(&["build", "--docker-network=a=b"]);
    assert_eq!(inv.str("docker_network"), Some("a=b"));
    // Multi-char shorts still work in option position.
    let inv = ok(&["build", "-u", "-ef", "f.json"]);
    assert_eq!(inv.str("container_env_var_file"), Some("f.json"));
}

#[test]
fn unset_multiple_option_is_an_empty_list() {
    // click gives `()` for an unset `multiple=True` option.
    let inv = ok(&["local", "invoke"]);
    assert_eq!(inv.get("debug_port"), &json!([]));
    assert_eq!(inv.get("container_dns"), &json!([]));
}

#[test]
fn container_options_need_use_container_on_the_command_line() {
    let err = |argv: &[&str]| match resolve(argv) {
        Err(e) => e,
        Ok(_) => panic!("{argv:?} accepted"),
    };
    assert!(err(&["build", "--mount-with", "write"])
        .contains("need the --use-container flag in order to use --mount-with flag."));
    assert!(err(&["build", "-ef", "f.json"]).contains("--container-env-var-file flag."));
    assert!(ok(&["build", "-ef", "f.json", "-u"]).flag("use_container"));
}

#[test]
fn click_mutex_checks_follow_command_line_order() {
    let err = |argv: &[&str]| resolve(argv).err().unwrap_or_default();
    assert!(
        err(&["deploy", "--disable-rollback", "--on-failure", "DELETE"])
            .contains("both the --disable-rollback and --on-failure parameters")
    );
    assert!(
        err(&["deploy", "--on-failure", "DELETE", "--no-disable-rollback"])
            .contains("both the --on-failure and --disable-rollback parameters")
    );
    assert!(
        err(&["local", "start-api", "--ssl-cert-file", "a"]).contains("with --ssl-cert-file set.")
    );
    ok(&[
        "local",
        "start-api",
        "--ssl-cert-file",
        "a",
        "--ssl-key-file",
        "b",
    ]);
}

/// What `sam_cli::parse` makes of `argv`: the help page's path, `version` / `info`, or the
/// clap error kind (review-r12-help F1).
fn eager(argv: &[&str]) -> String {
    let argv: Vec<OsString> = std::iter::once("sam")
        .chain(argv.iter().copied())
        .map(OsString::from)
        .collect();
    match sam_cli::parse(argv) {
        Ok((Parsed::Help(n), _)) => format!("help {}", n.path.join(" ")),
        Ok((Parsed::Version, _)) => "version".into(),
        Ok((Parsed::Info, _)) => "info".into(),
        Ok(_) => "run".into(),
        Err(e) => format!("error {:?}", e.kind()),
    }
}

#[test]
fn help_wins_over_bad_values_and_extra_arguments_as_in_click() {
    // click: eager help runs before value conversion and the extra-arguments check.
    assert_eq!(
        eager(&["init", "--help", "--runtime", "bogus"]),
        "help init"
    );
    assert_eq!(
        eager(&["init", "--runtime", "bogus", "--help"]),
        "help init"
    );
    assert_eq!(
        eager(&["local", "invoke", "--help", "a", "b"]),
        "help local invoke"
    );
    assert_eq!(
        eager(&["local", "invoke", "a", "b", "--help"]),
        "help local invoke"
    );
    assert_eq!(
        eager(&["local", "invoke", "a", "b", "-h"]),
        "help local invoke"
    );
    // The first help level wins (click's parent group prints before parsing the child).
    assert_eq!(
        eager(&["local", "--help", "invoke", "a", "b"]),
        "help local"
    );
    // Errors click raises while parsing still fail.
    assert_eq!(
        eager(&["build", "--help", "--no-such-option"]),
        "error UnknownArgument"
    );
    assert_eq!(
        eager(&["init", "--help", "--runtime"]),
        "error InvalidValue"
    );
    assert_eq!(
        eager(&["build", "--help", "--cached=x"]),
        "error TooManyValues"
    );
    // `--help` given as an option's value is that value, not help.
    assert_eq!(
        eager(&["init", "--runtime", "--help"]),
        "error InvalidValue"
    );
    assert_eq!(eager(&["init", "--runtime", "bogus"]), "error InvalidValue");
    assert_eq!(
        eager(&["local", "invoke", "a", "b"]),
        "error UnknownArgument"
    );
    // After `--`, `--help` is an argument.
    assert_eq!(
        eager(&["local", "invoke", "a", "--", "--help"]),
        "error UnknownArgument"
    );
}
