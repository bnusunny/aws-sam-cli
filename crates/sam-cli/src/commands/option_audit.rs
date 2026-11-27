//! Every upstream option of every implemented command is either read by the command's code
//! or refused by name (`REFUSED_MODES`): a silently ignored option is the worst M2 violation
//! (review r10 §1 #3).
//!
//! shortcut: "read" means the option's name appears as a string literal (`"stack_name"`) in
//! the sources the command reaches (listed by hand in [`SOURCES`]); a literal that is
//! written but never acted on still passes. Upgrade to recording every `Invocation::get`
//! per handler if an option slips through that way.

use super::{refused_modes, IMPLEMENTED};
use crate::spec;

/// Handled for every command before it runs (`lib.rs`, `params.rs`).
const SHARED: &[&str] = &[
    include_str!("../commands.rs"),
    include_str!("../lib.rs"),
    include_str!("../params.rs"),
    include_str!("common.rs"),
    include_str!("types.rs"),
];

const BUILD: &[&str] = &[
    include_str!("build.rs"),
    include_str!("build/container.rs"),
    include_str!("build/graph.rs"),
    include_str!("build_image.rs"),
];
const INVOKE: &[&str] = &[include_str!("local_invoke.rs")];
const PACKAGE: &[&str] = &[include_str!("package.rs"), include_str!("image_repos.rs")];
const DEPLOY: &[&str] = &[
    include_str!("deploy.rs"),
    include_str!("deploy/guided.rs"),
    include_str!("image_repos.rs"),
    include_str!("image_push.rs"),
];
const INIT: &[&str] = &[
    include_str!("init/mod.rs"),
    include_str!("init/interactive.rs"),
    include_str!("init/modifiers.rs"),
    include_str!("init/data.rs"),
    include_str!("../cookiecutter.rs"),
];
const REMOTE: &[&str] = &[
    include_str!("remote_invoke.rs"),
    include_str!("remote_durable.rs"),
    include_str!("remote_test_event.rs"),
];

/// The sources each command's handler reaches, besides [`SHARED`].
fn sources(path: &[&str]) -> Vec<&'static str> {
    let own: Vec<&'static str> = match path {
        ["validate"] => vec![include_str!("validate.rs")],
        ["build"] => BUILD.to_vec(),
        ["local", "invoke"] => INVOKE.to_vec(),
        ["local", "start-api"] => [INVOKE, &[include_str!("local_start_api.rs")]].concat(),
        ["local", "start-lambda"] => [INVOKE, &[include_str!("local_start_lambda.rs")]].concat(),
        ["package"] => PACKAGE.to_vec(),
        ["deploy"] => [DEPLOY, PACKAGE].concat(),
        ["delete"] => vec![include_str!("delete.rs")],
        ["local", "generate-event"] => vec![include_str!("local_generate_event.rs")],
        ["local", "callback", _] => vec![include_str!("local_callback.rs")],
        ["local", "execution", _] => vec![include_str!("local_execution.rs")],
        ["docs"] => vec![include_str!("docs.rs")],
        ["pipeline", "bootstrap"] => vec![include_str!("pipeline_bootstrap.rs")],
        ["pipeline", "init"] => vec![
            include_str!("pipeline_init.rs"),
            include_str!("pipeline_bootstrap.rs"),
            include_str!("../cookiecutter.rs"),
        ],
        ["init"] => INIT.to_vec(),
        ["sync"] => [&[include_str!("sync.rs")], BUILD, DEPLOY, PACKAGE].concat(),
        ["logs"] => vec![include_str!("logs.rs")],
        ["traces"] => vec![include_str!("traces.rs"), include_str!("logs.rs")],
        ["publish"] => vec![include_str!("publish.rs")],
        ["list", _] => vec![include_str!("list.rs"), include_str!("validate.rs")],
        ["remote", ..] => REMOTE.to_vec(),
        other => panic!("no sources listed for implemented command {other:?}"),
    };
    own.into_iter().chain(SHARED.iter().copied()).collect()
}

/// Options with no reader that are not a silent divergence, and why. A stale entry (the
/// option is read now) fails.
fn no_reader(path: &[&str], name: &str) -> Option<&'static str> {
    match (path, name) {
        (["local", "invoke"], "no_event") => {
            Some("upstream no-op: do_cli takes it and never uses it (no --event sends {})")
        }
        // Upstream's beta gates (`ExperimentalFlag`): build/package performance, the Node.js
        // monorepo build and the Terraform hook. No other command reads them.
        (["build" | "package" | "deploy" | "sync"], "beta_features") => None,
        (_, "beta_features") => Some("no ExperimentalFlag gate in this command upstream"),
        _ => None,
    }
}

/// Unread options another item owns, each with that item: the owner deletes the line when it
/// reads or refuses the option. Not a pass: the item's command is not strict until it does.
const PENDING: &[(&[&str], &str, &str)] = &[
    (
        &["build"],
        "terraform_project_root_path",
        "r10 W4 (Terraform hook)",
    ),
    (
        &["build"],
        "skip_prepare_infra",
        "r10 W4 (upstream: Missing option --hook-name)",
    ),
    (
        &["build"],
        "parallel",
        "follow-up: build scheduling is sequential",
    ),
    (
        &["build"],
        "beta_features",
        "follow-up: ExperimentalFlag build modes",
    ),
    (
        &["package"],
        "beta_features",
        "follow-up: ExperimentalFlag.PackagePerformance",
    ),
    (
        &["deploy"],
        "beta_features",
        "follow-up: ExperimentalFlag.PackagePerformance",
    ),
    (
        &["sync"],
        "beta_features",
        "follow-up: ExperimentalFlag build/package modes",
    ),
    (&["sync"], "resource", "r10 W6 (code sync flows)"),
    (&["sync"], "watch_exclude", "r10 W6 (--watch)"),
];

#[test]
fn every_option_is_read_or_refused() {
    let mut missing = Vec::new();
    for path in IMPLEMENTED {
        let cmd = spec::find(path).expect("implemented command has a spec");
        let src = sources(path);
        let refused = refused_modes(path).join("\n");
        for o in cmd.options {
            let lit = format!("\"{}\"", o.name);
            let read = src.iter().any(|s| s.contains(&lit));
            let named = o.long.iter().any(|l| {
                refused
                    .split(|c: char| c.is_whitespace() || c == '/' || c == '(' || c == ',')
                    .any(|w| w == *l)
            });
            let known = no_reader(path, o.name).is_some()
                || PENDING.iter().any(|(p, n, _)| p == path && *n == o.name);
            if read && known {
                missing.push(format!(
                    "{}: {} is read now; drop its no_reader / PENDING entry",
                    path.join(" "),
                    o.name
                ));
            } else if !read && !named && !known {
                missing.push(format!("{}: {}", path.join(" "), o.long[0]));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "options neither read nor in REFUSED_MODES:\n{}",
        missing.join("\n")
    );
}
