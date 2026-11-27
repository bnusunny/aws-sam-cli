//! The interactive `sam init` flow (upstream `samcli/commands/init/{interactive_init_flow,
//! init_flow_helpers}.py` and `InitTemplates.get_preprocessed_manifest`): template source,
//! use case, runtime, package type, dependency manager and starter template from the
//! app-templates manifest, the X-Ray / Application Insights / structured logging questions,
//! the project name, then the summary and the generation.
//!
//! The EventBridge schema template (`isDynamicTemplate`) runs the Schemas flow of
//! [`super::schemas`] (AWS profile / region prompt, registries, schemas, code bindings).

use std::cmp::Ordering;

use serde_json::{json, Map, Value};

use super::super::prompt::{confirm, echo, Prompt};
use super::super::{user, CmdError, CmdResult};
use super::{data, generate_project, is_custom_runtime, runtime_from_image, Failure, GenerateArgs};
use super::{InitTemplates, MANIFEST_FILE_NAME};

/// What `do_interactive` receives from the command line.
pub(super) struct Inputs {
    pub pt_explicit: bool,
    pub package_type: String,
    pub runtime: Option<String>,
    pub architecture: Option<String>,
    pub base_image: Option<String>,
    pub dependency_manager: Option<String>,
    pub output_dir: String,
    pub name: Option<String>,
    pub app_template: Option<String>,
    pub no_input: bool,
    pub tracing: Option<bool>,
    pub application_insights: Option<bool>,
    pub structured_logging: Option<bool>,
}

fn fail(f: Failure) -> CmdError {
    if f.kind == "UsageError" {
        return CmdError::Usage(f.message);
    }
    if f.kind == "NotImplemented" {
        return CmdError::Sam(sam_common::Error::NotImplemented(f.message));
    }
    user(f.message)
}

/// `do_interactive`.
pub(super) fn run(a: Inputs) -> CmdResult {
    let choice = if a.app_template.is_some() {
        "1".to_owned()
    } else {
        echo("Which template source would you like to use?");
        echo("\t1 - AWS Quick Start Templates\n\t2 - Custom Template Location");
        let choices = ["1".to_owned(), "2".to_owned()];
        Prompt::new("Choice")
            .choices(&choices)
            .hide_choices()
            .ask()?
    };
    if choice == "1" {
        from_use_case(a)
    } else {
        from_location(a)
    }
}

/// `_generate_from_location`.
fn from_location(a: Inputs) -> CmdResult {
    let location = Prompt::new("\nTemplate location (git, mercurial, http(s), zip, path)").ask()?;
    echo(&format!(
        "\n-----------------------\nGenerating application:\n-----------------------\nLocation: {location}\nOutput Directory: {}\n    ",
        a.output_dir
    ));
    generate_project(GenerateArgs {
        location: Some(&location),
        package_type: &a.package_type,
        runtime: a.runtime.as_deref(),
        dependency_manager: a.dependency_manager.as_deref(),
        output_dir: &a.output_dir,
        name: a.name.as_deref(),
        no_input: a.no_input,
        extra_context: Map::new(),
        tracing: a.tracing == Some(true),
        application_insights: a.application_insights == Some(true),
        structured_logging: a.structured_logging == Some(true),
    })
    .map_err(fail)?;
    Ok(())
}

fn keys(v: &Value) -> Vec<String> {
    v.as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

/// Python truthiness of a manifest value (missing, empty dict / list / string are falsy).
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

fn image_from_runtime(runtime: &str) -> Option<&'static str> {
    data::LAMBDA_IMAGES_RUNTIMES_MAP
        .iter()
        .find(|(r, _)| *r == runtime)
        .map(|(_, i)| *i)
}

/// `get_provided_runtime_from_custom_runtime`: the first `(...)` group.
fn provided_runtime(runtime: &str) -> Option<String> {
    regex::Regex::new(r"\(([^()]+)\)")
        .expect("static regex")
        .captures(runtime)
        .map(|c| c[1].to_owned())
}

/// `filter_value_matches_template_runtime`.
fn filter_matches(filter: Option<&str>, template_runtime: &str) -> bool {
    let Some(f) = filter else { return true };
    if is_custom_runtime(f) {
        provided_runtime(template_runtime).as_deref() == Some(f)
    } else {
        f == template_runtime
    }
}

