//! `sam init` (upstream `samcli/commands/init/{command,init_templates,init_generator}.py`,
//! `samcli/lib/init/{__init__,arbitrary_project,default_samconfig}.py`) over the
//! cookiecutter port in [`crate::cookiecutter`].
//!
//! The non-interactive flow is ported: `--location` (dir, zip, git), `--app-template` from the
//! pinned `aws-sam-cli-app-templates` clone (Zip and Image), `--extra-context`, `--output json`
//! and the default samconfig; the interactive flow is in `interactive`; the template toggles
//! (`--tracing`, `--application-insights`, `--structured-logging`) are in [`modifiers`] over the
//! ruamel.yaml emulation in [`ruamel`]. The EventBridge schema template, and toggles on a
//! template outside the emulated YAML subset, are refused loudly (see `commands::REFUSED_MODES`).

mod bundled;
mod data;
mod interactive;
pub mod modifiers;
pub mod ruamel;
mod schemas;

use std::path::{Path, PathBuf};
use std::process::Command;

use sam_common::samconfig::SamConfig;
use sam_template::pyjson;
use serde_json::{json, Map, Value};

use super::{user, CmdError, CmdResult};
use crate::cookiecutter::{self, CcError};
use crate::params::{Invocation, Source};

const APP_TEMPLATES_REPO_URL: &str = "https://github.com/aws/aws-sam-cli-app-templates";
const APP_TEMPLATES_REPO_NAME: &str = "aws-sam-cli-app-templates";
const MANIFEST_FILE_NAME: &str = "manifest-v2.json";

const PARAM_COMBINATIONS: &[&[&str]] = &[
    &["--name", "--location"],
    &["--name", "--package-type", "--base-image"],
    &[
        "--name",
        "--runtime",
        "--dependency-manager",
        "--app-template",
    ],
];

pub(crate) const BAD_LOCATION_ERROR_MSG: &str = "Please verify your location. The following types of location are supported:\n\n* Github: gh:user/repo (or) https://github.com/user/repo (or) git@github.com:user/repo.git\n          For Git repositories, you must use location of the root of the repository.\n\n* Mercurial: hg+ssh://hg@bitbucket.org/repo\n\n* Http(s): https://example.com/code.zip\n\n* Local Path: /path/to/code.zip";

const INIT_INTERACTIVE_OPTION_GUIDE: &str = "\nYou can preselect a particular runtime or package type when using the `sam init` experience.\nCall `sam init --help` to learn more.\n";

/// upstream's two-line comment as tomlkit writes it (`\n` becomes `\n# `).
const MORE_INFO_COMMENT: &str = "More information about the configuration file can be found here:\n# # https://docs.aws.amazon.com/serverless-application-model/latest/developerguide/serverless-sam-cli-config.html";

/// `GlobalConfig().config_dir`: `__SAM_CLI_APP_DIR`, else click's posix app dir `~/.aws-sam`.
pub fn shared_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("__SAM_CLI_APP_DIR") {
        return PathBuf::from(d);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    home.join(".aws-sam")
}

fn format_param_combinations() -> String {
    PARAM_COMBINATIONS
        .iter()
        .map(|c| format!("\t{}", c.join(", ")))
        .collect::<Vec<_>>()
        .join(", or\n")
        + "\n"
}

/// `UserException` with a `wrapped_from` (for `--output json` failure documents).
#[derive(Debug)]
struct Failure {
    kind: &'static str,
    message: String,
}

impl Failure {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Failure {
            kind,
            message: message.into(),
        }
    }
}

