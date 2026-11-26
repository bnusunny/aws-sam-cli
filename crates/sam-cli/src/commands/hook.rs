//! `--hook-name` (`samcli/commands/_utils/custom_options/hook_name_option.py`,
//! `samcli/lib/hook/hook_wrapper.py`) for `sam build` and `sam local invoke / start-api /
//! start-lambda`: validate the hook options, run the Terraform prepare hook
//! (`sam_hook_terraform::prepare`) and point the command's template at the metadata file it
//! writes. Also the `--skip-prepare-infra` / `--terraform-plan-file` /
//! `--terraform-project-root-path` callbacks ("Missing option --hook-name").

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{common, CmdError, CmdResult};
use crate::params::{Invocation, Source};

/// `get_available_hook_packages_ids()`.
const HOOK_IDS: &[&str] = &["terraform"];

/// `DEFAULT_BUILT_TEMPLATE_PATH`.
const BUILT_TEMPLATE: &str = ".aws-sam/build/template.yaml";

/// `hook_name_click_option(force_prepare, invalid_coexist_options)` of one command.
struct HookOption {
    force_prepare: bool,
    invalid_coexist: &'static [&'static str],
}

fn hook_option(path: &[&str]) -> Option<HookOption> {
    Some(match path {
        ["build"] => HookOption {
            force_prepare: true,
            invalid_coexist: &[
                "t",
                "template-file",
                "template",
                "parameter-overrides",
                "build-in-source",
            ],
        },
        ["local", "invoke" | "start-api" | "start-lambda"] => HookOption {
            force_prepare: false,
            invalid_coexist: &["t", "template-file", "template", "parameter-overrides"],
        },
        _ => return None,
    })
}

fn given_on_cli(inv: &Invocation, name: &str) -> bool {
    inv.param(name)
        .is_some_and(|p| p.source == Source::CommandLine)
}

/// The value as given on the command line or in samconfig (`opts.get(.., default_map.get(..))`).
fn provided(inv: &Invocation, name: &str) -> bool {
    inv.param(name).is_some_and(|p| {
        matches!(p.source, Source::CommandLine | Source::ConfigFile)
            && match &p.value {
                Value::Null => false,
                Value::Bool(b) => *b,
                Value::String(s) => !s.is_empty(),
                _ => true,
            }
    })
}

/// The hook step of a command: `Ok(None)` leaves the invocation as it is, `Ok(Some(inv))`
/// is the invocation with `template_file` pointing at the prepared metadata file.
pub(crate) fn apply(inv: &Invocation) -> CmdResult<Option<Invocation>> {
    let Some(opt) = hook_option(inv.spec.path) else {
        return Ok(None);
    };
    let hook_name = inv.str("hook_name").filter(|h| !h.is_empty());
    // `HookNameOption.handle_parse_result` (the eager hidden option), then the per-option
    // callbacks once parsing reaches them; a prepare failure is raised after parsing
    // (`track_command` re-raises `ctx.exception`).
    let prepared = match hook_name {
        None => Ok(None),
        Some(name) => run_hook(inv, &opt, name)?,
    };
    for name in [
        "skip_prepare_infra",
        "terraform_plan_file",
        "terraform_project_root_path",
    ] {
        // shortcut: click checks `ctx.params["hook_name"]`, set only when `--hook-name` came
        // earlier on the command line; sam-rs accepts it in any position.
        if provided(inv, name) && hook_name.is_none() {
            return Err(CmdError::Usage("Missing option --hook-name".into()));
        }
    }
    prepared
}

/// A click `BadParameter` / `UsageError` raised from `handle_parse_result`: it carries no
/// context, so click prints only `Error: <message>` (no usage frame), exit 2.
fn bare_usage(msg: String) -> CmdError {
    eprintln!("Error: {msg}");
    CmdError::Exit(2)
}

