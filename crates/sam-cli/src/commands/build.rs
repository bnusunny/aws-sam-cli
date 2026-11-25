//! `sam build` without containers (`samcli/commands/build/{command,build_context}.py`,
//! `samcli/lib/build/{app_builder,workflow_config}.py`): every buildable Zip function of the
//! root stack is built in-process with the `lambda-builders` registry, so a workflow lights
//! up here as soon as that crate registers it.
//!
//! shortcut (wave 1): no `--use-container`, image functions, layers, nested stacks,
//! `--cached`/incremental builds or `--parallel` scheduling (builds run one after another);
//! each is refused or skipped with a message below. Port them with the build graph.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use lambda_builders::{BuildParams, LambdaBuilder};
use sam_local::providers::{self, Function, FunctionProvider, StackOptions};
use serde_json::{json, Map, Value};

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

/// One `FunctionBuildDefinition`: functions that share a build.
struct Definition<'a> {
    codeuri: PathBuf,
    runtime: Option<String>,
    architecture: String,
    handler: Option<String>,
    metadata: Option<Value>,
    functions: Vec<&'a Function>,
}

pub async fn run(inv: &Invocation) -> CmdResult {
    for (flag, what) in [("use_container", "--use-container"), ("cached", "--cached")] {
        if inv.flag(flag) {
            return Err(CmdError::Sam(sam_common::Error::NotImplemented(format!(
                "sam build {what}"
            ))));
        }
    }
    if inv.str("hook_name").is_some() {
        return Err(CmdError::Sam(sam_common::Error::NotImplemented(
            "sam build --hook-name".into(),
        )));
    }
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
    let (stacks, _remote) = providers::get_stacks(
        &template,
        &StackOptions {
            parameter_overrides: common::overrides_map(&overrides),
            global_parameter_overrides: global,
        },
    )
    .map_err(|e| CmdError::Sam(e.into()))?;
    let provider = FunctionProvider::new(stacks).map_err(|e| CmdError::Sam(e.into()))?;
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

    let root_functions: Vec<&Function> = provider
        .functions
        .iter()
        .filter(|f| f.stack_path.is_empty())
        .collect();
    let selected: Vec<&Function> = match &resource {
        Some(id) => {
            let f: Vec<&Function> = root_functions
                .iter()
                .copied()
                .filter(|f| &f.name == id || &f.full_path() == id || &f.functionname == id)
                .collect();
            if f.is_empty() {
                let names: Vec<String> = root_functions
                    .iter()
                    .filter(|f| f.inlinecode.is_none())
                    .map(|f| sam_translator::pyrepr::repr_str(&f.name))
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
            f
        }
        None => root_functions
            .iter()
            .copied()
            .filter(|f| !excludes.contains(&f.name) && is_buildable(f))
            .collect(),
    };
    if selected.iter().any(|f| f.packagetype == "Image") {
        return Err(CmdError::Sam(sam_common::Error::NotImplemented(
            "sam build for PackageType: Image functions".into(),
        )));
    }

    // `_setup_build_dir(build_dir, clean=True)`.
    let build_dir = setup_build_dir(&build_dir_opt, &[template_dir.clone(), base_dir.clone()])?;

    let mut defs: Vec<Definition> = Vec::new();
    for f in &selected {
        let codeuri = resolve_codeuri(&base_dir, f.codeuri.as_deref().unwrap_or("."));
        let architecture = f.architecture().map_err(|e| CmdError::Sam(e.into()))?;
        let metadata = f.metadata.clone().map(|mut m| {
            if let Some(o) = m.as_object_mut() {
                o.remove("SamResourceId");
            }
            m
        });
        match defs.iter_mut().find(|d| {
            d.codeuri == codeuri
                && d.runtime == f.runtime
                && d.architecture == architecture
                && d.handler == f.handler
                && d.metadata == metadata
        }) {
            Some(d) => d.functions.push(f),
            None => defs.push(Definition {
                codeuri,
                runtime: f.runtime.clone(),
                architecture,
                handler: f.handler.clone(),
                metadata,
                functions: vec![f],
            }),
        }
    }

    let mut artifacts: BTreeMap<String, PathBuf> = BTreeMap::new();
    for d in &defs {
        if let Err(msg) = build_definition(inv, d, &build_dir, &base_dir, &mut artifacts) {
            return fail(json_output, msg);
        }
    }

    let out_template = build_dir.join("template.yaml");
    write_template(&template, &out_template, &artifacts)?;
    write_build_toml(&build_dir, &defs)?;

    if json_output {
        let resources: Vec<Value> = selected
            .iter()
            .map(|f| {
                json!({"resource_id": f.full_path(), "type": "function",
                    "runtime": f.runtime, "architecture": f.architecture().unwrap_or_default()})
            })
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
        success_message(&shown_dir, &shown_template, is_default)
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
            sam_deploy::error::py_oserror(e, &abs.display().to_string())
        ))
    };
    if abs.is_dir() && std::fs::read_dir(&abs).map_err(fail)?.next().is_some() {
        std::fs::remove_dir_all(&abs).map_err(fail)?;
    }
    std::fs::create_dir_all(&abs).map_err(fail)?;
    Ok(abs)
}