pub async fn run(inv: &Invocation) -> CmdResult {
    let s = |k: &str| inv.str(k).filter(|v| !v.is_empty()).map(str::to_owned);
    let no_interactive = inv.flag("no_interactive");
    let location = s("location");
    let pt_explicit = inv
        .param("package_type")
        .is_some_and(|p| p.source != Source::Default && !p.value.is_null());
    let package_type = s("package_type").unwrap_or_else(|| "Zip".into());
    let mut runtime = s("runtime");
    let architecture = s("architecture");
    let base_image = s("base_image");
    let dependency_manager = s("dependency_manager");
    let output_dir = s("output_dir");
    let name = s("name");
    let mut app_template = s("app_template");
    let mut no_input = inv.flag("no_input");
    // Not `s`: an empty --extra-context is given (and invalid JSON), not absent.
    let extra_context = inv.str("extra_context").map(str::to_owned);
    let json_out = inv.str("output") == Some("json");

    // non_interactive_validation
    if no_interactive {
        let java_base_image = base_image.as_deref().is_some_and(|b| b.contains("java"));
        if location.is_none()
            && (package_type == "Zip" || java_base_image)
            && dependency_manager.is_none()
        {
            return Err(CmdError::Usage(
                "Missing parameter --dependency-manager".into(),
            ));
        }
    }

    let zip_bool = name.is_some()
        && runtime.is_some()
        && dependency_manager.is_some()
        && app_template.is_some();
    let image_bool = name.is_some() && pt_explicit && base_image.is_some();
    if !(location.is_some() || zip_bool || image_bool) {
        if json_out {
            return Err(CmdError::Usage(format!(
                "--output json cannot be used with the interactive flow, which prompts for values that cannot be answered when the output is being consumed by another program. Provide one of the following parameter combinations instead:\n{}",
                format_param_combinations()
            )));
        }
        if !(pt_explicit
            || runtime.is_some()
            || dependency_manager.is_some()
            || base_image.is_some()
            || architecture.is_some())
        {
            println!("{INIT_INTERACTIVE_OPTION_GUIDE}");
        }
        let toggle = |k: &str| inv.get(k).as_bool();
        return interactive::run(interactive::Inputs {
            pt_explicit,
            package_type,
            runtime,
            architecture,
            base_image,
            dependency_manager,
            output_dir: output_dir.unwrap_or_else(|| ".".into()),
            name,
            app_template,
            no_input,
            tracing: toggle("tracing"),
            application_insights: toggle("application_insights"),
            structured_logging: toggle("structured_logging"),
        });
    }

    let result = (|| -> Result<Option<PathBuf>, Failure> {
        let mut templates = InitTemplates::default();
        if package_type == "Image" && image_bool {
            let image = base_image.as_deref().unwrap_or_default();
            runtime = runtime_from_image(image);
            let Some(rt) = runtime.clone() else {
                return Err(Failure::new(
                    "LambdaImagesTemplateException",
                    "Unable to infer the runtime from the base image name",
                ));
            };
            let options = templates.init_options(
                &package_type,
                &rt,
                Some(image),
                dependency_manager.as_deref(),
            )?;
            if app_template.is_none() {
                match options.len() {
                    1 => {
                        app_template = options[0]["appTemplate"].as_str().map(str::to_owned)
                    }
                    n if n > 1 => {
                        return Err(Failure::new(
                            "LambdaImagesTemplateException",
                            "Multiple lambda image application templates found. Please specify one using the --app-template parameter.",
                        ))
                    }
                    _ => {}
                }
            }
        }
        let mut location = location.clone();
        if let (Some(t), None) = (&app_template, &location) {
            location = Some(templates.location_from_app_template(
                &package_type,
                runtime.as_deref().unwrap_or_default(),
                base_image.as_deref(),
                dependency_manager.as_deref(),
                t,
            )?);
            no_input = true;
        }
        let extra = cookiecutter_context(
            name.as_deref(),
            runtime.as_deref(),
            architecture.as_deref(),
            extra_context.as_deref(),
        )?;
        if json_out {
            no_input = true;
        }
        generate_project(GenerateArgs {
            location: location.as_deref(),
            package_type: &package_type,
            runtime: runtime.as_deref(),
            dependency_manager: dependency_manager.as_deref(),
            output_dir: output_dir.as_deref().unwrap_or("."),
            name: name.as_deref(),
            no_input,
            extra_context: extra,
            tracing: inv.get("tracing").as_bool() == Some(true),
            application_insights: inv.get("application_insights").as_bool() == Some(true),
            structured_logging: inv.get("structured_logging").as_bool() == Some(true),
        })
    })();

    match result {
        Ok(dir) => {
            if json_out {
                let project = dir.map(|d| std::path::absolute(d).unwrap_or_default());
                let template_file = project.as_ref().and_then(|p| {
                    data::SAM_TEMPLATE_FILE_NAMES
                        .iter()
                        .map(|n| p.join(n))
                        .find(|c| c.is_file())
                        .map(|c| c.display().to_string())
                });
                let doc = json!({
                    "type": "result",
                    "status": "success",
                    "project_directory": project.map(|p| p.display().to_string()),
                    "template_file": template_file,
                    "runtime": runtime,
                    "package_type": runtime.as_ref().map(|_| package_type.clone()),
                    "dependency_manager": dependency_manager,
                    "app_template": app_template,
                    "architectures": runtime.as_ref().map(|_| vec![architecture.clone().unwrap_or_else(|| "x86_64".into())]),
                });
                println!("{}", pyjson::dumps(&doc, &pyjson::DumpOptions::default()));
            }
            Ok(())
        }
        Err(f) => {
            if f.kind == "UsageError" {
                return Err(CmdError::Usage(f.message));
            }
            if json_out {
                let doc = json!({
                    "type": "result",
                    "status": "failure",
                    "error": {"type": f.kind, "message": f.message, "resources": null},
                });
                println!("{}", pyjson::dumps(&doc, &pyjson::DumpOptions::default()));
            }
            Err(user(f.message))
        }
    }
}

