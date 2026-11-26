//! `sam deploy --guided`: `samcli/commands/deploy/guided_context.py` (`GuidedContext`) and
//! `guided_config.py` (`GuidedConfig`): show the config file status, prompt for the stack
//! name, region, template parameters, change set confirmation, capabilities, rollback,
//! authorization and code signing, resolve the managed bucket, and save the answers to
//! samconfig (`[<env>.deploy.parameters]`, plus the region in `[<env>.global.parameters]`).

use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde_json::{Map, Value};

use sam_common::samconfig::{SamConfig, DEFAULT_CONFIG_FILE_NAME, DEFAULT_ENV, PARAMETERS_SECTION};
use sam_deploy::uploaders::SigningProfile;

use super::super::prompt::Prompter;
use super::super::{common, types, user, CmdResult};
use crate::params::Invocation;

/// The literal default of `--template-file`.
const TEMPLATE_DEFAULT: &str = "template.[yaml|yml|json]";
/// `CONFIG_SECTION` of `samcli/commands/deploy/command.py`.
const CONFIG_SECTION: &str = PARAMETERS_SECTION;

/// What the guided prompts decided (`GuidedContext.guided_*`).
pub struct Guided {
    pub stack_name: String,
    pub region: String,
    pub s3_bucket: String,
    pub s3_prefix: String,
    pub capabilities: Vec<String>,
    /// `sanitize_parameter_overrides(guided_parameter_overrides)`.
    pub parameter_overrides: IndexMap<String, String>,
    pub confirm_changeset: bool,
    pub disable_rollback: bool,
    pub signing_profiles: Option<IndexMap<String, SigningProfile>>,
    /// Code signing was declined at the prompt (upstream's `signing_profiles = None`).
    pub signing_declined: bool,
    /// The clients for the chosen region.
    pub aws: common::Aws,
}

/// A prompted parameter (`{"Value": v, "Hidden": NoEcho}`).
#[derive(Debug, Clone)]
struct PromptedParam {
    value: String,
    hidden: bool,
}

/// `GuidedDeployFailedError(msg)`.
fn failed(msg: impl Into<String>) -> super::super::CmdError {
    user(msg)
}

