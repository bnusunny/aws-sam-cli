//! `sam remote test-event delete|get|list|put` (r7, upstream
//! `samcli/commands/remote/test_event`) over `sam_deploy::remote::test_event`.

use std::io::{Read, Write};

use sam_deploy::remote::invoke::Out;
use sam_deploy::remote::test_event::{self, SharedTestEvents};

use super::remote_invoke::{emit, io_reason, remote, require_target, resolve, resource_id};
use super::{common, user, CmdError, CmdResult};
use crate::params::Invocation;

/// `not_empty_callback` on `--name`.
fn event_name(inv: &Invocation) -> CmdResult<String> {
    match inv.str("name").filter(|s| !s.is_empty()) {
        Some(n) => Ok(n.to_owned()),
        None => Err(CmdError::Usage(
            "Value for option 'name' can't be empty.".into(),
        )),
    }
}

pub async fn run(inv: &Invocation) -> CmdResult {
    let sub = inv.spec.path.last().copied().unwrap_or("");
    // Parse-time option checks (callbacks and `click.File`) come before the target check.
    let name = match sub {
        "list" => String::new(),
        _ => event_name(inv)?,
    };
    let contents = if sub == "put" {
        let Some(file) = inv.str("file").filter(|s| !s.is_empty()) else {
            return Err(CmdError::Usage(
                "The option '--file' is required (You can provide '-' to read from stdin)".into(),
            ));
        };
        Some((file.to_owned(), read_file(inv, file)?))
    } else {
        None
    };
    let stack = inv
        .str("stack_name")
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let resource = resource_id(inv);
    require_target(stack.as_deref(), resource.as_deref())?;

    let r = remote(inv, common::NO_REGION).await?;
    let function = resolve(&r, stack.as_deref(), resource.as_deref()).await?;
    let events = SharedTestEvents { remote: &r };
    match sub {
        "list" => {
            emit(Out::Debug(format!(
                "Listing remote events for resource: {function:?}"
            )));
            let names = events
                .list_events(&function, &mut emit)
                .await
                .map_err(|e| user(e.0))?;
            sam_common::console::stdout_write(&format!("{names}\n"));
        }
        "get" => {
            emit(Out::Debug(format!(
                "Getting remote event '{name}' for resource: {function:?}"
            )));
            let (json, _) = events
                .get_event(&name, &function)
                .await
                .map_err(|e| user(e.0))?;
            match inv.str("output_file").unwrap_or("-") {
                "-" => {
                    sam_common::console::stdout_write(&format!("{json}\n"));
                }
                path => {
                    std::fs::write(path, json.as_bytes()).map_err(|e| {
                        common::bad_parameter(
                            inv,
                            "output_file",
                            &format!("'{path}': {}", io_reason(&e)),
                        )
                    })?;
                    sam_common::console::stdout_write(&format!(
                        "Remote test event saved in '{path}'\n"
                    ));
                }
            }
        }
        "delete" => {
            emit(Out::Debug(format!(
                "Deleting remote event '{name}' from resource: {function:?}"
            )));
            events
                .delete_event(&name, &function)
                .await
                .map_err(|e| user(e.0))?;
            sam_common::console::stdout_write(&format!(
                "Delete remote event '{name}' completed successfully\n"
            ));
        }
        _ => {
            let (file, text) = contents.unwrap_or_default();
            // Upstream's `file == sys.stdin` check never holds (click wraps stdin), so it
            // logs nothing for `--file -`.
            if text.trim().is_empty() {
                return Err(user("Event can't be empty"));
            }
            let data = parse_event(&text)
                .map_err(|ex| user(format!("File {file} doesn't contain a valid JSON:\n {ex}")))?;
            let event_data = test_event::dumps(&data);
            emit(Out::Debug(format!(
                "Creating remote event {name} from resource: {function:?}"
            )));
            events
                .create_event(
                    &name,
                    &function,
                    &event_data,
                    inv.str("invocation_type"),
                    inv.flag("force"),
                    &mut emit,
                )
                .await
                .map_err(|e| user(e.0))?;
            sam_common::console::stdout_write(&format!(
                "Put remote event '{name}' completed successfully\n"
            ));
        }
    }
    let _ = std::io::stdout().flush();
    Ok(())
}

/// `click.File("r")`: `-` is stdin.
fn read_file(inv: &Invocation, file: &str) -> CmdResult<String> {
    if file == "-" {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        return Ok(s);
    }
    std::fs::read_to_string(file)
        .map_err(|e| common::bad_parameter(inv, "file", &format!("'{file}': {}", io_reason(&e))))
}

/// `samcli.yamlhelper.yaml_parse`: JSON first, then YAML.
fn parse_event(text: &str) -> Result<serde_json::Value, String> {
    // Integers beyond 64 bits stay exact through `test_event::dumps` (Python's `int`).
    if let Ok(v) = test_event::loads_exact(text) {
        return Ok(v);
    }
    // `NaN`, `Infinity`, `1e400`: still JSON to Python, so the YAML check never sees them.
    if let Ok(v) = sam_template::pyjson::loads(text) {
        return Ok(v);
    }
    // shortcut: PyYAML's error text (`while parsing a flow sequence ...`) is not
    // reproduced; the message after "valid JSON:" differs for malformed YAML.
    sam_template::yaml::load(text, sam_template::LoadMode::Cli).map_err(|e| e.to_string())
}