/// `_get_runtime_from_image`: `amazon/{runtime}-base` or `amazon/{runtime}-{base}-base`.
fn runtime_from_image(image: &str) -> Option<String> {
    let re = regex::Regex::new(r"^amazon/([a-z0-9.]*)-?([a-z0-9.]*)-base$").expect("static regex");
    let c = re.captures(image)?;
    let (rt, base) = (&c[1], &c[2]);
    Some(if base.is_empty() {
        rt.to_owned()
    } else {
        format!("{rt} ({base})")
    })
}

/// `_get_cookiecutter_template_context`.
fn cookiecutter_context(
    name: Option<&str>,
    runtime: Option<&str>,
    architecture: Option<&str>,
    extra_context: Option<&str>,
) -> Result<Map<String, Value>, Failure> {
    let mut out: Map<String, Value> = match extra_context {
        Some(text) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(m)) => m,
            // Valid JSON that is not an object: upstream's `{**extra_context_dict, ...}` raises
            // TypeError (exit 1, with a traceback); sam-rs exits 1 with one clean error line.
            Ok(other) => {
                let got = match other {
                    Value::Array(_) => "an array",
                    Value::String(_) => "a string",
                    Value::Null => "null",
                    Value::Bool(_) => "a boolean",
                    _ => "a number",
                };
                return Err(Failure::new(
                    "TypeError",
                    format!(
                        "The value of the --extra-context parameter must be a JSON object (mapping), got {got}."
                    ),
                ));
            }
            Err(_) => {
                return Err(Failure::new(
                    "UsageError",
                    "Parse error reading the --extra-context parameter. The value of this parameter must be valid JSON.",
                ))
            }
        },
        None => Map::new(),
    };
    if let Some(r) = runtime {
        out.insert("runtime".into(), json!(r));
    }
    if let Some(n) = name {
        out.insert("project_name".into(), json!(n));
    }
    out.insert(
        "architectures".into(),
        json!({"value": [architecture.unwrap_or("x86_64")]}),
    );
    Ok(out)
}

/// `InitTemplates`: the pinned app-templates clone in the shared dir and its manifest.
#[derive(Default)]
struct InitTemplates {
    local_path: Option<PathBuf>,
    clone_attempted: bool,
}