/// `GuidedContext.run` (the prompts, the managed stack, and the samconfig write).
pub async fn run(inv: &Invocation, template: &Path) -> CmdResult<Guided> {
    // `get_template_parameters` (a template that does not parse fails the guided deploy).
    let template_dict = load_template(template)?;
    refuse_unported(inv, &template_dict)?;
    let template_params: Map<String, Value> = template_dict
        .get("Parameters")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let config_dir = samconfig_dir(inv);
    let config_file_opt = inv.str("config_file").filter(|s| !s.is_empty());
    let config_env_opt = inv.str("config_env").filter(|s| !s.is_empty());

    read_config_showcase(
        &config_dir,
        config_file_opt.unwrap_or(DEFAULT_CONFIG_FILE_NAME),
    )?;

    let mut p = Prompter::new();
    let bold = |s: &str| format!("\t{s}");

    // guided_prompts
    let default_stack_name = inv
        .str("stack_name")
        .filter(|s| !s.is_empty())
        .unwrap_or("sam-app")
        .to_owned();
    let profile = common::profile(inv);
    let default_region = inv
        .str("region")
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| crate::params::default_aws_region(profile.as_deref()));
    let default_capabilities = types::string_list(inv.get("capabilities"))
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| vec!["CAPABILITY_IAM".to_owned()]);
    let default_config_env = config_env_opt.unwrap_or(DEFAULT_ENV).to_owned();
    let default_config_file = config_file_opt
        .unwrap_or(DEFAULT_CONFIG_FILE_NAME)
        .to_owned();
    let cmdline_overrides = common::parameter_overrides(inv)?;

    println!("\n\tSetting default arguments for 'sam deploy'\n\t=========================================");

    let stack_name = p.prompt(&bold("Stack Name"), Some(&default_stack_name), true)?;
    let region = p.prompt(&bold("AWS Region"), Some(&default_region), true)?;

    let mut prompted: IndexMap<String, PromptedParam> = IndexMap::new();
    for (key, props) in &template_params {
        let no_echo = props.get("NoEcho").is_some_and(py_truthy);
        let text = bold(&format!("Parameter {key}"));
        if no_echo {
            let value = p.prompt_hidden(&text)?;
            prompted.insert(
                key.clone(),
                PromptedParam {
                    value,
                    hidden: true,
                },
            );
        } else {
            let default = match cmdline_overrides.get(key).filter(|v| !v.is_empty()) {
                Some(v) => v.clone(),
                None => props.get("Default").map(py_str).unwrap_or_default(),
            };
            let value = p.prompt(&text, Some(&default), true)?;
            prompted.insert(
                key.clone(),
                PromptedParam {
                    value,
                    hidden: false,
                },
            );
        }
    }

    println!("\t#Shows you resources changes to be deployed and require a 'Y' to initiate deploy");
    let confirm_changeset = p.confirm(
        &bold("Confirm changes before deploy"),
        Some(inv.flag("confirm_changeset")),
    )?;
    println!(
        "\t#SAM needs permission to be able to create roles to connect to the resources in your template"
    );
    let capabilities_confirm = p.confirm(&bold("Allow SAM CLI IAM role creation"), Some(true))?;
    let mut input_capabilities: Option<Vec<String>> = None;
    if !capabilities_confirm {
        let shown = py_list_repr(&default_capabilities);
        let answer = p.prompt(&bold("Capabilities"), Some(&shown), true)?;
        // `_space_separated_list_func_type`: the default stays the list.
        input_capabilities = Some(if answer == shown {
            default_capabilities.clone()
        } else {
            answer.split(' ').map(str::to_owned).collect()
        });
    }
    println!("\t#Preserves the state of previously provisioned resources when an operation fails");
    let disable_rollback = p.confirm(
        &bold("Disable rollback"),
        Some(inv.flag("disable_rollback")),
    )?;

    prompt_authorization(&mut p, &template_dict)?;
    let (signing_profiles, signing_declined) =
        prompt_code_signing_settings(&mut p, &template_dict, inv)?;

    let save_to_config = p.confirm(&bold("Save arguments to configuration file"), Some(true))?;
    let (mut config_file, mut config_env) = (None, None);
    if save_to_config {
        config_file = Some(p.prompt(
            &bold("SAM configuration file"),
            Some(&default_config_file),
            true,
        )?);
        config_env = Some(p.prompt(
            &bold("SAM configuration environment"),
            Some(&default_config_env),
            true,
        )?);
    }

    println!("\n\tLooking for resources needed for deployment:");
    let aws = common::aws_in(region.clone(), profile.clone()).await;
    let console = sam_deploy::Console::live();
    let managed_s3_bucket = sam_deploy::bootstrap::manage_stack(aws.cfn.as_ref(), &console)
        .await
        .map_err(common::deploy_error)?;
    sam_deploy::bootstrap::print_managed_s3_bucket_info(&managed_s3_bucket, &console);

    // `prompt_image_repository` finds no Image functions (they are refused above), so the
    // repositories are `{}`.
    let image_repositories: Vec<String> = Vec::new();
    let resolve_s3 = !managed_s3_bucket.is_empty();
    let capabilities = input_capabilities
        .filter(|c| !c.is_empty())
        .unwrap_or(default_capabilities);
    // `input_parameter_overrides if input_parameter_overrides else parameter_overrides_from_cmdline`
    let parameter_overrides: IndexMap<String, PromptedParam> = if prompted.is_empty() {
        cmdline_overrides
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    PromptedParam {
                        value: v.clone(),
                        hidden: false,
                    },
                )
            })
            .collect()
    } else {
        prompted
    };
    let config_env = config_env
        .filter(|s| !s.is_empty())
        .unwrap_or(default_config_env);
    let config_file = config_file
        .filter(|s| !s.is_empty())
        .unwrap_or(default_config_file);

    if save_to_config {
        let mut kwargs: Vec<(&str, Value)> = vec![
            ("stack_name", Value::String(stack_name.clone())),
            ("resolve_s3", Value::Bool(resolve_s3)),
            ("s3_prefix", Value::String(stack_name.clone())),
            ("resolve_image_repos", Value::Bool(false)),
            ("region", Value::String(region.clone())),
        ];
        kwargs.push((
            "profile",
            profile.clone().map(Value::String).unwrap_or(Value::Null),
        ));
        kwargs.push(("confirm_changeset", Value::Bool(confirm_changeset)));
        kwargs.push(("capabilities", Value::String(capabilities.join(" "))));
        kwargs.push(("disable_rollback", Value::Bool(disable_rollback)));
        save_config(
            &config_dir,
            &config_file,
            &config_env,
            &kwargs,
            &parameter_overrides,
            &image_repositories,
            signing_profiles.as_ref(),
        )?;
    }

    Ok(Guided {
        s3_prefix: stack_name.clone(),
        stack_name,
        region,
        s3_bucket: managed_s3_bucket,
        capabilities,
        parameter_overrides: parameter_overrides
            .into_iter()
            .map(|(k, v)| (k, v.value))
            .collect(),
        confirm_changeset,
        disable_rollback,
        signing_profiles,
        signing_declined,
        aws,
    })
}

