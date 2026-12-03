//! `sam build` without containers (`samcli/commands/build/{command,build_context}.py`,
//! `samcli/lib/build/{app_builder,workflow_config}.py`): every buildable Zip function of the
//! root stack is built in-process with the `lambda-builders` registry, so a workflow lights
//! up here as soon as that crate registers it.
//!
//! `--use-container` builds run the build image's own lambda-builders ([`container`]);
//! `--cached` uses the build graph and the cached / incremental strategies ([`graph`]).
//!
//! Image functions are built in `build_image.rs`.
//!
//! Nested stacks (local `AWS::Serverless::Application` / `AWS::CloudFormation::Stack`) are
//! built into `<build dir>/<stack path>/` with their own `template.yaml`.
//!
//! shortcut (wave 1): no `--parallel` scheduling (builds run one after another).

mod container;
pub(crate) mod graph;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use cfn_language_extensions::build as le_build;
use lambda_builders::{BuildParams, LambdaBuilder};
use sam_providers::{self as providers, Function, FunctionProvider, Stack, StackOptions};
use serde_json::{json, Map, Value};

use super::build_image::BuildImageError;
use super::{common, user, CmdError, CmdResult};
use crate::params::Invocation;

const DEFAULT_BUILD_DIR: &str = ".aws-sam/build";

/// `CONFIG` of `samcli/lib/build/workflows.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Config {
    language: &'static str,
    dependency_manager: Option<&'static str>,
    manifest_name: Option<&'static str>,
    /// `executable_search_paths=[code_dir, project_dir]` (Java Gradle).
    search_code_dirs: bool,
}

const fn cfg(
    language: &'static str,
    dependency_manager: Option<&'static str>,
    manifest_name: Option<&'static str>,
) -> Config {
    Config {
        language,
        dependency_manager,
        manifest_name,
        search_code_dirs: false,
    }
}

const PYTHON_PIP: Config = cfg("python", Some("pip"), Some("requirements.txt"));
const PYTHON_UV: Config = cfg("python", Some("uv"), None);
const NODEJS_NPM: Config = cfg("nodejs", Some("npm"), Some("package.json"));
const NODEJS_ESBUILD: Config = cfg("nodejs", Some("npm-esbuild"), Some("package.json"));
const RUBY_BUNDLER: Config = cfg("ruby", Some("bundler"), Some("Gemfile"));
const JAVA_GRADLE: Config = Config {
    search_code_dirs: true,
    ..cfg("java", Some("gradle"), Some("build.gradle"))
};
const JAVA_KOTLIN_GRADLE: Config = Config {
    search_code_dirs: true,
    ..cfg("java", Some("gradle"), Some("build.gradle.kts"))
};
const JAVA_MAVEN: Config = cfg("java", Some("maven"), Some("pom.xml"));
const DOTNET: Config = cfg("dotnet", Some("cli-package"), Some(".csproj"));
const GO_MOD: Config = cfg("go", Some("modules"), Some("go.mod"));
const PROVIDED_MAKE: Config = cfg("provided", None, Some("Makefile"));
const RUST_CARGO_LAMBDA: Config = cfg("rust", Some("cargo"), Some("Cargo.toml"));

fn by_build_method(m: &str) -> Option<Config> {
    Some(match m {
        "makefile" => PROVIDED_MAKE,
        "dotnet7" | "dotnet" => DOTNET,
        "rust-cargolambda" => RUST_CARGO_LAMBDA,
        "python-uv" => PYTHON_UV,
        "esbuild" => NODEJS_ESBUILD,
        _ => return None,
    })
}

/// `None` for an unknown runtime; `Some(None)` for Java, whose config depends on the manifest.
fn by_runtime(rt: &str) -> Option<Option<Config>> {
    let py = [
        "python3.8",
        "python3.9",
        "python3.10",
        "python3.11",
        "python3.12",
        "python3.13",
        "python3.14",
        "python3.15",
    ];
    let node = [
        "nodejs16.x",
        "nodejs18.x",
        "nodejs20.x",
        "nodejs22.x",
        "nodejs24.x",
        "nodejs26.x",
    ];
    let ruby = ["ruby3.2", "ruby3.3", "ruby3.4", "ruby4.0"];
    let java = [
        "java11",
        "java8.al2",
        "java8.al2023",
        "java11.al2023",
        "java17",
        "java17.al2023",
        "java21",
        "java25",
    ];
    Some(Some(if py.contains(&rt) {
        PYTHON_PIP
    } else if node.contains(&rt) {
        NODEJS_NPM
    } else if ruby.contains(&rt) {
        RUBY_BUNDLER
    } else if ["dotnet6", "dotnet8", "dotnet10"].contains(&rt) {
        DOTNET
    } else if rt == "go1.x" {
        GO_MOD
    } else if ["provided", "provided.al2", "provided.al2023"].contains(&rt) {
        PROVIDED_MAKE
    } else if java.contains(&rt) {
        return Some(None);
    } else {
        return None;
    }))
}

/// `get_workflow_config(runtime, code_dir, project_dir, specified_workflow)`.
fn workflow_config(
    runtime: Option<&str>,
    code_dir: &Path,
    project_dir: &Path,
    specified: Option<&str>,
) -> Result<Config, String> {
    if let Some(rt) = runtime {
        if by_runtime(rt).is_none() {
            if rt == "custom" {
                match specified {
                    None => return Err("Runtime 'custom' requires Metadata.BuildMethod to select a build workflow (e.g. python3.12, nodejs20.x, makefile)".into()),
                    Some(s) if s != "makefile" && by_runtime(s).is_none() => return Err(format!("Metadata.BuildMethod '{s}' is not supported for Runtime 'custom'. Use a runtime name (e.g. python3.12, nodejs20.x) or makefile")),
                    _ => {}
                }
            } else {
                return Err(format!("'{rt}' runtime is not supported"));
            }
        }
    }
    if let Some(s) = specified {
        if by_build_method(s).is_none() && by_runtime(s).is_none() {
            return Err(format!("'{s}' does not have a supported builder"));
        }
    }
    let pick = |id: &str| -> Option<Option<Config>> {
        by_build_method(id).map(Some).or_else(|| by_runtime(id))
    };
    let selected = specified
        .and_then(pick)
        .or_else(|| runtime.and_then(pick))
        .ok_or_else(|| {
            format!(
                "Unable to find a supported build workflow for runtime '{}'. Reason: None",
                runtime.unwrap_or("None")
            )
        })?;
    match selected {
        Some(c) => Ok(c),
        // `ManifestWorkflowSelector`: the first manifest found in code_dir, then project_dir.
        None => {
            for dir in [code_dir, project_dir] {
                for c in [JAVA_GRADLE, JAVA_KOTLIN_GRADLE, JAVA_MAVEN] {
                    if dir.join(c.manifest_name.unwrap_or_default()).exists() {
                        return Ok(c);
                    }
                }
            }
            Err(format!(
                "Unable to find a supported build workflow for runtime '{}'. Reason: None of the supported manifests '['build.gradle', 'build.gradle.kts', 'pom.xml']' were found in the following paths '['{}', '{}']'",
                runtime.unwrap_or("None"),
                code_dir.display(),
                project_dir.display()
            ))
        }
    }
}

/// `get_layer_subfolder(build_workflow)`: where a layer's artifacts go inside its build dir.
fn layer_subfolder(build_method: &str) -> Result<&'static str, String> {
    Ok(match build_method {
        m if m.starts_with("python3.") && by_runtime(m).is_some() => "python",
        "python-uv" => "python",
        "nodejs8.10" => "nodejs",
        m if m.starts_with("nodejs") && by_runtime(m).is_some() => "nodejs",
        "ruby3.2" | "ruby3.3" | "ruby3.4" | "ruby4.0" => "ruby/lib",
        "java8.al2" | "java8.al2023" | "java11" | "java11.al2023" | "java17" | "java17.al2023"
        | "java21" | "java25" => "java",
        "dotnet6" | "dotnet8" | "dotnet10" => "dotnet",
        // The user is responsible for creating the subfolder.
        "makefile" => "",
        other => return Err(format!("'{other}' runtime is not supported for layers")),
    })
}

/// A layer of any local stack (`SamLayerProvider._extract_layers` + `LayerVersion`).
struct Layer {
    name: String,
    stack_path: String,
    codeuri: String,
    build_method: Option<String>,
    compatible_runtimes: Option<Vec<String>>,
    compatible_architectures: Option<Vec<String>>,
    build_architecture: String,
    metadata: Option<Value>,
    skip_build: bool,
}

impl Layer {
    /// `LayerVersion.full_path`.
    fn full_path(&self) -> String {
        providers::full_path(&self.stack_path, &self.name)
    }

    /// `_get_build_dir`: `<build dir>/<stack path>/<name>`.
    fn build_dir(&self, root: &Path) -> PathBuf {
        root.join(&self.stack_path).join(&self.name)
    }

    /// `BuildContext.is_layer_buildable`.
    fn is_buildable(&self) -> bool {
        self.build_method.as_deref().is_some_and(|m| !m.is_empty())
            && !self.codeuri.ends_with(".zip")
            && !self.skip_build
    }
}

fn str_list(v: Option<&Value>) -> Option<Vec<String>> {
    v.and_then(Value::as_array).map(|a| {
        a.iter()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect()
    })
}

/// `_get_build_dir` of a function: `<build dir>/<stack path>/<logical id>` (the logical id,
/// not the `SamResourceId` a CDK or Terraform-hook resource carries).
fn function_build_dir(root: &Path, f: &Function) -> PathBuf {
    root.join(&f.stack_path).join(&f.name)
}

fn all_layers(provider: &FunctionProvider, use_raw_codeuri: bool) -> Vec<Layer> {
    let mut out = Vec::new();
    for stack in &provider.stacks {
        stack_layers(stack, use_raw_codeuri, &mut out);
    }
    out
}