impl InitTemplates {
    fn clone_templates_repo(&mut self) -> Result<(), Failure> {
        if self.clone_attempted {
            return Ok(());
        }
        let shared = shared_dir();
        let cache = shared.join(APP_TEMPLATES_REPO_NAME);
        // _check_upsert_templates
        let head = Command::new("git")
            .args(["rev-parse", "--verify", "HEAD"])
            .current_dir(&cache)
            .output();
        if let Ok(o) = &head {
            if o.status.success() {
                self.local_path = Some(cache.clone());
                if String::from_utf8_lossy(&o.stdout).trim() == data::APP_TEMPLATE_REPO_COMMIT {
                    return Ok(());
                }
            }
        }
        self.clone_attempted = true;
        match git_clone(
            &shared,
            APP_TEMPLATES_REPO_NAME,
            data::APP_TEMPLATE_REPO_COMMIT,
        ) {
            Ok(p) => self.local_path = Some(p),
            Err(CloneError::Unstable(m)) => {
                return Err(Failure::new("AppTemplateUpdateException", m))
            }
            Err(CloneError::Failed) => {
                // Clone error: use an old clone from a previous run.
                if cache.exists() {
                    self.local_path = Some(cache);
                }
            }
        }
        Ok(())
    }

    fn init_options(
        &mut self,
        package_type: &str,
        runtime: &str,
        base_image: Option<&str>,
        dependency_manager: Option<&str>,
    ) -> Result<Vec<Value>, Failure> {
        self.clone_templates_repo()?;
        let Some(local) = self.local_path.clone() else {
            return bundle_options(package_type, runtime, dependency_manager);
        };
        let manifest = local.join(MANIFEST_FILE_NAME);
        let body = std::fs::read_to_string(&manifest)
            .map_err(|e| Failure::new("FileNotFoundError", e.to_string()))?;
        let manifest: Value = serde_json::from_str(&body)
            .map_err(|e| Failure::new("JSONDecodeError", e.to_string()))?;
        let templates = match base_image {
            Some(b) => manifest.get(b),
            None => manifest.get(runtime),
        };
        let Some(templates) = templates.and_then(Value::as_array) else {
            return bundle_options(package_type, runtime, dependency_manager);
        };
        Ok(templates
            .iter()
            .filter(|t| {
                dependency_manager.is_none_or(|d| t["dependencyManager"].as_str() == Some(d))
            })
            .cloned()
            .collect())
    }

    fn location_from_app_template(
        &mut self,
        package_type: &str,
        runtime: &str,
        base_image: Option<&str>,
        dependency_manager: Option<&str>,
        app_template: &str,
    ) -> Result<String, Failure> {
        let options = self.init_options(package_type, runtime, base_image, dependency_manager)?;
        let Some(t) = options
            .iter()
            .find(|o| o["appTemplate"].as_str() == Some(app_template))
        else {
            return Err(Failure::new(
                "InvalidInitTemplateError",
                format!(
                    "Can't find application template {app_template} - check valid values in interactive init."
                ),
            ));
        };
        if let Some(l) = t["init_location"].as_str() {
            return Ok(l.to_owned());
        }
        if let (Some(d), Some(local)) = (t["directory"].as_str(), &self.local_path) {
            return Ok(normpath(&local.join(d)).display().to_string());
        }
        Err(Failure::new(
            "InvalidInitTemplateError",
            "Invalid template. This should not be possible, please raise an issue.",
        ))
    }
}

/// `_init_options_from_bundle`: SAM CLI's bundled templates ([`bundled`]), used when the
/// app-templates repo is unavailable or the manifest lacks the runtime.
fn bundle_options(
    package_type: &str,
    runtime: &str,
    dependency_manager: Option<&str>,
) -> Result<Vec<Value>, Failure> {
    for (runtimes, dm, dir) in data::RUNTIME_DEP_TEMPLATE_MAPPING {
        if (runtimes.contains(&runtime) || runtimes.iter().any(|r| r.starts_with(runtime)))
            && dependency_manager.is_none_or(|d| d == *dm)
        {
            let (app_template, location) = if package_type == "Image" {
                // get_local_lambda_images_location: `image_templates/<runtime>/<dir>-lambda-image`,
                // which aws-sam-cli does not ship (so cookiecutter finds no template there).
                let name = if dir.ends_with("-lambda-image") {
                    (*dir).to_owned()
                } else {
                    format!("{dir}-lambda-image")
                };
                (
                    "hello-world-lambda-image",
                    bundled::location(&format!("image_templates/{runtime}/{name}")),
                )
            } else {
                ("hello-world", bundled::location(dir))
            };
            return Ok(vec![json!({
                "runtimes": runtimes,
                "dependency_manager": dm,
                "init_location": location,
                "appTemplate": app_template,
            })]);
        }
    }
    Err(Failure::new(
        "InvalidInitTemplateError",
        format!(
            "Lambda Runtime {runtime} and dependency manager {} does not have an available initialization template.",
            dependency_manager.unwrap_or("None")
        ),
    ))
}