fn load_template(template: &Path) -> CmdResult<Map<String, Value>> {
    let text = std::fs::read_to_string(template).map_err(|e| failed(e.to_string()))?;
    match sam_template::yaml::load_template(&text, sam_template::LoadMode::Cli) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Ok(Map::new()),
        Err(e) => Err(failed(e.to_string())),
    }
}

/// Inputs whose guided prompts are not ported here: they fail loudly instead.
fn refuse_unported(inv: &Invocation, template: &Map<String, Value>) -> CmdResult {
    if inv.flag("resolve_image_repos") {
        return Err(user(
            "sam deploy --guided --resolve-image-repos (ECR companion stack) is not supported by sam-rs yet",
        ));
    }
    if functions(template).iter().any(|(_, props)| {
        prop(template, props, "PackageType").and_then(Value::as_str) == Some("Image")
    }) {
        return Err(user(
            "sam deploy --guided with PackageType: Image functions (image repository prompts) is not supported by sam-rs yet",
        ));
    }
    Ok(())
}

/// `ctx.samconfig_dir`: the directory of the template as given (`--template-file`), else
/// the working directory.
fn samconfig_dir(inv: &Invocation) -> PathBuf {
    match inv.str("template_file") {
        Some(t) if t != TEMPLATE_DEFAULT => common::abspath(Path::new(t))
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(common::cwd),
        _ => common::cwd(),
    }
}

/// `GuidedConfig.read_config_showcase`.
fn read_config_showcase(config_dir: &Path, config_file: &str) -> CmdResult {
    let msg = "Syntax invalid in samconfig.toml; save values through sam deploy --guided to overwrite file with a valid set of values.";
    let samconfig = SamConfig::new(config_dir, Some(config_file)).map_err(|_| failed(msg))?;
    let exists = samconfig.exists();
    let sane = samconfig.sanity_check().is_ok();
    println!("\nConfiguring SAM deploy\n======================");
    println!(
        "\n\tLooking for config file [{config_file}] :  {}",
        if exists { "Found" } else { "Not found" }
    );
    if exists {
        println!(
            "\tReading default arguments  :  {}",
            if sane { "Success" } else { "Failure" }
        );
    }
    if !sane && exists {
        return Err(failed(msg));
    }
    Ok(())
}

/// The template's `AWS::Serverless::Function` / `AWS::Lambda::Function` resources.
fn functions(template: &Map<String, Value>) -> Vec<(String, Map<String, Value>)> {
    let Some(resources) = template.get("Resources").and_then(Value::as_object) else {
        return Vec::new();
    };
    resources
        .iter()
        .filter(|(_, r)| {
            matches!(
                r.get("Type").and_then(Value::as_str),
                Some("AWS::Serverless::Function" | "AWS::Lambda::Function")
            )
        })
        .map(|(name, r)| {
            let props = r
                .get("Properties")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut props = props;
            if r.get("Type").and_then(Value::as_str) == Some("AWS::Serverless::Function") {
                props.insert("__serverless".into(), Value::Bool(true));
            }
            (name.clone(), props)
        })
        .collect()
}

/// A function property, falling back to `Globals.Function` for serverless functions.
fn prop<'a>(
    template: &'a Map<String, Value>,
    props: &'a Map<String, Value>,
    key: &str,
) -> Option<&'a Value> {
    props.get(key).or_else(|| {
        props.get("__serverless")?;
        template.get("Globals")?.get("Function")?.get(key)
    })
}