/// Validation and the prepare call. The outer `Err` is a parse-time usage error; the inner
/// one is the prepare hook's own exception.
fn run_hook(
    inv: &Invocation,
    opt: &HookOption,
    name: &str,
) -> CmdResult<CmdResult<Option<Invocation>>> {
    if !HOOK_IDS.contains(&name) {
        let ids: Vec<String> = HOOK_IDS.iter().map(|h| format!("'{h}'")).collect();
        return Err(bare_usage(format!(
            "Invalid value: {name} is not a valid hook name.\nvalid package ids: [{}]",
            ids.join(", ")
        )));
    }
    // `_validate_coexist_options`: `"t"` and `"template"` are never option names, so only
    // the other spellings can trip it, as upstream.
    for o in opt.invalid_coexist {
        if given_on_cli(inv, &o.replace('-', "_")) {
            return Err(bare_usage(format!(
                "Invalid value: Parameters hook-name, and {} cannot be used together",
                opt.invalid_coexist.join(",")
            )));
        }
    }
    let is_build = inv.spec.path == ["build"];
    // `_validate_build_command_parameters`.
    // `opts` holds only what the command line gave.
    if is_build
        && given_on_cli(inv, "use_container")
        && inv.flag("use_container")
        && !given_on_cli(inv, "build_image")
    {
        return Err(bare_usage(
            "Missing required parameter --build-image.".into(),
        ));
    }
    if let (true, Some(root)) = (
        is_build && given_on_cli(inv, "terraform_project_root_path"),
        inv.str("terraform_project_root_path"),
    ) {
        let cwd = common::cwd().display().to_string();
        if Path::new(root).is_absolute() && !cwd.starts_with(root) {
            return Err(bare_usage(format!(
                "{root} is not a valid value for Terraform Project Root Path. It should be a parent of the current directory that contains the root module of the terraform project."
            )));
        }
    }
    Ok(prepare(inv, opt))
}

/// `HookNameOption._call_prepare_hook`.
fn prepare(inv: &Invocation, opt: &HookOption) -> CmdResult<Option<Invocation>> {
    if !opt.force_prepare && Path::new(BUILT_TEMPLATE).exists() {
        tracing::info!("Skipped prepare hook. Current application is already prepared.");
        return Ok(None);
    }
    tracing::info!("Running Prepare Hook to prepare the current application");
    let iac_project_path = common::cwd();
    let output_dir_path = iac_project_path.join(".aws-sam-iacs").join("iacs_metadata");
    std::fs::create_dir_all(&output_dir_path)?;
    // `IacHookWrapper.prepare`.
    tracing::info!("Executing prepare hook of hook \"terraform\"");
    let params = sam_hook_terraform::PrepareParams {
        iac_project_path,
        output_dir_path,
        debug: inv.flag("debug"),
        profile: inv.str("profile").map(str::to_owned),
        region: inv.str("region").map(str::to_owned),
        skip_prepare_infra: inv.flag("skip_prepare_infra"),
        plan_file: inv.str("terraform_plan_file").map(PathBuf::from),
        project_root_dir: inv.str("terraform_project_root_path").map(PathBuf::from),
        mount_symlinks: inv.flag("mount_symlinks"),
    };
    let metadata_file = sam_hook_terraform::prepare(&params)
        .map_err(|e| CmdError::Sam(sam_common::Error::User(e.to_string())))?;
    tracing::info!(
        "Prepare hook completed and metadata file generated at: {}",
        metadata_file.display()
    );
    let mut out = inv.clone();
    match out
        .params
        .iter_mut()
        .find(|p| p.spec.name == "template_file")
    {
        Some(p) => {
            p.value = Value::String(metadata_file.display().to_string());
            p.source = Source::CommandLine;
        }
        None => return Err(super::user("the command has no --template-file option")),
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_hooked_commands_have_the_option() {
        assert!(hook_option(&["build"]).is_some_and(|o| o.force_prepare));
        assert!(hook_option(&["local", "invoke"]).is_some_and(|o| !o.force_prepare));
        assert!(hook_option(&["deploy"]).is_none());
    }
}