enum CloneError {
    Failed,
    Unstable(String),
}

/// `GitRepo.clone(clone_dir, clone_name, replace_existing=True, commit)`.
fn git_clone(clone_dir: &Path, clone_name: &str, commit: &str) -> Result<PathBuf, CloneError> {
    let _ = std::fs::create_dir_all(clone_dir);
    eprintln!("\nCloning from {APP_TEMPLATES_REPO_URL} (process may take a moment)");
    let tmp = tempfile::tempdir_in(clone_dir)
        .or_else(|_| tempfile::tempdir())
        .map_err(|_| CloneError::Failed)?;
    let ok = Command::new("git")
        .args(["clone", "--", APP_TEMPLATES_REPO_URL, clone_name])
        .current_dir(tmp.path())
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        return Err(CloneError::Failed);
    }
    let temp_path = tmp.path().join(clone_name);
    if !commit.is_empty() {
        let ok = Command::new("git")
            .args(["checkout", commit])
            .current_dir(&temp_path)
            .output()
            .is_ok_and(|o| o.status.success());
        if !ok {
            return Err(CloneError::Failed);
        }
    }
    let dest = clone_dir.join(clone_name);
    let unstable = || {
        CloneError::Unstable(format!(
            "Unstable state when updating repo. Check that you have permissions to create/delete files in {} directory or file an issue at https://github.com/aws/aws-sam-cli/issues",
            clone_dir.display()
        ))
    };
    if dest.symlink_metadata().is_ok() {
        let r = if dest.is_symlink() || dest.is_file() {
            std::fs::remove_file(&dest)
        } else {
            std::fs::remove_dir_all(&dest)
        };
        r.map_err(|_| unstable())?;
    }
    if std::fs::rename(&temp_path, &dest).is_err() {
        copy_dir(&temp_path, &dest, false).map_err(|_| unstable())?;
    }
    Ok(dest)
}

/// `os.path.normpath` of an absolute or relative path (lexical).
fn normpath(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `shutil.copytree(src, dst, dirs_exist_ok=True)` (`osutils.copytree`), optionally skipping
/// `*.git` entries.
fn copy_dir(src: &Path, dst: &Path, skip_git: bool) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)?.flatten() {
        let n = e.file_name();
        if skip_git && n.to_string_lossy().ends_with(".git") {
            continue;
        }
        let ft = e.file_type()?;
        let target = dst.join(&n);
        if ft.is_symlink() {
            let t = std::fs::read_link(e.path())?;
            let _ = std::fs::remove_file(&target);
            std::os::unix::fs::symlink(t, &target)?;
        } else if ft.is_dir() {
            copy_dir(&e.path(), &target, skip_git)?;
        } else {
            std::fs::copy(e.path(), &target)?;
        }
    }
    Ok(())
}

struct GenerateArgs<'a> {
    location: Option<&'a str>,
    package_type: &'a str,
    runtime: Option<&'a str>,
    dependency_manager: Option<&'a str>,
    output_dir: &'a str,
    name: Option<&'a str>,
    no_input: bool,
    extra_context: Map<String, Value>,
    tracing: bool,
    application_insights: bool,
    structured_logging: bool,
}