/// `InitTemplates._get_manifest`. shortcut: upstream first fetches the manifest of the pinned
/// commit from raw.githubusercontent.com and clones only when that fails; sam-rs reads the
/// same pinned manifest from the clone.
fn manifest(templates: &mut InitTemplates) -> Result<Value, Failure> {
    templates.clone_templates_repo()?;
    let path = templates
        .local_path
        .as_ref()
        .map(|l| l.join(MANIFEST_FILE_NAME))
        .filter(|p| p.exists());
    // get_manifest_path: the clone's manifest, else SAM CLI's bundled one.
    let body = match path {
        Some(path) => std::fs::read_to_string(&path)
            .map_err(|e| Failure::new("FileNotFoundError", e.to_string()))?,
        None => super::bundled::LOCAL_MANIFEST.to_owned(),
    };
    serde_json::from_str(&body).map_err(|e| Failure::new("JSONDecodeError", e.to_string()))
}

/// `InitTemplates.get_preprocessed_manifest`: use case -> runtime -> package type -> templates.
fn preprocessed_manifest(
    templates: &mut InitTemplates,
    filter_value: Option<&str>,
    app_template: Option<&str>,
    package_type: Option<&str>,
    dependency_manager: Option<&str>,
) -> Result<Map<String, Value>, Failure> {
    const HELLO: &str = "Hello World Example";
    let body = manifest(templates)?;
    let mut out = Map::new();
    out.insert(HELLO.into(), json!({}));
    for (template_runtime, list) in body.as_object().into_iter().flatten() {
        if !filter_matches(filter_value, template_runtime) {
            continue;
        }
        for t in list.as_array().into_iter().flatten() {
            let tpt = t.get("packageType").and_then(Value::as_str);
            let ucn = t.get("useCaseName").and_then(Value::as_str);
            let field = |k: &str| t.get(k).and_then(Value::as_str);
            let mismatch = app_template.is_some_and(|x| Some(x) != field("appTemplate"))
                || package_type.is_some_and(|x| Some(x) != tpt)
                || dependency_manager.is_some_and(|x| Some(x) != field("dependencyManager"));
            if !(truthy(t.get("packageType")) || truthy(t.get("useCaseName"))) || mismatch {
                continue;
            }
            let runtime = if tpt == Some("Image") {
                match runtime_from_image(template_runtime) {
                    Some(r) => r,
                    None => continue,
                }
            } else {
                template_runtime.clone()
            };
            let use_case = out
                .entry(ucn.unwrap_or("None"))
                .or_insert_with(|| json!({}));
            let by_pt = use_case
                .as_object_mut()
                .expect("object")
                .entry(runtime)
                .or_insert_with(|| json!({}));
            by_pt
                .as_object_mut()
                .expect("object")
                .entry(tpt.unwrap_or("None"))
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .expect("array")
                .push(t.clone());
        }
    }
    if !truthy(out.get(HELLO)) {
        out.shift_remove(HELLO);
    }
    Ok(out)
}

fn runtime_name(r: &str) -> &str {
    let end = r.find(|c: char| c.is_ascii_digit()).unwrap_or(r.len());
    &r[..end]
}

fn version_number(r: &str) -> f64 {
    if is_custom_runtime(r) {
        return 1.0;
    }
    regex::Regex::new(r"\d+(\.\d+)?")
        .expect("static regex")
        .find(r)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0.0)
}

/// `compare_runtimes`: name ascending, version descending, then `.al2023`, `.al2`, others.
fn compare_runtimes(a: &str, b: &str) -> Ordering {
    let (an, av) = (runtime_name(a), version_number(a));
    let (bn, bv) = (runtime_name(b), version_number(b));
    if an == bn {
        if av == bv {
            let rank = |r: &str| {
                if r.ends_with(".al2023") {
                    0
                } else if r.ends_with(".al2") {
                    1
                } else {
                    2
                }
            };
            return rank(a).cmp(&rank(b));
        }
        return bv.partial_cmp(&av).unwrap_or(Ordering::Equal);
    }
    if an > bn {
        Ordering::Greater
    } else {
        Ordering::Less
    }
}

/// `get_sorted_runtimes`: the runtimes this SAM CLI supports, sorted.
fn sorted_runtimes(list: Vec<String>) -> Vec<String> {
    let mut v: Vec<String> = list
        .into_iter()
        .filter(|r| data::INIT_RUNTIMES.contains(&r.as_str()) || is_custom_runtime(r))
        .collect();
    v.sort_by(|a, b| compare_runtimes(a, b));
    v
}