/// `GuidedContext.prompt_authorization`.
fn prompt_authorization(p: &mut Prompter, template: &Map<String, Value>) -> CmdResult {
    for (resource, has_auth) in sam_deploy::deploy::auth_per_resource(template) {
        if !has_auth {
            let ok = p.confirm(
                &format!("\t{resource} has no authentication. Is this okay?"),
                Some(false),
            )?;
            if !ok {
                return Err(failed("Security Constraints Not Satisfied!"));
            }
        }
    }
    Ok(())
}

/// `GuidedContext.prompt_code_signing_settings` over `signer_config_per_function`.
/// shortcut: layers are the function's `!Ref`s to template layers (upstream also lists
/// layer ARNs), functions in template order (upstream iterates a set).
fn prompt_code_signing_settings(
    p: &mut Prompter,
    template: &Map<String, Value>,
    inv: &Invocation,
) -> CmdResult<(Option<IndexMap<String, SigningProfile>>, bool)> {
    let mut existing = cmdline_signing_profiles(inv);
    let mut funcs: Vec<String> = Vec::new();
    let mut layers: IndexMap<String, Vec<String>> = IndexMap::new();
    let resources = template.get("Resources").and_then(Value::as_object);
    for (name, props) in functions(template) {
        if !prop(template, &props, "CodeSigningConfigArn").is_some_and(py_truthy) {
            continue;
        }
        funcs.push(name.clone());
        for layer in prop(template, &props, "Layers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(id) = layer.get("Ref").and_then(Value::as_str) else {
                continue;
            };
            if resources.is_some_and(|r| r.contains_key(id)) {
                let users = layers.entry(id.to_owned()).or_default();
                if !users.contains(&name) {
                    users.push(name.clone());
                }
            }
        }
    }
    if funcs.is_empty() && layers.is_empty() {
        tracing::debug!("No function or layer definition found with code sign config, skipping");
        return Ok((existing, false));
    }
    println!("\n\t#Found code signing configurations in your function definitions");
    if !p.confirm("\tDo you want to sign your code?", Some(true))? {
        tracing::debug!("User skipped code signing, continuing rest of the process");
        return Ok((None, true));
    }
    let profiles = existing.get_or_insert_with(IndexMap::new);
    println!("\t#Please provide signing profile details for the following functions & layers");
    let ask = |p: &mut Prompter, name: &str, profiles: &mut IndexMap<String, SigningProfile>| {
        let (old_name, old_owner) = profiles
            .get(name)
            .map(|s| (Some(s.profile_name.clone()), s.profile_owner.clone()))
            .unwrap_or((None, None));
        let profile_name = p.prompt("\tSigning Profile Name", old_name.as_deref(), true)?;
        let owner_default = old_owner.unwrap_or_default();
        let profile_owner = p.prompt(
            "\tSigning Profile Owner Account ID (optional)",
            Some(&owner_default),
            !owner_default.is_empty(),
        )?;
        profiles.insert(
            name.to_owned(),
            SigningProfile {
                profile_name,
                profile_owner: Some(profile_owner).filter(|o| !o.is_empty()),
            },
        );
        CmdResult::Ok(())
    };
    for f in &funcs {
        println!("\t#Signing profile details for function '{f}'");
        ask(p, f, profiles)?;
    }
    for (layer, users) in &layers {
        println!(
            "\t#Signing profile details for layer '{layer}', which is used by functions {}",
            py_set_repr(users)
        );
        ask(p, layer, profiles)?;
    }
    tracing::debug!("Signing profile names and owners {profiles:?}");
    Ok((existing, false))
}