fn stack_layers(stack: &Stack, use_raw_codeuri: bool, out: &mut Vec<Layer>) {
    let resources = stack.resources();
    for (name, r) in &resources {
        let ty = r.get("Type").and_then(Value::as_str).unwrap_or("");
        let key = match ty {
            providers::AWS_SERVERLESS_LAYERVERSION => "ContentUri",
            providers::AWS_LAMBDA_LAYERVERSION => "Content",
            _ => continue,
        };
        let props = r.get("Properties").and_then(Value::as_object);
        let code = props.and_then(|p| p.get(key));
        let is_s3 = match code {
            Some(Value::String(s)) => s.starts_with("s3://"),
            Some(Value::Object(m)) => m.contains_key("S3Bucket") || m.contains_key("Bucket"),
            _ => false,
        };
        if is_s3 {
            continue;
        }
        let raw = code.and_then(Value::as_str).unwrap_or(".");
        let metadata = r.get("Metadata").filter(|m| m.is_object()).cloned();
        let meta = |k: &str| metadata.as_ref().and_then(|m| m.get(k));
        out.push(Layer {
            name: name.clone(),
            stack_path: stack.stack_path(),
            // `SamLayerProvider._convert_lambda_layer_resource`: raw with --base-dir.
            codeuri: if use_raw_codeuri {
                raw.to_owned()
            } else {
                providers::normalize_resource_path(&stack.location, raw)
            },
            build_method: meta("BuildMethod")
                .and_then(Value::as_str)
                .map(str::to_owned),
            // `LayerVersion.__init__`: `None` becomes `[]`.
            compatible_runtimes: Some(
                str_list(props.and_then(|p| p.get("CompatibleRuntimes"))).unwrap_or_default(),
            ),
            compatible_architectures: str_list(
                props.and_then(|p| p.get("CompatibleArchitectures")),
            ),
            build_architecture: meta("BuildArchitecture")
                .and_then(Value::as_str)
                .unwrap_or("x86_64")
                .to_owned(),
            skip_build: meta("SkipBuild").is_some_and(truthy),
            metadata,
        });
    }
}

/// Python truthiness of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// One `FunctionBuildDefinition`: functions that share a build.
struct Definition<'a> {
    codeuri: PathBuf,
    /// The provider's `CodeUri` as upstream logs it and writes it to build.toml: absolute
    /// without --base-dir, raw (as written) with it.
    shown_codeuri: String,
    runtime: Option<String>,
    architecture: String,
    handler: Option<String>,
    metadata: Option<Value>,
    /// `--container-env-var(-file)` for this build (part of its identity, as upstream).
    env_vars: Map<String, Value>,
    functions: Vec<&'a Function>,
}

/// How each definition is built: in a container (`--use-container`) and/or with the cache
/// (`--cached`).
struct Strategy {
    container: Option<ContainerOpts>,
    cached: bool,
    cache_dir: PathBuf,
}

/// `--use-container` options shared by every container build.
struct ContainerOpts {
    /// `ContainerManager.container_client`: the runtime picked in `set_up`.
    client: sam_local::engine::ContainerClient,
    images: Vec<(Option<String>, String)>,
    skip_pull_image: bool,
    docker_network: Option<String>,
    mount_with_write: bool,
    mount_symlinks: bool,
}

impl ContainerOpts {
    /// `self._build_images.get(name, global_image)`.
    fn image_for(&self, name: &str) -> Option<String> {
        let get = |k: Option<&str>| {
            self.images
                .iter()
                .find(|(n, _)| n.as_deref() == k)
                .map(|(_, i)| i.clone())
        };
        get(Some(name)).or_else(|| get(None))
    }
}

/// What one builder call needs beyond the workflow inputs.
struct BuildExtras<'a> {
    /// The resource name `--build-image` is keyed by.
    name: &'a str,
    env_vars: &'a Map<String, Value>,
    /// `Metadata.BuildMethod` (the container image for `dotnet7`, the `custom` check).
    specified_workflow: Option<&'a str>,
    deps: Option<graph::DepsOptions>,
    /// The resource's `Metadata` (`ProjectRootDirectory` / `ContextPath` / `WorkingDirectory`
    /// of `provided` builds, which the Terraform hook sets).
    metadata: Option<&'a Value>,
}

fn strs(inv: &Invocation, k: &str) -> Vec<String> {
    match inv.get(k) {
        Value::Array(a) => a
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        Value::String(s) => vec![s.clone()],
        _ => Vec::new(),
    }
}