fn is_custom_runtime(runtime: &str) -> bool {
    const PROVIDED: &[&str] = &["provided", "provided.al2", "provided.al2023"];
    let base = regex::Regex::new(r"\(([^()]+)\)")
        .expect("static regex")
        .captures(runtime)
        .map(|c| c[1].to_owned());
    PROVIDED.contains(&runtime) || base.is_some_and(|b| PROVIDED.contains(&b.as_str()))
}

fn generate_failed(name: &str, e: impl std::fmt::Display) -> Failure {
    Failure::new(
        "GenerateProjectFailedError",
        format!("An error occurred while generating this project {name}: {e}"),
    )
}

/// `samcli.lib.init.generate_project`.
fn generate_project(a: GenerateArgs<'_>) -> Result<Option<PathBuf>, Failure> {
    let mut template: Option<String> = None;
    if let Some(rt) = a.runtime {
        if !is_custom_runtime(rt) && a.package_type == "Zip" {
            for (runtimes, dm, dir) in data::RUNTIME_DEP_TEMPLATE_MAPPING {
                if (runtimes.contains(&rt) || runtimes.iter().any(|r| r.starts_with(rt)))
                    && a.dependency_manager.is_none_or(|d| d == *dm)
                {
                    template = Some((*dir).to_owned());
                    break;
                }
            }
            if template.is_none() {
                return Err(generate_failed(
                    a.name.unwrap_or("None"),
                    format!(
                        "Lambda Runtime {rt} does not support dependency manager: {}",
                        a.dependency_manager.unwrap_or("None")
                    ),
                ));
            }
        }
    }
    let template = match (a.location, &template) {
        (Some(l), _) => l.to_owned(),
        (None, Some(dir)) => bundled::location(dir),
        (None, None) => String::new(),
    };
    // A bundled template is written out for this run (and removed when `_bundle` drops).
    let _bundle;
    let template = match bundled::extract(&template) {
        Some(r) => {
            let b = r.map_err(|e| generate_failed(a.name.unwrap_or(""), e))?;
            let path = b.dir.display().to_string();
            _bundle = b;
            path
        }
        None => template,
    };
    let mut no_input = a.no_input;
    if a.location.is_none() && a.name.is_some() {
        no_input = true;
    }
    let opts = cookiecutter::Options {
        template: template.clone(),
        output_dir: PathBuf::from(a.output_dir),
        no_input,
        extra_context: (!a.extra_context.is_empty()).then_some(a.extra_context),
        ..Default::default()
    };
    let project_directory = match cookiecutter::cookiecutter(&opts) {
        Ok(d) => Some(d),
        Err(CcError::RepositoryNotFound(_)) => {
            let out = match a.name {
                Some(n) => Path::new(a.output_dir).join(n),
                None => PathBuf::from(a.output_dir),
            };
            Some(generate_non_cookiecutter_project(&template, &out)?)
        }
        Err(CcError::UnknownRepoType) => {
            return Err(Failure::new(
                "InvalidLocationError",
                format!("The template location specified is not valid: {template}"),
            ))
        }
        Err(CcError::Hooks(m)) => return Err(Failure::new("UnsupportedTemplateHookError", m)),
        Err(CcError::PythonExtension(m)) => return Err(Failure::new("UnknownExtension", m)),
        Err(CcError::Aborted) => return Err(Failure::new("Abort", "Aborted!")),
        // `except TypeError as ex: LOG.debug(...)`: upstream carries on without a project.
        Err(CcError::TypeError(m)) => {
            tracing::debug!("Error from cookiecutter: {m}");
            None
        }
        Err(e) => return Err(generate_failed(a.name.unwrap_or(""), e)),
    };
    // _apply_tracing / _enable_application_insights / _enable_structured_logging
    for (on, m) in [
        (a.tracing, modifiers::Modifier::Tracing),
        (
            a.application_insights,
            modifiers::Modifier::ApplicationInsights,
        ),
        (a.structured_logging, modifiers::Modifier::StructuredLogging),
    ] {
        if on {
            let path = format!(
                "{}/{}/template.yaml",
                a.output_dir,
                a.name.unwrap_or("None")
            );
            modifiers::apply(Path::new(&path), m).map_err(|(kind, msg)| Failure::new(kind, msg))?;
        }
    }
    if let Some(n) = a.name {
        create_default_samconfig(a.package_type, &Path::new(a.output_dir).join(n), n)
            .map_err(|e| generate_failed(n, e))?;
    }
    Ok(project_directory)
}

