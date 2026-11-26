//! Reviewer: the deepest templates a user can feed in (the YAML loader caps nesting at
//! 512) must expand or fail with an error, never overflow the stack. Run on a 2 MiB
//! thread (the default for spawned threads and test threads; the CLI main thread has 8).

use serde_json::Value;

use cfn_language_extensions::{expand_language_extensions, process_template, ResolutionMode};

fn yaml_nest(depth: usize, open: &str, close: &str, leaf: &str) -> String {
    format!("{}{}{}", open.repeat(depth), leaf, close.repeat(depth))
}

fn run(name: &str, open: &str, close: &str, leaf: &str) {
    // The deepest nesting the loader accepts for this shape.
    let mut depth = 600;
    let text = loop {
        let body = yaml_nest(depth, open, close, leaf);
        let text = format!(
        "Transform: AWS::LanguageExtensions\nParameters:\n  L: {{Type: CommaDelimitedList, Default: 'a,b'}}\nResources:\n  T:\n    Type: AWS::SNS::Topic\n    Properties:\n      V: {body}\n"
        );
        if sam_template::yaml::load_template(&text, sam_template::LoadMode::Cli).is_ok() {
            break text;
        }
        depth = depth * 9 / 10;
    };
    eprintln!("{name}: depth {depth}");
    let name = name.to_string();
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let Ok(Value::Object(t)) =
                sam_template::yaml::load_template(&text, sam_template::LoadMode::Cli)
            else {
                eprintln!("{name}: rejected by the loader");
                return;
            };
            for mode in [ResolutionMode::Partial, ResolutionMode::Full] {
                let r = process_template(&t, None, None, mode);
                eprintln!(
                    "{name} {mode:?}: {}",
                    r.as_ref()
                        .map(|_| "ok".into())
                        .unwrap_or_else(|e| e.to_string())
                );
            }
            let r = expand_language_extensions(&t, None, true);
            eprintln!(
                "{name} expand: {}",
                r.as_ref()
                    .map(|_| "ok".into())
                    .unwrap_or_else(|e| e.to_string())
            );
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn deepest_loadable_templates_do_not_overflow() {
    // Each shape at the deepest nesting the YAML loader accepts.
    run("select", "{Fn::Select: [0, [", "]]}", "x");
    run("length", "{Fn::Length: ", "}", "[1]");
    // Not here: nested Fn::Base64 / Fn::ToJsonString, whose *output* grows exponentially
    // with depth (4/3x and ~2x per level), in Python as in Rust; see review_timing.rs.
    run("if", "{Fn::If: [C, ", ", 1]}", "x");
    run("join", "{Fn::Join: ['', [", "]]}", "x");
    run("list", "[", "]", "x");
    run(
        "findinmap-default",
        "{Fn::FindInMap: [M, a, b, {DefaultValue: ",
        "}]}",
        "x",
    );
}