pub async fn run(inv: &Invocation) -> CmdResult {
    let cached = inv.flag("cached");
    let use_container = inv.flag("use_container");
    // `build/command.py do_cli`'s lines. sync's build child skips them: upstream sync builds
    // through `BuildContext` / `ApplicationBuilder` directly, never through `do_cli`.
    let sync_child = std::env::var_os(SYNC_BUILD_RESULT_ENV).is_some();
    if cached && !sync_child {
        tracing::info!("Starting Build use cache");
    }
    if use_container && !sync_child {
        tracing::info!("Starting Build inside a container");
    }
    // `process_env_var` / `process_image_options` (before the build context, as upstream).
    let inline_env_vars = container::process_env_var(&strs(inv, "container_env_var"));
    let images = container::process_image_options(&strs(inv, "build_image")).map_err(user)?;
    let json_output = inv.str("output") == Some("json");
    let template = common::template_file(inv, false);
    let overrides = common::parameter_overrides(inv)?;
    let build_dir_opt = inv.str("build_dir").unwrap_or(DEFAULT_BUILD_DIR).to_owned();
    let template_dir = template
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(common::cwd);
    let base_dir = inv
        .str("base_dir")
        .map(|b| common::abspath(Path::new(b)))
        .unwrap_or_else(|| template_dir.clone());

    let mut global = Map::new();
    if let Some(r) = inv.str("region") {
        global.insert("AWS::Region".into(), Value::String(r.into()));
    }
    let (stacks, remote) = providers::get_stacks_with_language_extensions(
        &template,
        &StackOptions {
            parameter_overrides: common::overrides_map(&overrides),
            global_parameter_overrides: global,
        },
        super::language_extensions_enabled(inv),
    )
    .map_err(|e| CmdError::Sam(e.into()))?;
    if !remote.is_empty() {
        let list: Vec<String> = remote.iter().map(|p| format!("- {p}")).collect();
        tracing::warn!(
            "Below nested stacks(s) specify non-local URL(s), which are unsupported:\n{}\nSkipping building resources inside these nested stacks.",
            list.join("\n")
        );
    }
    // `BuildContext._use_raw_codeuri = bool(base_dir)`: with --base-dir, every CodeUri /
    // ContentUri / DockerContext is resolved against it, not against the template's directory.
    let use_raw_codeuri = inv.str("base_dir").is_some();
    let provider = FunctionProvider::with_raw_codeuri(stacks, use_raw_codeuri)
        .map_err(|e| CmdError::Sam(e.into()))?;
    let excludes: Vec<String> = inv
        .get("exclude")
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    let resource = inv
        .arguments
        .get("resource_logical_id")
        .and_then(Value::as_str)
        .map(str::to_owned);

    // Every local stack's functions and layers (`SamFunctionProvider(self.stacks)`).
    let root_functions: Vec<&Function> = provider.functions.iter().collect();
    let all_layers = all_layers(&provider, use_raw_codeuri);
    let (selected, selected_layers): (Vec<&Function>, Vec<&Layer>) = match &resource {
        Some(id) => {
            // `SamFunctionProvider.get`: one function, the exact full path first, else the
            // first match by lower-cased full path (with a warning listing them all).
            let f: Vec<&Function> = provider.get(id).into_iter().collect();
            if !f.is_empty() {
                // `_collect_single_function_and_dependent_layers`.
                let refs: Vec<String> = f
                    .iter()
                    .flat_map(|f| f.layers.iter())
                    .filter(|l| l.is_defined_within_template())
                    .map(|l| providers::full_path(&l.stack_path, &l.arn))
                    .collect();
                let ls = all_layers
                    .iter()
                    .filter(|l| refs.contains(&l.full_path()) && l.is_buildable())
                    .collect();
                (f, ls)
            } else if let Some(l) = all_layers
                .iter()
                .find(|l| &l.name == id || &l.full_path() == id)
            {
                // `_collect_single_buildable_layer`.
                // shortcut: upstream also logs `Layer <function provider repr> is missing
                // BuildMethod Metadata.` (an object repr), which is not reproduced.
                if l.build_method.is_none() {
                    return fail(json_output, format!("Build method missing in layer {id}."));
                }
                (Vec::new(), vec![l])
            } else {
                let names: Vec<String> = root_functions
                    .iter()
                    .filter(|f| f.inlinecode.is_none())
                    .map(|f| f.name.as_str())
                    .chain(all_layers.iter().map(|l| l.name.as_str()))
                    .map(sam_translator::pyrepr::repr_str)
                    .collect();
                tracing::info!(
                    "{id} not found. Possible options in your template: [{}]",
                    names.join(", ")
                );
                return fail(
                    json_output,
                    format!("Unable to find a function, layer, or MicroVM image with name '{id}'"),
                );
            }
        }
        None => (
            root_functions
                .iter()
                .copied()
                .filter(|f| !excludes.contains(&f.name) && is_buildable(f))
                .collect(),
            all_layers
                .iter()
                .filter(|l| !excludes.contains(&l.name) && l.is_buildable())
                .collect(),
        ),
    };
    // `_setup_build_dir(build_dir, clean=True)`.
    let build_dir = setup_build_dir(&build_dir_opt, &[template_dir.clone(), base_dir.clone()])?;
    let cache_dir = common::abspath(Path::new(inv.str("cache_dir").unwrap_or(".aws-sam/cache")));
    if cached {
        let mk = |p: &Path| {
            std::fs::create_dir_all(p).map_err(|e| user(format!("{}: {e}", p.display())))
        };
        mk(&cache_dir)?;
        mk(Path::new(graph::DEPENDENCIES_DIR))?;
    }
    // `BuildContext.set_up`: with --use-container, `ContainerManager` picks the container
    // runtime (`get_validated_container_client`, Docker or Finch); none is a plain
    // UserException before anything is built.
    let mut container_client = None;
    if use_container {
        match sam_local::engine::create() {
            Ok(c) => container_client = Some(c),
            Err(e) => {
                if json_output {
                    // `do_cli`: `build_failure_json(ex)` on stdout, then the error.
                    println!(
                        "{}",
                        sam_template::pyjson::dumps(
                            &json!({"type": "result", "status": "failure",
                                "error": {"type": e.exception_type(), "message": e.message, "resources": null}}),
                            &Default::default()
                        )
                    );
                }
                return Err(user(e.message));
            }
        }
    }
    // `BuildContext.run`: a workflow that needs a writable mount asks first (or, with
    // `--output json`, fails up front) unless `--mount-with WRITE`.
    let mut mount_with_write = inv
        .str("mount_with")
        .is_some_and(|m| m.eq_ignore_ascii_case("WRITE"));
    if use_container && !mount_with_write {
        if let Some((config, code_dir)) =
            resource_requiring_mount_with_write(&selected, &selected_layers, &base_dir)
        {
            let code_dir = code_dir.display();
            if json_output {
                let msg = format!(
                    "Building '{code_dir}' inside a container requires mounting the source directory with write permissions, which cannot be confirmed interactively with --output json. Re-run with `--mount-with WRITE`."
                );
                // `do_cli`: `build_failure_json(ex)` on stdout, then the error.
                println!(
                    "{}",
                    sam_template::pyjson::dumps(
                        &json!({"type": "result", "status": "failure",
                            "error": {"type": "UserException", "message": msg, "resources": null}}),
                        &Default::default()
                    )
                );
                return Err(user(msg));
            }
            mount_with_write = super::prompt::confirm_err(
                &format!(
                    "\nBuilding functions with {} inside containers needs mounting with write permissions to the source code directory {code_dir}. Some files in this directory may be changed or added by the build process. Pass `--mount-with WRITE` to `sam build` CLI to avoid this confirmation. \nWould you like to enable mounting with write permissions? ",
                    config.language
                ),
                false,
            )?;
        }
    }
    let strategy = Strategy {
        container: container_client.clone().map(|client| ContainerOpts {
            client,
            images,
            skip_pull_image: inv.flag("skip_pull_image"),
            docker_network: inv.str("docker_network").map(str::to_owned),
            mount_with_write,
            mount_symlinks: inv.flag("mount_symlinks"),
        }),
        cached,
        cache_dir,
    };
    // `_get_build_graph`: `--container-env-var-file` then each resource's env vars.
    let file_env_vars: Map<String, Value> = match inv.str("container_env_var_file") {
        Some(f) => {
            let text = std::fs::read_to_string(f).map_err(|e| {
                user(format!(
                    "Could not read environment variables overrides from file {f}: {}",
                    sam_common::error::py_oserror(e, f)
                ))
            })?;
            match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(m)) => m,
                Ok(_) => Map::new(),
                Err(e) => {
                    return Err(user(format!(
                        "Could not read environment variables overrides from file {f}: {e}"
                    )))
                }
            }
        }
        None => Map::new(),
    };

    /// `build_graph.COMPILED_RUNTIMES`.
    const COMPILED_RUNTIMES: &[&str] = &["go1.x"];
    let mut defs: Vec<Definition> = Vec::new();
    for f in &selected {
        let codeuri = resolve_codeuri(&base_dir, f.codeuri.as_deref().unwrap_or("."));
        let architecture = f.architecture().map_err(|e| CmdError::Sam(e.into()))?;
        let metadata = f.metadata.clone().map(|mut m| {
            if let Some(o) = m.as_object_mut() {
                o.shift_remove("SamResourceId");
            }
            m
        });
        let env_vars =
            container::make_env_vars(&f.name, &file_env_vars, &inline_env_vars).map_err(user)?;
        // `FunctionBuildDefinition.__eq__` (the stored definition is `self`): a makefile
        // definition never matches; handlers matter only for esbuild and compiled runtimes.
        let build_method = |m: &Option<Value>| {
            m.as_ref()
                .and_then(|m| m.get("BuildMethod"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        match defs.iter_mut().find(|d| {
            let method = build_method(&d.metadata);
            let handler_matters = method.as_deref() == Some("esbuild")
                || COMPILED_RUNTIMES.contains(&d.runtime.as_deref().unwrap_or(""));
            method.as_deref() != Some("makefile")
                && (!handler_matters || d.handler == f.handler)
                && d.codeuri == codeuri
                && d.runtime == f.runtime
                && d.architecture == architecture
                && d.metadata == metadata
                && d.env_vars == env_vars
        }) {
            Some(d) => d.functions.push(f),
            None => defs.push(Definition {
                codeuri,
                shown_codeuri: f.codeuri.clone().unwrap_or_else(|| ".".into()),
                runtime: f.runtime.clone(),
                architecture,
                handler: f.handler.clone(),
                metadata,
                env_vars,
                functions: vec![f],
            }),
        }
    }
    let mut layer_env_vars = Vec::new();
    for l in &selected_layers {
        layer_env_vars.push(
            container::make_env_vars(&l.name, &file_env_vars, &inline_env_vars).map_err(user)?,
        );
    }

    // The build graph: stored definitions keep their uuid and hashes.
    let mut bg = graph::BuildGraph::load(&build_dir).map_err(user)?;
    let mut def_entry: Vec<usize> = Vec::new();
    for d in &defs {
        let md = d
            .metadata
            .as_ref()
            .and_then(Value::as_object)
            .map(|m| {
                let mut m = m.clone();
                m.shift_remove("SamNormalized");
                m
            })
            .unwrap_or_default();
        let e = graph::FunctionEntry::new(
            d.runtime.clone(),
            // `function.codeuri`: absolute, or raw with --base-dir (as upstream stores it).
            Some(d.shown_codeuri.clone()),
            d.architecture.clone(),
            d.handler.clone(),
            md,
            d.env_vars.clone(),
        );
        // `_function_build_definition_to_toml_table`: an Image definition stores only its
        // package type, functions and metadata.
        let mut e = e;
        e.packagetype = d.functions[0].packagetype.clone();
        let names: Vec<String> = d.functions.iter().map(|f| f.full_path()).collect();
        def_entry.push(bg.put_function(e, &names));
    }
    let mut layer_entry: Vec<usize> = Vec::new();
    for (l, env) in selected_layers.iter().zip(&layer_env_vars) {
        let e = graph::LayerEntry::new(
            l.full_path(),
            Some(l.codeuri.clone()),
            l.build_method.clone(),
            l.compatible_runtimes.clone(),
            l.build_architecture.clone(),
            env.clone(),
        );
        layer_entry.push(bg.put_layer(e, &l.full_path()));
    }
    let building_specific = resource.is_some();
    let (fmap, lmap) = bg.clean_redundant();
    let def_entry: Vec<usize> = def_entry.iter().filter_map(|i| fmap[*i]).collect();
    let layer_entry: Vec<usize> = layer_entry.iter().filter_map(|i| lmap[*i]).collect();
    if !building_specific {
        bg.write()?;
    }
    if let Some(client) = &container_client {
        // `warn_cross_architecture_build`, naming the selected runtime.
        let runtime = client.engine.as_str();
        let host = if matches!(std::env::consts::ARCH, "aarch64" | "arm64") {
            "arm64"
        } else {
            "x86_64"
        };
        for f in &selected {
            let arch = f.architecture().unwrap_or_else(|_| "x86_64".into());
            if arch != host {
                tracing::warn!(
                    "Cross-architecture build detected: Building {arch} function '{}' on {host} host. This may cause build failures with {runtime}. Consider updating the function architecture to '{host}' in template.yaml",
                    f.name
                );
            }
        }
    }

    let mut artifacts: BTreeMap<String, PathBuf> = BTreeMap::new();
    // Image functions: the built image's tag (`_build_lambda_image`), see build_image.rs.
    let mut images: BTreeMap<String, String> = BTreeMap::new();
    // `DefaultBuildStrategy.build` (`with self:`): layers first, then functions; the cached
    // wrapper's `__exit__` below runs whether or not a definition failed.
    let built: Result<(), BuildImageError> = 'build: {
        for ((l, env), ei) in selected_layers
            .iter()
            .zip(&layer_env_vars)
            .zip(&layer_entry)
        {
            let r = build_layer_with(
                inv,
                &strategy,
                &mut bg.layers[*ei],
                l,
                env,
                &build_dir,
                &base_dir,
                &mut artifacts,
            );
            if let Err(msg) = r {
                break 'build Err(msg.into());
            }
        }
        for (d, ei) in defs.iter().zip(&def_entry) {
            let r = if d.functions[0].packagetype == providers::IMAGE {
                // The runtime is picked when the first image is built (shared with
                // --use-container's, as `_validated_container_client`).
                build_image_definition(
                    d,
                    &base_dir,
                    inv.flag("use_buildkit"),
                    &mut container_client,
                    &mut images,
                )
                .await
            } else {
                build_definition_with(
                    inv,
                    &strategy,
                    &mut bg.functions[*ei],
                    d,
                    &build_dir,
                    &base_dir,
                    &mut artifacts,
                )
                .map_err(BuildImageError::from)
            };
            if let Err(msg) = r {
                break 'build Err(msg);
            }
        }
        Ok(())
    };
    // `CachedOrIncrementalBuildStrategyWrapper.__exit__`.
    if cached {
        if building_specific {
            bg.update_definition_hash()?;
        } else {
            bg.write()?;
            let uuids = bg.uuids();
            graph::clean_redundant_folders(&strategy.cache_dir, &uuids);
            graph::clean_redundant_folders(Path::new(graph::DEPENDENCIES_DIR), &uuids);
        }
    }
    match built {
        Err(BuildImageError::Failed(msg)) => return fail(json_output, msg),
        // A plain user error past the build-failure handlers (BuildKit unavailable, or no
        // container runtime).
        Err(BuildImageError::BuildkitUnavailable(msg)) => return Err(user(msg)),
        Ok(()) => {}
    }

    let out_template = build_dir.join("template.yaml");
    // `_handle_build_post_processing`: every stack's template goes to
    // `<build dir>/<stack path>/template.yaml`, and a parent's Location / TemplateURL points at
    // its child's. build.toml is the build graph, written above (`bg.write`).
    let stack_outputs: BTreeMap<String, PathBuf> = provider
        .stacks
        .iter()
        .map(|s| {
            let p = s.stack_path();
            let out = build_dir.join(&p).join("template.yaml");
            (p, out)
        })
        .collect();
    // `sam sync --dependency-layer`: each stack's dependency layers go into its own nested
    // stack (sync sets SAM_RS_SYNC_ADL_STACK on its build child;
    // `create_auto_dependency_layer`).
    let adl_stack = std::env::var("SAM_RS_SYNC_ADL_STACK").ok();
    for stack in &provider.stacks {
        let out = &stack_outputs[&stack.stack_path()];
        if let Some(dir) = out.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let adl_functions: Vec<sam_deploy::sync_flows::adl::AdlFunction> = match &adl_stack {
            Some(_) => provider
                .get_all()
                .iter()
                .filter(|f| f.packagetype == "Zip" && f.stack_path == stack.stack_path())
                .filter(|f| artifacts.contains_key(&f.full_path()))
                .filter_map(|f| {
                    let entry = bg
                        .functions
                        .iter()
                        .find(|e| e.functions.contains(&f.full_path()))?;
                    Some(sam_deploy::sync_flows::adl::AdlFunction {
                        full_path: f.full_path(),
                        name: f.name.clone(),
                        runtime: f.runtime.clone(),
                        dependencies_dir: entry.dependencies_dir().display().to_string(),
                    })
                })
                .collect(),
            None => Vec::new(),
        };
        let out_dir = out.parent().unwrap_or(build_dir.as_path());
        let adl = adl_stack
            .as_deref()
            .map(|s| (s, adl_functions.as_slice(), out_dir));
        write_template(stack, out, &artifacts, &images, &stack_outputs, adl)?;
    }
    if let Some(path) = std::env::var_os(SYNC_BUILD_RESULT_ENV) {
        write_sync_build_result(Path::new(&path), &artifacts, &images, &bg)?;
    }

    if json_output {
        let resources: Vec<Value> = selected
            .iter()
            .map(|f| {
                json!({"resource_id": f.full_path(), "type": "function",
                    "package_type": f.packagetype,
                    "runtime": f.runtime, "architecture": f.architecture().unwrap_or_default()})
            })
            .chain(selected_layers.iter().map(|l| {
                json!({"resource_id": l.full_path(), "type": "layer",
                    "compatible_runtimes": l.compatible_runtimes})
            }))
            .collect();
        println!(
            "{}",
            sam_template::pyjson::dumps(
                &json!({"type": "result", "status": "success",
                "build_dir": build_dir.display().to_string(),
                "template_file": out_template.display().to_string(),
                "resources": resources}),
                &Default::default()
            )
        );
        return Ok(());
    }
    let shown_dir = relpath(&build_dir);
    let shown_template = relpath(&out_template);
    let is_default =
        common::abspath(Path::new(&build_dir_opt)) == common::abspath(Path::new(DEFAULT_BUILD_DIR));
    println!("\nBuild Succeeded");
    println!(
        "{}",
        success_message(
            &shown_dir,
            &shown_template,
            is_default,
            inv.str("hook_name")
        )
    );
    Ok(())
}

/// `_print_build_failure` then the `UserException`.
fn fail(json_output: bool, msg: String) -> CmdResult {
    if !json_output {
        println!("\nBuild Failed");
    }
    Err(user(msg))
}

/// `resource_requiring_mount_with_write`: the first function, then layer, whose workflow
/// must mount its source writable in a container (`DOTNET_CLIPACKAGE_CONFIG`).
fn resource_requiring_mount_with_write(
    functions: &[&Function],
    layers: &[&Layer],
    base_dir: &Path,
) -> Option<(Config, PathBuf)> {
    let needs = |runtime: Option<&str>, codeuri: &str, method: Option<&str>| {
        let code_dir = resolve_codeuri(base_dir, codeuri);
        match workflow_config(runtime, &code_dir, base_dir, method) {
            Ok(c) if c == DOTNET => Some((c, code_dir)),
            _ => None,
        }
    };
    functions
        .iter()
        .filter_map(|f| {
            let codeuri = f.codeuri.as_deref()?;
            let method = f
                .metadata
                .as_ref()
                .and_then(|m| m.get("BuildMethod"))
                .and_then(Value::as_str);
            needs(f.runtime.as_deref(), codeuri, method)
        })
        .chain(
            layers
                .iter()
                .filter_map(|l| needs(None, &l.codeuri, l.build_method.as_deref())),
        )
        .next()
}

/// `function_build_info.is_buildable()`: Zip with local code (no inline code, no S3 URI),
/// or an image function with a Dockerfile.
fn is_buildable(f: &Function) -> bool {
    if f.packagetype == "Image" {
        return f
            .metadata
            .as_ref()
            .is_some_and(|m| m.get("Dockerfile").is_some() && m.get("DockerContext").is_some());
    }
    if f.inlinecode.is_some() {
        return false;
    }
    if f.metadata
        .as_ref()
        .and_then(|m| m.get("SkipBuild"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return false;
    }
    match f.codeuri.as_deref() {
        None => false,
        Some(c) => !c.starts_with("s3://") && !c.ends_with(".zip") && !c.ends_with(".jar"),
    }
}

fn resolve_codeuri(base_dir: &Path, codeuri: &str) -> PathBuf {
    let p = Path::new(codeuri);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    };
    common::abspath(&joined)
}

/// `os.path.relpath(path)` against the working directory.
fn relpath(p: &Path) -> String {
    let cwd = common::cwd();
    relpath_from(p, &cwd)
}

fn relpath_from(p: &Path, from: &Path) -> String {
    let a: Vec<_> = p.components().collect();
    let b: Vec<_> = from.components().collect();
    let common_len = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut out = PathBuf::new();
    for _ in common_len..b.len() {
        out.push("..");
    }
    for c in &a[common_len..] {
        out.push(c);
    }
    if out.as_os_str().is_empty() {
        ".".into()
    } else {
        out.display().to_string()
    }
}

fn setup_build_dir(build_dir: &str, project_dirs: &[PathBuf]) -> CmdResult<PathBuf> {
    let abs = common::abspath(Path::new(build_dir));
    let cwd = common::cwd();
    let protected = std::iter::once(cwd).chain(project_dirs.iter().cloned());
    if protected.into_iter().any(|p| p.starts_with(&abs)) {
        return Err(user(format!(
            "Failing build: build-dir '{build_dir}' is or contains the current working directory, the template's directory or the base directory, and the build-dir contents is first removed, which would delete them. This is not supported, please remove the '--build-dir' option from the command to allow the build artifacts to be placed in the directory your template is in, or choose a directory outside the project."
        )));
    }
    let fail = |e: std::io::Error| {
        user(format!(
            "Unable to use build dir {build_dir}. Reason: {}",
            sam_common::error::py_oserror(e, &abs.display().to_string())
        ))
    };
    if abs.is_dir() && std::fs::read_dir(&abs).map_err(fail)?.next().is_some() {
        std::fs::remove_dir_all(&abs).map_err(fail)?;
    }
    std::fs::create_dir_all(&abs).map_err(fail)?;
    Ok(abs)
}

/// An Image definition: build (or load the archive) once, every function gets the tag.
async fn build_image_definition(
    d: &Definition<'_>,
    base_dir: &Path,
    use_buildkit: bool,
    client: &mut Option<sam_local::engine::ContainerClient>,
    images: &mut BTreeMap<String, String>,
) -> Result<(), BuildImageError> {
    let names: Vec<String> = d.functions.iter().map(|f| f.full_path()).collect();
    tracing::info!(
        "Building codeuri: {} runtime: {} architecture: {} functions: {}",
        d.codeuri.display(),
        d.runtime.as_deref().unwrap_or("None"),
        d.architecture,
        names.join(", ")
    );
    let first = d.functions[0];
    let tag = super::build_image::build_lambda_image(
        &first.name,
        d.metadata.as_ref(),
        &d.architecture,
        base_dir,
        use_buildkit,
        client,
    )
    .await?;
    for f in &d.functions {
        images.insert(f.full_path(), tag.clone());
    }
    Ok(())
}

/// `manifest_hash` of `DependencyHashGenerator`: md5 of the workflow's manifest (or
/// `--manifest`) in the code dir; `None` when there is none.
fn manifest_hash(
    inv: &Invocation,
    runtime: Option<&str>,
    build_method: Option<&str>,
    code_dir: &Path,
    base_dir: &Path,
) -> Option<String> {
    let manifest = match inv.str("manifest") {
        Some(m) => PathBuf::from(m),
        // shortcut: uv's hash (manifest + uv.lock) is not ported; uv builds always download.
        None if [build_method, runtime].contains(&Some("python-uv")) => return None,
        None => PathBuf::from(
            workflow_config(runtime, code_dir, base_dir, None)
                .ok()?
                .manifest_name?,
        ),
    };
    let path = code_dir.join(manifest);
    path.is_file()
        .then(|| graph::file_md5(&path).ok())
        .flatten()
}

/// `CachedOrIncrementalBuildStrategyWrapper.build_single_function_definition` (or the default
/// strategy without `--cached`).
fn build_definition_with(
    inv: &Invocation,
    st: &Strategy,
    entry: &mut graph::FunctionEntry,
    d: &Definition,
    build_dir: &Path,
    base_dir: &Path,
    artifacts: &mut BTreeMap<String, PathBuf>,
) -> Result<(), String> {
    if !st.cached {
        return build_definition(inv, st, d, build_dir, base_dir, artifacts, None);
    }
    let resources = entry.functions.join(", ");
    let specified = d
        .metadata
        .as_ref()
        .and_then(|m| m.get("BuildMethod"))
        .and_then(Value::as_str);
    if graph::incremental_supported(st.container.is_some(), d.runtime.as_deref()) {
        let mh = manifest_hash(inv, d.runtime.as_deref(), specified, &d.codeuri, base_dir);
        let dependencies_dir = entry.dependencies_dir();
        let download_dependencies =
            graph::check_manifest(mh, &mut entry.manifest_hash, &dependencies_dir, &resources);
        entry.download_dependencies = download_dependencies;
        let deps = graph::DepsOptions {
            dependencies_dir,
            download_dependencies,
        };
        return build_definition(inv, st, d, build_dir, base_dir, artifacts, Some(deps));
    }
    let dests: Vec<PathBuf> = d
        .functions
        .iter()
        .map(|f| function_build_dir(build_dir, f))
        .collect();
    let deps = graph::DepsOptions {
        dependencies_dir: entry.dependencies_dir(),
        download_dependencies: true,
    };
    let hit = graph::cached_build(
        "functions",
        &resources,
        &d.codeuri,
        &st.cache_dir,
        &entry.uuid,
        &mut entry.source_hash,
        &dests,
        || build_definition(inv, st, d, build_dir, base_dir, artifacts, Some(deps)),
    )?;
    if hit {
        for f in &d.functions {
            artifacts.insert(f.full_path(), function_build_dir(build_dir, f));
        }
    }
    Ok(())
}

/// The same for one layer.
#[allow(clippy::too_many_arguments)]
fn build_layer_with(
    inv: &Invocation,
    st: &Strategy,
    entry: &mut graph::LayerEntry,
    l: &Layer,
    env_vars: &Map<String, Value>,
    build_dir: &Path,
    base_dir: &Path,
    artifacts: &mut BTreeMap<String, PathBuf>,
) -> Result<(), String> {
    if !st.cached {
        return build_layer(inv, st, l, env_vars, build_dir, base_dir, artifacts, None);
    }
    let resources = entry.layer.clone().unwrap_or_default();
    let code_dir = resolve_codeuri(base_dir, &l.codeuri);
    let method = l.build_method.as_deref();
    if graph::incremental_supported(st.container.is_some(), method) {
        let mh = manifest_hash(inv, method, method, &code_dir, base_dir);
        let dependencies_dir = entry.dependencies_dir();
        let download_dependencies =
            graph::check_manifest(mh, &mut entry.manifest_hash, &dependencies_dir, &resources);
        let deps = graph::DepsOptions {
            dependencies_dir,
            download_dependencies,
        };
        return build_layer(
            inv,
            st,
            l,
            env_vars,
            build_dir,
            base_dir,
            artifacts,
            Some(deps),
        );
    }
    let dests = vec![l.build_dir(build_dir)];
    let deps = graph::DepsOptions {
        dependencies_dir: entry.dependencies_dir(),
        download_dependencies: true,
    };
    let hit = graph::cached_build(
        "layers",
        &resources,
        &code_dir,
        &st.cache_dir,
        &entry.uuid,
        &mut entry.source_hash,
        &dests,
        || {
            build_layer(
                inv,
                st,
                l,
                env_vars,
                build_dir,
                base_dir,
                artifacts,
                Some(deps),
            )
        },
    )?;
    if hit {
        artifacts.insert(l.full_path(), l.build_dir(build_dir));
    }
    Ok(())
}

/// Builds one definition into `build_dir/<first function>` and copies it to the others.
fn build_definition(
    inv: &Invocation,
    st: &Strategy,
    d: &Definition,
    build_dir: &Path,
    base_dir: &Path,
    artifacts: &mut BTreeMap<String, PathBuf>,
    deps: Option<graph::DepsOptions>,
) -> Result<(), String> {
    let names: Vec<String> = d.functions.iter().map(|f| f.full_path()).collect();
    tracing::info!(
        "Building codeuri: {} runtime: {} architecture: {} functions: {}",
        d.shown_codeuri,
        d.runtime.as_deref().unwrap_or("None"),
        d.architecture,
        names.join(", ")
    );
    let specified = d
        .metadata
        .as_ref()
        .and_then(|m| m.get("BuildMethod"))
        .and_then(Value::as_str);
    let config = workflow_config(d.runtime.as_deref(), &d.codeuri, base_dir, specified)?;
    let first = d.functions[0];
    let artifacts_dir = function_build_dir(build_dir, first);
    // `specified_workflow` names the runtime for `custom` / build-method builds.
    let runtime = match (d.runtime.as_deref(), specified) {
        (Some("custom") | None, Some(s)) if by_runtime(s).is_some() => Some(s.to_owned()),
        (rt, _) => rt.map(str::to_owned),
    };
    let options = build_options(
        &first.name,
        config,
        d.handler.as_deref(),
        d.metadata.as_ref(),
    );
    if st.container.is_some()
        && d.runtime.as_deref() == Some("custom")
        && specified == Some("makefile")
        && st
            .container
            .as_ref()
            .and_then(|c| c.image_for(&first.name))
            .is_none()
    {
        return Err("Runtime 'custom' with Metadata.BuildMethod makefile has no default build image for --use-container. Supply one with --build-image".into());
    }
    let extras = BuildExtras {
        name: &first.name,
        env_vars: &d.env_vars,
        specified_workflow: specified,
        deps,
        metadata: d.metadata.as_ref(),
    };
    run_builder(
        inv,
        st,
        config,
        &d.codeuri,
        &artifacts_dir,
        base_dir,
        runtime,
        &d.architecture,
        options,
        false,
        extras,
    )?;
    for f in &d.functions {
        let dest = function_build_dir(build_dir, f);
        if dest != artifacts_dir {
            copy_tree(&artifacts_dir, &dest).map_err(|e| e.to_string())?;
        }
        artifacts.insert(f.full_path(), dest);
    }
    Ok(())
}

/// `DefaultBuildStrategy._do_build_single_layer_definition` + `ApplicationBuilder._build_layer`
/// (in process).
#[allow(clippy::too_many_arguments)]
fn build_layer(
    inv: &Invocation,
    st: &Strategy,
    l: &Layer,
    env_vars: &Map<String, Value>,
    build_dir: &Path,
    base_dir: &Path,
    artifacts: &mut BTreeMap<String, PathBuf>,
    deps: Option<graph::DepsOptions>,
) -> Result<(), String> {
    tracing::info!("Building layer '{}'", l.full_path());
    let build_method = l.build_method.as_deref().ok_or_else(|| {
        format!(
            "Layer {} cannot be build without BuildMethod. Please provide BuildMethod in Metadata.",
            l.full_path()
        )
    })?;
    if build_method == "makefile" && !["x86_64", "arm64"].contains(&l.build_architecture.as_str()) {
        tracing::warn!(
            "WARNING: `{}` in Layer `{}` is not a valid architecture.",
            l.build_architecture,
            l.name
        );
    }
    let compatible = l
        .compatible_architectures
        .clone()
        .unwrap_or_else(|| vec!["x86_64".into()]);
    if !compatible.contains(&l.build_architecture) {
        tracing::warn!(
            "WARNING: Layer '{}' has BuildArchitecture {}, which is not listed in CompatibleArchitectures",
            l.name,
            l.build_architecture
        );
    }
    let artifact_dir = l.build_dir(build_dir);
    let code_dir = resolve_codeuri(base_dir, &l.codeuri);
    let config = workflow_config(None, &code_dir, base_dir, Some(build_method))?;
    let subfolder = layer_subfolder(build_method)?;
    let mut runtime = build_method.to_owned();
    if build_method == "python-uv" {
        // uv needs a Python runtime to pick the target version.
        runtime = l
            .compatible_runtimes
            .as_ref()
            .and_then(|r| r.first())
            .cloned()
            .ok_or_else(|| {
                format!(
                    "Layer '{}' with BuildMethod python-uv requires CompatibleRuntimes",
                    l.name
                )
            })?;
    }
    // Only uv layers take dependency-manager-specific options; esbuild options never apply.
    let options = build_options_for(
        &l.name,
        config,
        None,
        l.metadata.as_ref(),
        config.dependency_manager == Some("uv"),
    );
    if st.container.is_some() && config.language == "provided" {
        tracing::warn!(
            "For container layer build, first compatible runtime is chosen as build target for container."
        );
        runtime = l
            .compatible_runtimes
            .as_ref()
            .and_then(|r| r.first())
            .cloned()
            .unwrap_or_else(|| config.language.to_owned());
    }
    let artifact_subdir = if subfolder.is_empty() {
        artifact_dir.clone()
    } else {
        artifact_dir.join(subfolder)
    };
    let extras = BuildExtras {
        name: &l.name,
        env_vars,
        specified_workflow: Some(build_method),
        deps,
        metadata: l.metadata.as_ref(),
    };
    run_builder(
        inv,
        st,
        config,
        &code_dir,
        &artifact_subdir,
        base_dir,
        Some(runtime),
        &l.build_architecture,
        options,
        true,
        extras,
    )?;
    artifacts.insert(l.full_path(), artifact_dir);
    Ok(())
}

/// `ApplicationBuilder._build_function_in_process`.
#[allow(clippy::too_many_arguments)]
fn run_builder(
    inv: &Invocation,
    st: &Strategy,
    config: Config,
    code_dir: &Path,
    artifacts_dir: &Path,
    base_dir: &Path,
    runtime: Option<String>,
    architecture: &str,
    options: Option<Map<String, Value>>,
    is_building_layer: bool,
    extras: BuildExtras,
) -> Result<(), String> {
    let meta = |k: &str| {
        extras
            .metadata
            .filter(|_| config.language == "provided")
            .and_then(|m| m.get(k))
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(|v| resolve(&base_dir.join(v)))
    };
    // `ProjectRootDirectory` replaces the code dir and `ContextPath` holds the Makefile.
    let project_root = meta("ProjectRootDirectory");
    let code_dir = project_root.as_deref().unwrap_or(code_dir);
    let manifest = match inv.str("manifest") {
        Some(m) => common::abspath(Path::new(m)),
        None => meta("ContextPath")
            .as_deref()
            .unwrap_or(code_dir)
            .join(config.manifest_name.unwrap_or_default()),
    };
    // `osutils.mkdir_temp()` -> `tempfile.mkdtemp()`: `<TMPDIR>/tmp` + 8 random characters.
    // The name reaches logs (python-uv) and debug info (go), so keep Python's shape.
    let scratch = tempfile::Builder::new()
        .prefix("tmp")
        .rand_bytes(8)
        .tempdir()
        .map_err(|e| e.to_string())?;
    // `_get_working_directory_path`: a `WorkingDirectory` inside the source moves into the
    // scratch dir the source is copied to.
    let mut options = options;
    if let Some(wd) = meta("WorkingDirectory") {
        let scratch_dir = match st.container {
            Some(_) => PathBuf::from(container::CONTAINER_SCRATCH_DIR),
            None => scratch.path().to_path_buf(),
        };
        let wd = match wd.strip_prefix(normpath(code_dir)) {
            Ok(rel) => normpath(&scratch_dir.join(rel)),
            Err(_) => wd,
        };
        options.get_or_insert_with(Map::new).insert(
            "working_directory".into(),
            Value::String(wd.display().to_string()),
        );
    }
    if let Some(c) = &st.container {
        // `_build_function_on_container` / the container branch of `_build_layer`.
        let mode = std::env::var("SAM_BUILD_MODE")
            .ok()
            .filter(|m| m == "debug");
        let build = container::ContainerBuild {
            client: &c.client,
            language: config.language,
            dependency_manager: config.dependency_manager,
            source_dir: code_dir,
            manifest_path: &manifest,
            runtime: runtime.as_deref().unwrap_or_default(),
            architecture,
            specified_workflow: extras.specified_workflow.filter(|w| *w == "dotnet7"),
            options,
            executable_search_paths: config
                .search_code_dirs
                .then(|| vec![code_dir.to_path_buf(), base_dir.to_path_buf()]),
            mode,
            env_vars: extras.env_vars.clone(),
            image: c.image_for(extras.name),
            is_building_layer,
            build_in_source: Some(inv.flag("build_in_source")),
            mount_with_write: c.mount_with_write,
            build_dir: &common::abspath(Path::new(
                inv.str("build_dir").unwrap_or(DEFAULT_BUILD_DIR),
            )),
            mount_symlinks: c.mount_symlinks,
            artifacts_dir,
            skip_pull_image: c.skip_pull_image,
            docker_network: c.docker_network.as_deref(),
        };
        return container::block_on(build.run());
    }
    let mut params = BuildParams::new(code_dir, artifacts_dir, scratch.path(), manifest);
    if let Some(d) = extras.deps {
        params.dependencies_dir = Some(d.dependencies_dir);
        params.download_dependencies = d.download_dependencies;
    }
    // `combine_dependencies=not create_auto_dependency_layer` (sync's dependency layer
    // build). shortcut: Web Functions are not exempted as upstream does.
    if !is_building_layer && std::env::var_os("SAM_RS_SYNC_ADL_STACK").is_some() {
        params.combine_dependencies = false;
    }
    params.runtime = runtime;
    params.architecture = architecture.to_owned();
    params.options = options;
    params.is_building_layer = is_building_layer;
    params.mode = std::env::var("SAM_BUILD_MODE")
        .ok()
        .filter(|m| m == "debug");
    if config.search_code_dirs {
        params.executable_search_paths = Some(vec![code_dir.to_path_buf(), base_dir.to_path_buf()]);
    }
    // click's `--build-in-source/--no-build-in-source` flag always passes a bool (False when
    // absent), so workflows that build in source by default warn about the False value.
    params.build_in_source = Some(inv.flag("build_in_source"));
    let builder = LambdaBuilder::new(config.language, config.dependency_manager, None)
        .map_err(|e| e.to_string())?;
    builder.build(params).map_err(|e| e.to_string())?;
    Ok(())
}

/// `ApplicationBuilder._get_build_options` (go, provided, nodejs, esbuild, rust, python).
fn build_options(
    function_name: &str,
    config: Config,
    handler: Option<&str>,
    metadata: Option<&Value>,
) -> Option<Map<String, Value>> {
    build_options_for(function_name, config, handler, metadata, true)
}

/// `_get_build_options`; `pass_dependency_manager` is false for non-uv layers, which upstream
/// calls with `dependency_manager=None`.
fn build_options_for(
    function_name: &str,
    config: Config,
    handler: Option<&str>,
    metadata: Option<&Value>,
    pass_dependency_manager: bool,
) -> Option<Map<String, Value>> {
    let props = metadata
        .and_then(|m| m.get("BuildProperties"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if pass_dependency_manager
        && config.dependency_manager == Some("npm-esbuild")
        && metadata.is_some()
    {
        let mut out: Map<String, Value> = props
            .iter()
            .map(|(k, v)| (snake_case(k), v.clone()))
            .collect();
        if let (Some(h), false) = (handler, props.contains_key("EntryPoints")) {
            let entry = h.split('.').next().unwrap_or(h);
            out.insert("entry_points".into(), json!([entry]));
        }
        return Some(out);
    }
    let mut options = match config.language {
        "go" => json!({"artifact_executable_name": handler,
            "trim_go_path": props.get("TrimGoPath").cloned().unwrap_or(Value::Bool(false))}),
        "provided" => json!({"build_logical_id": function_name}),
        "nodejs" => {
            json!({"use_npm_ci": props.get("UseNpmCi").cloned().unwrap_or(Value::Bool(false))})
        }
        _ => Value::Null,
    };
    if config.language == "rust" {
        if let Some(b) = props.get("Binary") {
            options = json!({"artifact_executable_name": b});
        }
    }
    options.as_object().cloned()
}

/// `ResourceMetadataNormalizer.normalize_build_properties`' key conversion.
fn snake_case(k: &str) -> String {
    let mut out = String::new();
    for (i, c) in k.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Set by `sam sync` on its build child: where the build writes its `ApplicationBuildResult`
/// (see [`write_sync_build_result`]). Nothing else reads it.
pub(crate) const SYNC_BUILD_RESULT_ENV: &str = "SAM_RS_SYNC_BUILD_RESULT";

/// `ApplicationBuildResult` for the sync flows, as JSON: `artifacts` (a Zip function's or
/// layer's folder, an Image function's image tag) and the build graph's first function
/// definition's `dependencies_dir` / `download_dependencies` (what
/// `AutoDependencyLayerParentSyncFlow` reads as `get_function_build_definitions()[0]`).
fn write_sync_build_result(
    path: &Path,
    artifacts: &BTreeMap<String, PathBuf>,
    images: &BTreeMap<String, String>,
    bg: &graph::BuildGraph,
) -> CmdResult {
    let mut out: Map<String, Value> = artifacts
        .iter()
        .map(|(k, v)| (k.clone(), json!(common::abspath(v).display().to_string())))
        .collect();
    out.extend(images.iter().map(|(k, v)| (k.clone(), json!(v))));
    let first = bg.functions.first().map(|e| {
        json!({"dependencies_dir": e.dependencies_dir().display().to_string(),
            "download_dependencies": e.download_dependencies})
    });
    let doc = json!({"artifacts": out, "first_function": first});
    std::fs::write(path, doc.to_string())?;
    Ok(())
}

/// `ApplicationBuilder.update_template` then `move_template`: each built resource gets the
/// normalized metadata (`SamResourceId`, ...) and its code path pointed at its artifact dir
/// relative to the original template dir; then every local path in the template is rebased
/// from the template dir to the output dir (`_update_relative_paths`). A Language
/// Extensions stack writes its original `Fn::ForEach` form instead, with the artifact paths
/// merged back (`_get_template_for_output`).
fn write_template(
    stack: &Stack,
    out: &Path,
    artifacts: &BTreeMap<String, PathBuf>,
    images: &BTreeMap<String, String>,
    stack_outputs: &BTreeMap<String, PathBuf>,
    adl: Option<(&str, &[sam_deploy::sync_flows::adl::AdlFunction], &Path)>,
) -> CmdResult {
    let stack_path = stack.stack_path();
    let template = Path::new(&stack.location);
    let mut doc = stack.template.clone();
    let original_dir = template
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(common::cwd);
    let original_dir = original_dir.canonicalize().unwrap_or(original_dir);
    let out_dir = out.parent().unwrap_or(Path::new("."));

    // `stack.resources`: the template run through `ResourceMetadataNormalizer.normalize`. The
    // intrinsic resolver rebuilds every mapping as a plain dict, so the cloned metadata is
    // dumped with sorted keys (`yaml.dump(sort_keys=True)` for non-OrderedDicts).
    let mut normalized = doc.as_object().cloned().unwrap_or_default();
    sam_deploy::exporter::normalize(
        &mut normalized,
        false,
        &common::cwd().display().to_string(),
        &sam_common::console::Console::capture(Vec::new()),
    );
    if let Some(resources) = doc.get_mut("Resources").and_then(Value::as_object_mut) {
        for (id, r) in resources.iter_mut() {
            // `ResourceMetadataNormalizer.get_resource_id` then `get_full_path`.
            let iac_id = r
                .get("Metadata")
                .and_then(|m| m.get("SamResourceId"))
                .and_then(Value::as_str)
                .unwrap_or(id);
            let fp = providers::full_path(&stack_path, iac_id);
            let image = images.get(&fp);
            let child = stack_outputs.get(&fp).filter(|_| !fp.is_empty());
            let Some(dir) = artifacts
                .get(&fp)
                .map(PathBuf::as_path)
                .or(image.map(|_| Path::new("")))
                .or(child.map(PathBuf::as_path))
            else {
                // Not built and not a local nested stack: no path to update.
                continue;
            };
            let Some(r) = r.as_object_mut() else { continue };
            if let Some(meta) = normalized
                .get("Resources")
                .and_then(|rs| rs.get(id))
                .and_then(|n| n.get("Metadata"))
                .filter(|m| truthy(m))
            {
                r.insert("Metadata".into(), sorted_keys(meta));
            }
            let ty = r
                .get("Type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let props = r
                .entry("Properties")
                .or_insert_with(|| Value::Object(Map::new()));
            let Some(p) = props.as_object_mut() else {
                continue;
            };
            if let Some(tag) = image {
                // The provider's metadata carries `DockerContext` resolved against the
                // template dir (`normalize_resource_path`), and that is what is written.
                if let Some(Value::Object(m)) = r.get_mut("Metadata") {
                    if let Some(Value::String(dc)) = m.get("DockerContext").cloned() {
                        if !Path::new(&dc).is_absolute() {
                            let abs = normpath(&original_dir.join(&dc));
                            m.insert(
                                "DockerContext".into(),
                                Value::String(abs.display().to_string()),
                            );
                        }
                    }
                }
                let Some(p) = r.get_mut("Properties").and_then(Value::as_object_mut) else {
                    continue;
                };
                // `_update_built_resource` for Image functions.
                match ty.as_str() {
                    "AWS::Serverless::Function" => {
                        p.insert("ImageUri".into(), Value::String(tag.clone()));
                    }
                    "AWS::Lambda::Function" => {
                        p.insert("Code".into(), json!({"ImageUri": tag}));
                    }
                    _ => {}
                }
                continue;
            }
            let dir = resolve(dir);
            let store = Value::String(relpath_from(&dir, &original_dir));
            if child.is_some() && !artifacts.contains_key(&fp) {
                // `update_template`'s `is_stack` branch.
                let key = match ty.as_str() {
                    providers::AWS_SERVERLESS_APPLICATION => "Location",
                    providers::AWS_CLOUDFORMATION_STACK => "TemplateURL",
                    _ => continue,
                };
                p.insert(key.into(), store);
                continue;
            }
            let zip = p
                .get("PackageType")
                .and_then(Value::as_str)
                .unwrap_or("Zip")
                == "Zip";
            // `_update_built_resource` (Zip functions and layers).
            let key = match ty.as_str() {
                "AWS::Serverless::Function" if zip => "CodeUri",
                "AWS::Serverless::WebFunction" => "CodeUri",
                "AWS::Lambda::Function" if zip => "Code",
                providers::AWS_LAMBDA_LAYERVERSION => "Content",
                providers::AWS_SERVERLESS_LAYERVERSION => "ContentUri",
                _ => continue,
            };
            p.insert(key.into(), store);
        }
    }
    if let Some((stack_name, functions, build_dir)) = adl {
        let build_dir = common::abspath(build_dir);
        sam_deploy::sync_flows::adl::generate_auto_dependency_layer_stack(
            &mut doc, stack_name, &build_dir, functions,
        )
        .map_err(|e| user(format!("{e:?}")))?;
    }
    if let (Some(Value::Object(original)), Some(modified)) =
        (&stack.original_template, doc.as_object())
    {
        // `build_result.artifacts`: zip artifact dirs and Image function tags.
        let built: BTreeSet<String> = artifacts.keys().chain(images.keys()).cloned().collect();
        let stacks: BTreeSet<String> = stack_outputs.keys().cloned().collect();
        let outputs = cfn_language_extensions::build::BuildOutputs {
            artifacts: &built,
            stack_outputs: &stacks,
            stack_path: &stack_path,
        };
        doc = cfn_language_extensions::build::template_for_output(
            original,
            modified,
            &stack.parameters,
            &outputs,
        )
        .map(Value::Object)
        .map_err(|e| user(e.to_string()))?;
    }
    let new_root = out_dir
        .canonicalize()
        .unwrap_or_else(|_| out_dir.to_path_buf());
    update_relative_paths(&mut doc, &original_dir, &new_root);
    std::fs::write(out, sam_template::pyyaml::dump(&doc))?;
    Ok(())
}

/// `pathlib.Path.resolve()` (non-strict): symlinks resolved on the longest existing prefix.
fn resolve(p: &Path) -> PathBuf {
    let abs = normpath(&common::abspath(p));
    let mut head = abs.clone();
    let mut tail = Vec::new();
    loop {
        if let Ok(c) = head.canonicalize() {
            return tail.iter().rev().fold(c, |acc: PathBuf, n| acc.join(n));
        }
        match (head.file_name().map(ToOwned::to_owned), head.parent()) {
            (Some(n), Some(parent)) => {
                tail.push(n);
                head = parent.to_path_buf();
            }
            _ => return abs,
        }
    }
}

/// A deep copy with every mapping's keys sorted, as PyYAML dumps a plain `dict`.
fn sorted_keys(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sorted_keys(&m[k])))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(sorted_keys).collect()),
        other => other.clone(),
    }
}

/// `RESOURCES_WITH_LOCAL_PATHS` (`samcli/lib/utils/resources.py`).
const RESOURCES_WITH_LOCAL_PATHS: &[(&str, &[&str])] = &[
    ("AWS::Serverless::GraphQLApi", &["SchemaUri", "CodeUri"]),
    ("AWS::Serverless::Function", &["CodeUri"]),
    ("AWS::Serverless::WebFunction", &["CodeUri"]),
    ("AWS::Serverless::Api", &["DefinitionUri"]),
    ("AWS::Serverless::HttpApi", &["DefinitionUri"]),
    ("AWS::Serverless::StateMachine", &["DefinitionUri"]),
    ("AWS::AppSync::GraphQLSchema", &["DefinitionS3Location"]),
    (
        "AWS::AppSync::Resolver",
        &[
            "RequestMappingTemplateS3Location",
            "ResponseMappingTemplateS3Location",
            "CodeS3Location",
        ],
    ),
    (
        "AWS::AppSync::FunctionConfiguration",
        &[
            "RequestMappingTemplateS3Location",
            "ResponseMappingTemplateS3Location",
            "CodeS3Location",
        ],
    ),
    ("AWS::Lambda::Function", &["Code"]),
    ("AWS::ApiGateway::RestApi", &["BodyS3Location"]),
    ("AWS::ApiGatewayV2::Api", &["BodyS3Location"]),
    (
        "AWS::ElasticBeanstalk::ApplicationVersion",
        &["SourceBundle"],
    ),
    ("AWS::CloudFormation::ModuleVersion", &["ModulePackage"]),
    (
        "AWS::CloudFormation::ResourceVersion",
        &["SchemaHandlerPackage"],
    ),
    ("AWS::CloudFormation::Stack", &["TemplateURL"]),
    ("AWS::CloudFormation::StackSet", &["TemplateURL"]),
    ("AWS::Serverless::Application", &["Location"]),
    ("AWS::Lambda::LayerVersion", &["Content"]),
    ("AWS::Serverless::LayerVersion", &["ContentUri"]),
    ("AWS::Serverless::MicrovmImage", &["CodeUri"]),
    (
        "AWS::Lambda::MicrovmImage",
        &["CodeArtifact", "CodeArtifact.Uri"],
    ),
    ("AWS::Glue::Job", &["Command.ScriptLocation"]),
    (
        "AWS::StepFunctions::StateMachine",
        &["DefinitionS3Location"],
    ),
];

/// `METADATA_WITH_LOCAL_PATHS`.
const METADATA_WITH_LOCAL_PATHS: &[(&str, &[&str])] = &[(
    "AWS::ServerlessRepo::Application",
    &["LicenseUrl", "ReadmeUrl"],
)];

/// `_resolve_relative_to`: a relative path (relative to `original_root`) re-expressed relative
/// to `new_root`; `None` for non-strings, S3/HTTP(S) URIs and absolute paths.
fn resolve_relative_to(path: &Value, original_root: &Path, new_root: &Path) -> Option<String> {
    let p = path.as_str()?;
    if p.starts_with("s3://")
        || p.starts_with("http://")
        || p.starts_with("https://")
        || Path::new(p).is_absolute()
    {
        return None;
    }
    let joined = normpath(&original_root.join(p));
    Some(relpath_from(&joined, new_root))
}

/// `os.path.normpath` for an absolute path.
fn normpath(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// jmespath-style dotted lookup (`a.b`).
fn dotted_get<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(v, |cur, k| cur.get(k))
}

/// `set_value_from_jmespath`: sets `a.b`, creating intermediate mappings.
fn dotted_set(v: &mut Value, path: &str, new: Value) {
    let keys: Vec<&str> = path.split('.').collect();
    let mut cur = v;
    for k in &keys[..keys.len() - 1] {
        let Some(m) = cur.as_object_mut() else { return };
        cur = m
            .entry(k.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    if let Some(m) = cur.as_object_mut() {
        m.insert(keys[keys.len() - 1].to_string(), new);
    }
}

/// `graphql_api.find_all_paths_and_values`: every `name` key under `Resolvers` / `Functions`.
fn graphql_paths(name: &str, props: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack: Vec<(&Value, String)> = ["Resolvers", "Functions"]
        .iter()
        .filter_map(|k| props.get(*k).map(|v| (v, format!("{k}."))))
        .collect();
    stack.reverse();
    while let Some((node, path)) = stack.pop() {
        if let Some(m) = node.as_object() {
            for (k, v) in m {
                if k == name {
                    out.push(format!("{path}{k}"));
                } else if v.is_object() {
                    stack.push((v, format!("{path}{k}.")));
                }
            }
        }
    }
    out
}

/// `_update_relative_paths`.
fn update_relative_paths(doc: &mut Value, original_root: &Path, new_root: &Path) {
    if let Some(meta) = doc.get_mut("Metadata").and_then(Value::as_object_mut) {
        for (ty, props) in meta.iter_mut() {
            let Some((_, names)) = METADATA_WITH_LOCAL_PATHS.iter().find(|(t, _)| t == ty) else {
                continue;
            };
            for name in *names {
                let updated = props
                    .get(*name)
                    .and_then(|p| resolve_relative_to(p, original_root, new_root));
                if let (Some(u), Some(m)) = (updated, props.as_object_mut()) {
                    m.insert((*name).to_owned(), Value::String(u));
                }
            }
        }
    }
    if let Some(resources) = doc.get_mut("Resources").and_then(Value::as_object_mut) {
        for (key, r) in resources.iter_mut() {
            if key.starts_with("Fn::ForEach::") {
                le_build::update_foreach_relative_paths(r, &mut |body| {
                    update_resource_relative_paths(body, original_root, new_root)
                });
            } else if r.is_object() {
                update_resource_relative_paths(r, original_root, new_root);
            }
        }
    }
    le_build::update_sam_mappings_relative_paths(doc, |v| {
        resolve_relative_to(v, original_root, new_root)
    });
    update_aws_include_relative_path(doc, original_root, new_root);
}

/// `_update_resource_relative_paths`.
fn update_resource_relative_paths(r: &mut Value, original_root: &Path, new_root: &Path) {
    let ty = r
        .get("Type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let Some((_, names)) = RESOURCES_WITH_LOCAL_PATHS.iter().find(|(t, _)| *t == ty) else {
        return;
    };
    let empty = Value::Object(Map::new());
    for name in *names {
        let props = r.get("Properties").unwrap_or(&empty);
        let is_fn = ty == "AWS::Serverless::Function" || ty == "AWS::Lambda::Function";
        if is_fn && props.get("PackageType").and_then(Value::as_str) == Some("Image") {
            let Some(image) = props.get("ImageUri").filter(|v| truthy(v)) else {
                continue;
            };
            match resolve_relative_to(image, original_root, new_root) {
                // `pathlib.Path(resolved).is_file()`: relative to the process cwd, as upstream.
                Some(p) if Path::new(&p).is_file() => {}
                _ => continue,
            }
        }
        let mut updates: Vec<(String, String)> = Vec::new();
        if ty == "AWS::Serverless::GraphQLApi" && *name == "CodeUri" {
            for path in graphql_paths(name, props) {
                if let Some(u) = dotted_get(props, &path)
                    .and_then(|v| resolve_relative_to(v, original_root, new_root))
                {
                    updates.push((path, u));
                }
            }
        }
        if let Some(u) =
            dotted_get(props, name).and_then(|v| resolve_relative_to(v, original_root, new_root))
        {
            updates.push(((*name).to_owned(), u));
        }
        if updates.is_empty() {
            continue;
        }
        // `resource.get("Properties", {})` is a detached dict when absent, so only an existing
        // Properties mapping is written.
        if let Some(p) = r.get_mut("Properties") {
            for (path, u) in updates {
                dotted_set(p, &path, Value::String(u));
            }
        }
    }
    let updated = r
        .get("Metadata")
        .and_then(|m| m.get("aws:asset:path"))
        .and_then(|p| resolve_relative_to(p, original_root, new_root));
    if let (Some(u), Some(m)) = (
        updated,
        r.get_mut("Metadata").and_then(Value::as_object_mut),
    ) {
        m.insert("aws:asset:path".into(), Value::String(u));
    }
}

/// `_update_aws_include_relative_path`: `Fn::Transform: {Name: AWS::Include}` anywhere.
fn update_aws_include_relative_path(v: &mut Value, original_root: &Path, new_root: &Path) {
    let Some(m) = v.as_object_mut() else { return };
    for (k, val) in m.iter_mut() {
        if k == "Fn::Transform" {
            if val.get("Name").and_then(Value::as_str) == Some("AWS::Include") {
                let updated = val
                    .get("Parameters")
                    .and_then(|p| p.get("Location"))
                    .and_then(|l| resolve_relative_to(l, original_root, new_root));
                if let Some(u) = updated {
                    if let Some(p) = val.get_mut("Parameters").and_then(Value::as_object_mut) {
                        p.insert("Location".into(), Value::String(u));
                    }
                }
            }
        } else if val.is_object() {
            update_aws_include_relative_path(val, original_root, new_root);
        } else if let Some(items) = val.as_array_mut() {
            for item in items {
                if item.is_object() {
                    update_aws_include_relative_path(item, original_root, new_root);
                }
            }
        }
    }
}

/// `_gen_success_msg`.
fn success_message(
    artifacts_dir: &str,
    template: &str,
    is_default: bool,
    hook_name: Option<&str>,
) -> String {
    let mut invoke = "Invoke Function: sam local invoke".to_owned();
    let mut deploy = "Deploy: sam deploy --guided".to_owned();
    if !is_default && hook_name.is_none() {
        invoke.push_str(&format!(" -t {template}"));
        deploy.push_str(&format!(" --template-file {template}"));
    }
    let commands = match hook_name {
        // A hook build suggests the hooked local commands only.
        Some(h) => vec![
            format!("{invoke} --hook-name {h}"),
            format!("Emulate local Lambda functions: sam local start-lambda --hook-name {h}"),
        ],
        None => vec![
            "Validate SAM template: sam validate".to_owned(),
            invoke,
            "Test Function in the Cloud: sam sync --stack-name {{stack-name}} --watch".to_owned(),
            deploy,
        ],
    };
    format!(
        "\nBuilt Artifacts  : {artifacts_dir}\nBuilt Template   : {template}\n\nCommands you can use next\n=========================\n[*] {}",
        commands.join("\n[*] ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_selection_follows_upstream() {
        let d = Path::new("/nonexistent");
        assert_eq!(
            workflow_config(Some("python3.13"), d, d, None),
            Ok(PYTHON_PIP)
        );
        assert_eq!(
            workflow_config(Some("nodejs22.x"), d, d, Some("esbuild")),
            Ok(NODEJS_ESBUILD)
        );
        assert_eq!(
            workflow_config(Some("provided.al2023"), d, d, Some("makefile")),
            Ok(PROVIDED_MAKE)
        );
        assert_eq!(
            workflow_config(Some("cobol"), d, d, None),
            Err("'cobol' runtime is not supported".into())
        );
        assert!(workflow_config(Some("java21"), d, d, None).is_err());
    }

    #[test]
    fn relpaths_and_success_text() {
        assert_eq!(relpath_from(Path::new("/a/b/c"), Path::new("/a/b")), "c");
        assert_eq!(relpath_from(Path::new("/a/x"), Path::new("/a/b")), "../x");
        assert!(
            success_message(".aws-sam/build", ".aws-sam/build/template.yaml", true, None)
                .ends_with("[*] Deploy: sam deploy --guided")
        );
        assert_eq!(snake_case("EntryPoints"), "entry_points");
    }

    #[test]
    fn layer_subfolders_follow_upstream() {
        assert_eq!(layer_subfolder("python3.12"), Ok("python"));
        assert_eq!(layer_subfolder("python-uv"), Ok("python"));
        assert_eq!(layer_subfolder("nodejs22.x"), Ok("nodejs"));
        assert_eq!(layer_subfolder("ruby3.3"), Ok("ruby/lib"));
        assert_eq!(layer_subfolder("java21"), Ok("java"));
        assert_eq!(layer_subfolder("dotnet8"), Ok("dotnet"));
        assert_eq!(layer_subfolder("makefile"), Ok(""));
        assert_eq!(
            layer_subfolder("go1.x"),
            Err("'go1.x' runtime is not supported for layers".into())
        );
    }

    #[test]
    fn resolve_relative_to_rebases_only_relative_paths() {
        let (o, n) = (Path::new("/p"), Path::new("/p/.aws-sam/build"));
        let r = |v: Value| resolve_relative_to(&v, o, n);
        assert_eq!(
            r(json!("api/openapi.yaml")).as_deref(),
            Some("../../api/openapi.yaml")
        );
        assert_eq!(r(json!("hello/")).as_deref(), Some("../../hello"));
        assert_eq!(r(json!(".aws-sam/build/F")).as_deref(), Some("F"));
        assert_eq!(r(json!("s3://b/k")), None);
        assert_eq!(r(json!("https://x/y")), None);
        assert_eq!(r(json!("/abs/x")), None);
        assert_eq!(r(json!({"Bucket": "b"})), None);
    }

    #[test]
    fn relative_paths_cover_dotted_graphql_include_and_foreach() {
        let mut t = json!({
            "Metadata": {"AWS::ServerlessRepo::Application": {"LicenseUrl": "LICENSE"}},
            "Resources": {
                "J": {"Type": "AWS::Glue::Job", "Properties": {"Command": {"ScriptLocation": "s.py"}}},
                "G": {"Type": "AWS::Serverless::GraphQLApi", "Properties": {"SchemaUri": "s.graphql",
                    "Resolvers": {"Query": {"r": {"CodeUri": "r.js"}}}}},
                "F": {"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": "s3://b/k"},
                    "Metadata": {"aws:asset:path": "asset"}},
                "Fn::ForEach::L": ["X", ["a"], {"S${X}": {"Type": "AWS::Serverless::StateMachine",
                    "Properties": {"DefinitionUri": "d.json"}}}],
                "I": {"Fn::Transform": {"Name": "AWS::Include", "Parameters": {"Location": "inc.yaml"}}}
            }
        });
        update_relative_paths(&mut t, Path::new("/p"), Path::new("/p/b"));
        assert_eq!(
            t["Metadata"]["AWS::ServerlessRepo::Application"]["LicenseUrl"],
            "../LICENSE"
        );
        assert_eq!(
            t["Resources"]["J"]["Properties"]["Command"]["ScriptLocation"],
            "../s.py"
        );
        assert_eq!(
            t["Resources"]["G"]["Properties"]["SchemaUri"],
            "../s.graphql"
        );
        assert_eq!(
            t["Resources"]["G"]["Properties"]["Resolvers"]["Query"]["r"]["CodeUri"],
            "../r.js"
        );
        assert_eq!(t["Resources"]["F"]["Properties"]["CodeUri"], "s3://b/k");
        assert_eq!(
            t["Resources"]["F"]["Metadata"]["aws:asset:path"],
            "../asset"
        );
        assert_eq!(
            t["Resources"]["Fn::ForEach::L"][2]["S${X}"]["Properties"]["DefinitionUri"],
            "../d.json"
        );
        assert_eq!(
            t["Resources"]["I"]["Fn::Transform"]["Parameters"]["Location"],
            "../inc.yaml"
        );
    }

    #[test]
    fn cloned_metadata_is_key_sorted() {
        let m = sorted_keys(
            &json!({"BuildProperties": {"Target": "es2020", "Minify": false,
            "EntryPoints": ["app.ts"]}, "BuildMethod": "esbuild"}),
        );
        let keys: Vec<&String> = m.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["BuildMethod", "BuildProperties"]);
        let inner: Vec<&String> = m["BuildProperties"].as_object().unwrap().keys().collect();
        assert_eq!(inner, ["EntryPoints", "Minify", "Target"]);
    }
}
