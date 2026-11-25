//! M2: the clap tree matches upstream's click tree (checked-in 1.174.1 dump) option for
//! option. Regenerate the dump with `tools/dump_click.py` when moving to a new release.

use sam_cli::parity;
use serde_json::{json, Value};

fn upstream() -> Value {
    let text = include_str!("fixtures/click-tree-1.174.1.json");
    serde_json::from_str(text).unwrap()
}

#[test]
fn flag_parity_with_upstream_1_174_1() {
    let report = parity::compare(&parity::python_tree(&upstream()), &parity::rust_tree());
    assert_eq!(report.differences, Vec::<String>::new());
    assert_eq!(
        (
            report.leaves,
            report.commands_all_flags,
            report.commands_exact
        ),
        (37, 37, 37)
    );
    assert_eq!(
        (report.longs_total, report.longs_present, report.longs_exact),
        (518, 518, 518)
    );
    // Implemented commands with every flag (`commands::IMPLEMENTED`; r6 wave 1 ports six, r7 adds local generate-event).
    assert_eq!(report.commands_done, sam_cli::commands::IMPLEMENTED.len());
}

#[test]
fn harness_reports_a_missing_alias_and_a_changed_default() {
    let mut dump = upstream();
    for c in dump["commands"].as_array_mut().unwrap() {
        let path = c["path"].clone();
        for o in c["options"].as_array_mut().unwrap() {
            if path == json!(["deploy"]) && o["name"] == "stack_name" {
                o["long"].as_array_mut().unwrap().push(json!("--stack"));
            }
            if path == json!(["local", "start-api"]) && o["name"] == "port" {
                o["default"] = json!(4000);
            }
        }
    }
    let report = parity::compare(&parity::python_tree(&dump), &parity::rust_tree());
    assert_eq!(report.longs_total, 519);
    assert_eq!(report.longs_present, 518);
    assert_eq!(report.commands_all_flags, 36);
    let text = report.differences.join("\n");
    assert!(text.contains("`sam deploy` \"stack_name\" .long"), "{text}");
    assert!(text.contains("`sam deploy` `--stack`"), "{text}");
    assert!(
        text.contains("`sam local start-api` \"port\" .default: upstream 4000 vs sam-rs 3000"),
        "{text}"
    );
}

#[test]
fn harness_rejects_machine_specific_defaults() {
    // The checked-in dump and the shipped table are clean ...
    assert_eq!(
        parity::baked_defaults(&parity::python_tree(&upstream())),
        Vec::<String>::new()
    );
    // ... and the three kinds of baked-in default the r2 review found are each reported.
    let mut dump = upstream();
    for c in dump["commands"].as_array_mut().unwrap() {
        for o in c["options"].as_array_mut().unwrap() {
            match o["name"].as_str() {
                Some("layer_cache_basedir") => {
                    o["default"] = json!("/home/someone/.aws-sam/layers-pkg")
                }
                Some("output_file") => {
                    o["default"] =
                        json!("<_io.TextIOWrapper name='<stdout>' mode='w' encoding='utf-8'>")
                }
                Some("signing_profiles") => o["default"] = json!("{}"),
                _ => {}
            }
        }
    }
    let found = parity::baked_defaults(&parity::python_tree(&dump));
    assert!(
        found.iter().any(|d| d.contains("absolute home path")),
        "{found:?}"
    );
    assert!(
        found.iter().any(|d| d.contains("Python object repr")),
        "{found:?}"
    );
    assert!(
        found.iter().any(|d| d.contains("stringified Python value")),
        "{found:?}"
    );
}