/// `_get_choice_from_options(None, options, question, msg)`.
fn choose(options: Vec<String>, question: &str, msg: &str) -> CmdResult<String> {
    let options = if msg == "Runtime" {
        sorted_runtimes(options)
    } else {
        options
    };
    if options.is_empty() {
        return Err(user(format!(
            "There are no {msg} options available to be selected."
        )));
    }
    if options.len() == 1 {
        echo(&format!(
            "\nBased on your selections, the only {msg} available is {0}.\nWe will proceed to selecting the {msg} as {0}.",
            options[0]
        ));
        return Ok(options[0].clone());
    }
    echo(&format!("\n{question}"));
    let mut choices = Vec::new();
    for (i, o) in options.iter().enumerate() {
        echo(&format!("\t{} - {o}", i + 1));
        choices.push((i + 1).to_string());
    }
    let c = Prompt::new(msg).choices(&choices).hide_choices().ask()?;
    let i: usize = c.parse().expect("a listed choice");
    Ok(options[i - 1].clone())
}

/// `_get_dependency_manager`.
fn dependency_manager_choice(
    options: &[Value],
    dependency_manager: Option<String>,
    runtime: &str,
) -> CmdResult<String> {
    let mut valid: Vec<String> = options
        .iter()
        .filter_map(|t| t["dependencyManager"].as_str().map(str::to_owned))
        .collect();
    valid.sort();
    valid.dedup();
    match dependency_manager {
        None if valid.len() == 1 => {
            let d = valid[0].clone();
            echo(&format!(
                "\nBased on your selections, the only dependency manager available is {d}.\nWe will proceed copying the template using {d}."
            ));
            Ok(d)
        }
        None => choose(
            valid,
            "Which dependency manager would you like to use?",
            "Dependency manager",
        ),
        Some(d) if !valid.contains(&d) => Err(user(format!(
            "Lambda Runtime {runtime} and dependency manager {d} do not have an available initialization template."
        ))),
        Some(d) => Ok(d),
    }
}

/// `_get_app_template_choice`.
fn app_template_choice(options: &[Value], dependency_manager: &str) -> CmdResult<Value> {
    let templates: Vec<&Value> = options
        .iter()
        .filter(|t| t["dependencyManager"].as_str() == Some(dependency_manager))
        .collect();
    let mut chosen = templates[0];
    if templates.len() > 1 {
        echo("\nSelect your starter template");
        let mut choices = Vec::new();
        for (i, t) in templates.iter().enumerate() {
            echo(&format!(
                "\t{} - {}",
                i + 1,
                t["displayName"].as_str().unwrap_or("None")
            ));
            choices.push((i + 1).to_string());
        }
        let c = Prompt::new("Template")
            .choices(&choices)
            .hide_choices()
            .ask()?;
        chosen = templates[c.parse::<usize>().expect("a listed choice") - 1];
    }
    Ok(chosen.clone())
}

fn prompt_tracing() -> CmdResult<bool> {
    if confirm(
        "\nWould you like to enable X-Ray tracing on the function(s) in your application? ",
        false,
    )? {
        echo("X-Ray will incur an additional cost. View https://aws.amazon.com/xray/pricing/ for more details");
        return Ok(true);
    }
    Ok(false)
}

fn prompt_application_insights() -> CmdResult<bool> {
    if confirm(
        "\nWould you like to enable monitoring using CloudWatch Application Insights?\nFor more info, please view https://docs.aws.amazon.com/AmazonCloudWatch/latest/monitoring/cloudwatch-application-insights.html",
        false,
    )? {
        echo("AppInsights monitoring may incur additional cost. View https://docs.aws.amazon.com/AmazonCloudWatch/latest/monitoring/appinsights-what-is.html#appinsights-pricing for more details");
        return Ok(true);
    }
    Ok(false)
}

fn prompt_structured_logging() -> CmdResult<bool> {
    if confirm(
        "\nWould you like to set Structured Logging in JSON format on your Lambda functions? ",
        false,
    )? {
        echo("Structured Logging in JSON format might incur an additional cost. View https://docs.aws.amazon.com/lambda/latest/dg/monitoring-cloudwatchlogs.html#monitoring-cloudwatchlogs-pricing for more details");
        return Ok(true);
    }
    Ok(false)
}