/// `generate_non_cookiecutter_project`: download (git / zip) and copy, without rendering.
fn generate_non_cookiecutter_project(
    location: &str,
    output_dir: &Path,
) -> Result<PathBuf, Failure> {
    let bad = || Failure::new("ArbitraryProjectDownloadFailed", BAD_LOCATION_ERROR_MSG);
    let location = cookiecutter::expand_abbreviations(location);
    let tmp = tempfile::tempdir().map_err(|e| generate_failed("", e))?;
    let downloaded = if cookiecutter::is_zip_file(&location) {
        cookiecutter::unzip_from(&location, tmp.path(), true)
    } else if cookiecutter::is_repo_url(&location) {
        cookiecutter::vcs_clone(&location, tmp.path(), true)
    } else {
        return Err(bad());
    };
    let downloaded = match downloaded {
        Ok(d) => d,
        Err(CcError::RepositoryNotFound(_)) => return Err(bad()),
        Err(e) => return Err(generate_failed("", e)),
    };
    // Dropping `downloaded` removes a zip's run-owned temp dir (the clone's is `tmp`).
    copy_dir(&downloaded.dir, output_dir, true).map_err(|e| generate_failed("", e))?;
    Ok(output_dir.to_path_buf())
}

/// `DefaultSamconfig(path, package_type, name).create()` unless the project has one.
fn create_default_samconfig(package_type: &str, root: &Path, name: &str) -> sam_common::Result<()> {
    if root.join("samconfig.toml").is_file() {
        return Ok(());
    }
    let mut cfg = SamConfig::new(root, None)?;
    cfg.put_comment(MORE_INFO_COMMENT);
    let defaults: &[(&str, &[&str], &str, Value)] = &[
        ("Both", &["global"], "stack_name", json!(name)),
        ("Zip", &["build"], "cached", json!(true)),
        ("Both", &["build"], "parallel", json!(true)),
        ("Both", &["validate"], "lint", json!(true)),
        ("Both", &["deploy"], "capabilities", json!("CAPABILITY_IAM")),
        ("Both", &["deploy"], "confirm_changeset", json!(true)),
        ("Both", &["package"], "resolve_s3", json!(true)),
        ("Both", &["deploy"], "resolve_s3", json!(true)),
        ("Image", &["deploy"], "resolve_image_repos", json!(true)),
        ("Both", &["sync"], "watch", json!(true)),
        (
            "Both",
            &["local", "start-api"],
            "warm_containers",
            json!("EAGER"),
        ),
        (
            "Both",
            &["local", "start-lambda"],
            "warm_containers",
            json!("EAGER"),
        ),
    ];
    for (kind, cmd, key, value) in defaults {
        if *kind == "Both" || *kind == package_type {
            cfg.put(cmd, "parameters", key, value.clone(), "default");
        }
    }
    cfg.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_context_non_mapping_is_a_type_error_not_a_usage_error() {
        for (text, got) in [
            ("[]", "an array"),
            ("\"str\"", "a string"),
            ("null", "null"),
            ("1", "a number"),
            ("1.5", "a number"),
            ("true", "a boolean"),
        ] {
            let f = cookiecutter_context(None, None, None, Some(text)).unwrap_err();
            assert_eq!(f.kind, "TypeError", "{text}");
            assert_eq!(
                f.message,
                format!("The value of the --extra-context parameter must be a JSON object (mapping), got {got}."),
                "{text}"
            );
        }
        let f = cookiecutter_context(None, None, None, Some("{bad")).unwrap_err();
        assert_eq!(f.kind, "UsageError");
        let m = cookiecutter_context(Some("x"), None, None, Some(r#"{"k": 1}"#)).unwrap();
        assert_eq!(m["k"], 1);
        assert_eq!(m["project_name"], "x");
    }
}