/// Builds one definition into `build_dir/<first function>` and copies it to the others.
fn build_definition(
    inv: &Invocation,
    d: &Definition,
    build_dir: &Path,
    base_dir: &Path,
    artifacts: &mut BTreeMap<String, PathBuf>,
) -> Result<(), String> {
    let names: Vec<&str> = d.functions.iter().map(|f| f.function_id.as_str()).collect();
    tracing::info!(
        "Building codeuri: {} runtime: {} architecture: {} functions: {}",
        d.codeuri.display(),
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
    let artifacts_dir = build_dir.join(&first.function_id);
    let scratch = tempfile::tempdir().map_err(|e| e.to_string())?;
    let manifest = match inv.str("manifest") {
        Some(m) => common::abspath(Path::new(m)),
        None => d.codeuri.join(config.manifest_name.unwrap_or_default()),
    };
    let mut params = BuildParams::new(&d.codeuri, &artifacts_dir, scratch.path(), manifest);
    // `specified_workflow` names the runtime for `custom` / build-method builds.
    params.runtime = match (d.runtime.as_deref(), specified) {
        (Some("custom") | None, Some(s)) if by_runtime(s).is_some() => Some(s.to_owned()),
        (rt, _) => rt.map(str::to_owned),
    };
    params.architecture = d.architecture.clone();
    params.options = build_options(
        &first.name,
        config,
        d.handler.as_deref(),
        d.metadata.as_ref(),
    );
    params.mode = std::env::var("SAM_BUILD_MODE")
        .ok()
        .filter(|m| m == "debug");
    if config.search_code_dirs {
        params.executable_search_paths = Some(vec![d.codeuri.clone(), base_dir.to_path_buf()]);
    }
    if inv.flag("build_in_source") {
        params.build_in_source = Some(true);
    }
    let builder = LambdaBuilder::new(config.language, config.dependency_manager, None)
        .map_err(|e| e.to_string())?;
    builder.build(params).map_err(|e| e.to_string())?;
    for f in &d.functions {
        let dest = build_dir.join(&f.function_id);
        if dest != artifacts_dir {
            copy_tree(&artifacts_dir, &dest).map_err(|e| e.to_string())?;
        }
        artifacts.insert(f.name.clone(), dest);
    }
    Ok(())
}

/// `ApplicationBuilder._get_build_options` (go, provided, nodejs, esbuild, rust, python).
fn build_options(
    function_name: &str,
    config: Config,
    handler: Option<&str>,
    metadata: Option<&Value>,
) -> Option<Map<String, Value>> {
    let props = metadata
        .and_then(|m| m.get("BuildProperties"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if config.dependency_manager == Some("npm-esbuild") && metadata.is_some() {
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

/// The original template, metadata-normalized (`SamResourceId` on every resource), with
/// each built function's `CodeUri` pointing at its artifact dir relative to the output.
fn write_template(template: &Path, out: &Path, artifacts: &BTreeMap<String, PathBuf>) -> CmdResult {
    let mut doc = providers::load_template(template).map_err(|e| CmdError::Sam(e.into()))?;
    let out_dir = out.parent().unwrap_or(Path::new("."));
    if let Some(resources) = doc.get_mut("Resources").and_then(Value::as_object_mut) {
        for (id, r) in resources.iter_mut() {
            if id.starts_with("Fn::ForEach::") {
                continue;
            }
            let Some(r) = r.as_object_mut() else { continue };
            let mut meta = match r.get("Metadata") {
                Some(Value::Object(m)) => m.clone(),
                _ => Map::new(),
            };
            if !meta.contains_key("SamResourceId") {
                meta.insert("SamResourceId".into(), Value::String(id.clone()));
            }
            r.insert("Metadata".into(), Value::Object(meta));
            if let Some(dir) = artifacts.get(id) {
                let key = match r.get("Type").and_then(Value::as_str) {
                    Some("AWS::Lambda::Function") => "Code",
                    _ => "CodeUri",
                };
                let props = r
                    .entry("Properties")
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(p) = props.as_object_mut() {
                    p.insert(key.into(), Value::String(relpath_from(dir, out_dir)));
                }
            }
        }
    }
    std::fs::write(out, sam_deploy::pyyaml::dump(&doc))?;
    Ok(())
}

/// `.aws-sam/build.toml` (the build graph), so `sam build --cached` and `sam sync` find the
/// definitions. Keys are random like upstream's UUIDs.
fn write_build_toml(build_dir: &Path, defs: &[Definition]) -> CmdResult {
    let Some(sam_dir) = build_dir.parent() else {
        return Ok(());
    };
    let mut text = String::from("# This file is auto generated by SAM CLI build command\n\n");
    for (i, d) in defs.iter().enumerate() {
        text.push_str(&format!(
            "[function_build_definitions.{}]\n",
            pseudo_uuid(i, &d.codeuri)
        ));
        text.push_str(&format!(
            "codeuri = {}\n",
            toml_str(&d.codeuri.display().to_string())
        ));
        if let Some(rt) = &d.runtime {
            text.push_str(&format!("runtime = {}\n", toml_str(rt)));
        }
        text.push_str(&format!("architecture = {}\n", toml_str(&d.architecture)));
        if let Some(h) = &d.handler {
            text.push_str(&format!("handler = {}\n", toml_str(h)));
        }
        text.push_str("manifest_hash = \"\"\npackagetype = \"Zip\"\n");
        let fns: Vec<String> = d
            .functions
            .iter()
            .map(|f| toml_str(&f.function_id))
            .collect();
        text.push_str(&format!("functions = [{}]\n\n", fns.join(", ")));
    }
    text.push_str("[layer_build_definitions]\n");
    std::fs::write(sam_dir.join("build.toml"), text)?;
    Ok(())
}

fn toml_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

/// A random-looking v4-shaped id (no `uuid` dependency for one string).
fn pseudo_uuid(i: usize, salt: &Path) -> String {
    use sha2::{Digest, Sha256};
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let h = Sha256::digest(format!(
        "{now}-{i}-{}-{}",
        salt.display(),
        std::process::id()
    ));
    let x = hex::encode(&h[..16]);
    format!(
        "{}-{}-4{}-a{}-{}",
        &x[0..8],
        &x[8..12],
        &x[13..16],
        &x[17..20],
        &x[20..32]
    )
}

/// `_gen_success_msg`.
fn success_message(artifacts_dir: &str, template: &str, is_default: bool) -> String {
    let mut invoke = "Invoke Function: sam local invoke".to_owned();
    let mut deploy = "Deploy: sam deploy --guided".to_owned();
    if !is_default {
        invoke.push_str(&format!(" -t {template}"));
        deploy.push_str(&format!(" --template-file {template}"));
    }
    let commands = [
        "Validate SAM template: sam validate".to_owned(),
        invoke,
        "Test Function in the Cloud: sam sync --stack-name {{stack-name}} --watch".to_owned(),
        deploy,
    ];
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
            success_message(".aws-sam/build", ".aws-sam/build/template.yaml", true)
                .ends_with("[*] Deploy: sam deploy --guided")
        );
        assert_eq!(snake_case("EntryPoints"), "entry_points");
    }
}