/// `str(pathlib.PurePosixPath(base).joinpath(*parts))`.
fn py_path_join(base: &str, parts: &[&str]) -> String {
    let joined =
        std::iter::once(base)
            .chain(parts.iter().copied())
            .fold(String::new(), |acc, p| {
                if p.starts_with('/') || acc.is_empty() {
                    p.to_owned()
                } else {
                    format!("{acc}/{p}")
                }
            });
    let absolute = joined.starts_with('/');
    let kept: Vec<&str> = joined
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    match (absolute, kept.is_empty()) {
        (true, _) => format!("/{}", kept.join("/")),
        (false, true) => ".".into(),
        (false, false) => kept.join("/"),
    }
}

/// `generate_summary_message`.
#[allow(clippy::too_many_arguments)]
fn summary_message(
    package_type: &str,
    runtime: &str,
    base_image: Option<&str>,
    dependency_manager: &str,
    output_dir: &str,
    name: &str,
    app_template: &str,
    architecture: &str,
) -> String {
    let config = py_path_join(output_dir, &[name, "samconfig.toml"]);
    let readme = py_path_join(output_dir, &[name, "README.md"]);
    match package_type {
        "Zip" => format!(
            "\n    -----------------------\n    Generating application:\n    -----------------------\n    Name: {name}\n    Runtime: {runtime}\n    Architectures: {architecture}\n    Dependency Manager: {dependency_manager}\n    Application Template: {app_template}\n    Output Directory: {output_dir}\n    Configuration file: {config}\n    \n    Next steps can be found in the README file at {readme}\n        "
        ),
        "Image" => format!(
            "\n    -----------------------\n    Generating application:\n    -----------------------\n    Name: {name}\n    Base Image: {}\n    Architectures: {architecture}\n    Dependency Manager: {dependency_manager}\n    Output Directory: {output_dir}\n    Configuration file: {config}\n\n    Next steps can be found in the README file at {readme}\n    ",
            base_image.unwrap_or("None")
        ),
        _ => String::new(),
    }
}