/// `--signing-profiles` as given (`{name: {profile_name, profile_owner}}`), if any.
fn cmdline_signing_profiles(inv: &Invocation) -> Option<IndexMap<String, SigningProfile>> {
    let m = inv.get("signing_profiles").as_object()?;
    if m.is_empty() {
        return None;
    }
    Some(
        m.iter()
            .map(|(k, v)| {
                let name = v
                    .get("profile_name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let owner = v
                    .get("profile_owner")
                    .and_then(Value::as_str)
                    .filter(|o| !o.is_empty())
                    .map(str::to_owned);
                (
                    k.clone(),
                    SigningProfile {
                        profile_name: name,
                        profile_owner: owner,
                    },
                )
            })
            .collect(),
    )
}

/// `GuidedConfig.save_config`.
fn save_config(
    config_dir: &Path,
    config_file: &str,
    config_env: &str,
    kwargs: &[(&str, Value)],
    parameter_overrides: &IndexMap<String, PromptedParam>,
    image_repositories: &[String],
    signing_profiles: Option<&IndexMap<String, SigningProfile>>,
) -> CmdResult {
    let mut samconfig = SamConfig::new(config_dir, Some(config_file))?;
    let cmd: &[&str] = &["deploy"];
    for (key, value) in kwargs {
        if !py_truthy(value) {
            continue;
        }
        samconfig.put(cmd, CONFIG_SECTION, key, value.clone(), config_env);
        // Also save region to global parameters section for Toolkit AppBuilder
        if *key == "region" {
            samconfig.put(
                &["global"],
                "parameters",
                "region",
                value.clone(),
                config_env,
            );
        }
    }
    let params: Vec<String> = parameter_overrides
        .iter()
        .filter(|(_, v)| !v.hidden)
        .map(|(k, v)| format!("{k}={}", quote_parameter_value(&v.value)))
        .collect();
    if !params.is_empty() {
        samconfig.put(
            cmd,
            CONFIG_SECTION,
            "parameter_overrides",
            Value::String(params.join(" ")),
            config_env,
        );
    }
    samconfig.put(
        cmd,
        CONFIG_SECTION,
        "image_repositories",
        Value::Array(
            image_repositories
                .iter()
                .cloned()
                .map(Value::String)
                .collect(),
        ),
        config_env,
    );
    if let Some(profiles) = signing_profiles {
        let params: Vec<String> = profiles
            .iter()
            .map(
                |(k, v)| match v.profile_owner.as_deref().filter(|o| !o.is_empty()) {
                    Some(owner) => format!(
                        "{k}={}",
                        quote_parameter_value(&format!("{}:{owner}", v.profile_name))
                    ),
                    None => format!("{k}={}", quote_parameter_value(&v.profile_name)),
                },
            )
            .collect();
        if !params.is_empty() {
            samconfig.put(
                cmd,
                CONFIG_SECTION,
                "signing_profiles",
                Value::String(params.join(" ")),
                config_env,
            );
        }
    }
    samconfig.flush()?;
    println!("\n\tSaved arguments to config file");
    println!("\tRunning 'sam deploy' for future deployments will use the parameters saved above.");
    println!("\tThe above parameters can be changed by modifying samconfig.toml");
    println!(
        "\tLearn more about samconfig.toml syntax at \n\thttps://docs.aws.amazon.com/serverless-application-model/latest/developerguide/serverless-sam-cli-config.html\n"
    );
    Ok(())
}

/// `GuidedConfig.quote_parameter_values`.
fn quote_parameter_value(v: &str) -> String {
    format!("\"{}\"", v.replace('"', "\\\""))
}

/// Python truthiness of a JSON value.
fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `str(value)` of a template value.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// `repr(value)`.
fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => py_str_repr(s),
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(o) => format!(
            "{{{}}}",
            o.iter()
                .map(|(k, v)| format!("{}: {}", py_str_repr(k), py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// `repr(str)`: single quotes unless the text has one and no double quote.
fn py_str_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// `repr(list_of_str)`.
fn py_list_repr(items: &[String]) -> String {
    format!(
        "[{}]",
        items
            .iter()
            .map(|s| py_str_repr(s))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// `repr(set_of_str)` (insertion order; Python's set order is hash order).
fn py_set_repr(items: &[String]) -> String {
    format!(
        "{{{}}}",
        items
            .iter()
            .map(|s| py_str_repr(s))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn python_reprs() {
        assert_eq!(
            py_list_repr(&["CAPABILITY_IAM".into(), "X".into()]),
            "['CAPABILITY_IAM', 'X']"
        );
        assert_eq!(py_str(&json!(5)), "5");
        assert_eq!(py_str(&json!(true)), "True");
        assert_eq!(py_str_repr("it's"), "\"it's\"");
        assert_eq!(quote_parameter_value("a\"b"), "\"a\\\"b\"");
    }
}