/// `_generate_from_use_case`.
fn from_use_case(a: Inputs) -> CmdResult {
    let mut templates = InitTemplates::default();
    let filter = a.runtime.as_deref().or(a.base_image.as_deref());
    let pt_filter = a.pt_explicit.then_some(a.package_type.as_str());
    let pre = preprocessed_manifest(
        &mut templates,
        filter,
        a.app_template.as_deref(),
        pt_filter,
        a.dependency_manager.as_deref(),
    )
    .map_err(fail)?;
    let use_case = choose(
        pre.keys().cloned().collect(),
        "Choose an AWS Quick Start application template",
        "Template",
    )?;

    // _generate_default_hello_world_application
    let (mut runtime, mut package_type, mut dependency_manager, mut pt_explicit) = (
        a.runtime.clone(),
        a.package_type.clone(),
        a.dependency_manager.clone(),
        a.pt_explicit,
    );
    let mut base_image = a.base_image.clone();
    if use_case == "Hello World Example"
        && !(runtime.is_some()
            || base_image.is_some()
            || package_type == "Image"
            || dependency_manager.is_some())
    {
        let latest = data::LATEST_PYTHON_RUNTIME;
        if confirm(
            &format!("\nUse the most popular runtime and package type? ({latest} and zip)"),
            false,
        )? {
            runtime = Some(latest.into());
            package_type = "Zip".into();
            dependency_manager = Some("pip".into());
            pt_explicit = true;
        }
    }

    // _get_app_template_properties
    let runtime_options = &pre[&use_case];
    if runtime.as_deref().is_some_and(is_custom_runtime) {
        runtime = None;
    }
    if runtime.is_none() && base_image.is_none() {
        runtime = Some(choose(
            keys(runtime_options),
            "Which runtime would you like to use?",
            "Runtime",
        )?);
    }
    if let Some(b) = &base_image {
        runtime = runtime_from_image(b);
        if runtime.is_none() {
            return Err(user(format!(
                "Runtime could not be inferred for base image {b}."
            )));
        }
    }
    let runtime = runtime.expect("chosen or inferred");
    let package_types = runtime_options.get(&runtime);
    if !truthy(package_types) {
        return Err(user(format!(
            "Lambda Runtime {runtime} is not supported for {use_case} examples."
        )));
    }
    let package_types = package_types.expect("truthy");
    if !pt_explicit {
        package_type = choose(
            keys(package_types),
            "What package type would you like to use?",
            "Package type",
        )?;
        if package_type == "Image" {
            base_image = image_from_runtime(&runtime).map(str::to_owned);
        }
    }
    let dm_options = package_types.get(&package_type);
    if !truthy(dm_options) {
        return Err(user(format!(
            "{package_type} package type is not supported for {use_case} examples and runtime {runtime} selected."
        )));
    }
    let dm_options = dm_options
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let dependency_manager = dependency_manager_choice(&dm_options, dependency_manager, &runtime)?;
    let chosen = app_template_choice(&dm_options, &dependency_manager)?;

    let tracing = match a.tracing {
        Some(t) => t,
        None => prompt_tracing()?,
    };
    let application_insights = match a.application_insights {
        Some(t) => t,
        None => prompt_application_insights()?,
    };
    let structured_logging = match a.structured_logging {
        Some(t) => t,
        None => prompt_structured_logging()?,
    };

    let app_template = chosen["appTemplate"].as_str().unwrap_or("None").to_owned();
    if base_image.is_none() && package_type == "Image" {
        base_image = image_from_runtime(&runtime).map(str::to_owned);
    }
    let name = match a.name {
        Some(n) => n,
        None => Prompt::new("\nProject name")
            .default(Some("sam-app"))
            .ask()?,
    };
    let location = templates
        .location_from_app_template(
            &package_type,
            &runtime,
            base_image.as_deref(),
            Some(&dependency_manager),
            &app_template,
        )
        .map_err(fail)?;
    let architecture = a.architecture.clone().unwrap_or_else(|| "x86_64".into());
    let lambda_runtime = if is_custom_runtime(&runtime) {
        provided_runtime(&runtime)
    } else {
        Some(runtime.clone())
    };
    let mut extra_context = Map::new();
    extra_context.insert("project_name".into(), json!(name));
    extra_context.insert("runtime".into(), json!(lambda_runtime));
    extra_context.insert("architectures".into(), json!({"value": [architecture]}));

    // is_dynamic_schemas_template
    let options = templates
        .init_options(
            &package_type,
            &runtime,
            base_image.as_deref(),
            Some(&dependency_manager),
        )
        .map_err(fail)?;
    let dynamic = options
        .iter()
        .find(|o| o["appTemplate"].as_str() == Some(&app_template))
        .is_some_and(|o| truthy(o.get("isDynamicTemplate")));
    // The EventBridge schema template: its registry / schema choice fills the context.
    let schemas = if dynamic {
        let caller = super::schemas::api_caller()?;
        let details = super::schemas::template_details(&caller)?;
        let mut ctx = super::schemas::template_parameter(&details);
        // `{**schemas_template_parameter, **extra_context}`.
        for (k, v) in extra_context {
            ctx.insert(k, v);
        }
        extra_context = ctx;
        Some((caller, details))
    } else {
        None
    };

    echo(&summary_message(
        &package_type,
        &runtime,
        base_image.as_deref(),
        &dependency_manager,
        &a.output_dir,
        &name,
        &app_template,
        &architecture,
    ));
    echo(&format!(
        "\nCommands you can use next\n=========================\n[*] Create pipeline: cd {name} && sam pipeline init --bootstrap\n[*] Validate SAM template: cd {name} && sam validate\n[*] Test Function in the Cloud: cd {name} && sam sync --stack-name {{stack-name}} --watch\n"
    ));

    generate_project(GenerateArgs {
        location: Some(&location),
        package_type: &package_type,
        runtime: lambda_runtime.as_deref(),
        dependency_manager: Some(&dependency_manager),
        output_dir: &a.output_dir,
        name: Some(&name),
        no_input: true,
        extra_context,
        tracing,
        application_insights,
        structured_logging,
    })
    .map_err(fail)?;
    if let Some((caller, details)) = schemas {
        super::schemas::package_code(
            lambda_runtime.as_deref().unwrap_or_default(),
            &caller,
            &details,
            &a.output_dir,
            &name,
            std::path::Path::new(&location),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtimes_sort_like_upstream() {
        let v = sorted_runtimes(
            [
                "python3.15",
                "python3.9",
                "java17",
                "java17.al2023",
                "go (provided.al2)",
                "dotnet8",
                "dotnet10",
                "python3.7",
            ]
            .map(String::from)
            .to_vec(),
        );
        assert_eq!(
            v,
            [
                "dotnet10",
                "dotnet8",
                "go (provided.al2)",
                "java17.al2023",
                "java17",
                "python3.9",
                "python3.15"
            ]
        );
    }

    #[test]
    fn pathlib_join() {
        assert_eq!(py_path_join(".", &["app", "README.md"]), "app/README.md");
        assert_eq!(py_path_join("out/dir/", &["a"]), "out/dir/a");
        assert_eq!(py_path_join("/x//y", &["a"]), "/x/y/a");
    }
}
