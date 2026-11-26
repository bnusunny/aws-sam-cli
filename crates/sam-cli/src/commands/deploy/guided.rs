//! `sam deploy --guided`: `samcli/commands/deploy/guided_context.py` (`GuidedContext`) and
//! `guided_config.py` (`GuidedConfig`): show the config file status, prompt for the stack
//! name, region, template parameters, change set confirmation, capabilities, rollback,
//! authorization and code signing, resolve the managed bucket, and save the answers to
//! samconfig (`[<env>.deploy.parameters]`, plus the region in `[<env>.global.parameters]`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::{Map, Value};

use sam_common::samconfig::{SamConfig, DEFAULT_CONFIG_FILE_NAME, DEFAULT_ENV, PARAMETERS_SECTION};
use sam_deploy::uploaders::{SigningProfile, SigningProfiles};

use super::super::prompt::{confirm, Prompt};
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
    pub signing_profiles: Option<SigningProfiles>,
    /// Code signing was declined at the prompt (upstream's `signing_profiles = None`).
    pub signing_declined: bool,
    /// `guided_image_repositories`: function full path -> ECR repository URI.
    pub image_repositories: BTreeMap<String, String>,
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
pub async fn run(
    inv: &Invocation,
    template: &Path,
    cli_signing: &SigningProfiles,
    cli_image_repositories: &BTreeMap<String, String>,
) -> CmdResult<Guided> {
    // `get_template_parameters` (a template that does not parse fails the guided deploy).
    let template_dict = load_template(template)?;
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
        // `get_default_aws_region()`: a fresh botocore session, so `--profile` does not apply.
        .unwrap_or_else(|| crate::params::default_aws_region(None));
    let default_capabilities = types::string_list(inv.get("capabilities"))
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| vec!["CAPABILITY_IAM".to_owned()]);
    let default_config_env = config_env_opt.unwrap_or(DEFAULT_ENV).to_owned();
    let default_config_file = config_file_opt
        .unwrap_or(DEFAULT_CONFIG_FILE_NAME)
        .to_owned();
    let cmdline_overrides = common::parameter_overrides(inv)?;

    println!("\n\tSetting default arguments for 'sam deploy'\n\t=========================================");

    let stack_name = Prompt::new(&bold("Stack Name"))
        .default(Some(&default_stack_name))
        .ask()?;
    let region = Prompt::new(&bold("AWS Region"))
        .default(Some(&default_region))
        .ask()?;

    let mut prompted: IndexMap<String, PromptedParam> = IndexMap::new();
    for (key, props) in &template_params {
        let no_echo = props.get("NoEcho").is_some_and(py_truthy);
        let text = bold(&format!("Parameter {key}"));
        if no_echo {
            let value = Prompt::new(&text).ask_hidden()?;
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
            let value = Prompt::new(&text).default(Some(&default)).ask()?;
            prompted.insert(
                key.clone(),
                PromptedParam {
                    value,
                    hidden: false,
                },
            );
        }
    }

    let stack_opts = sam_local::providers::StackOptions {
        parameter_overrides: prompted
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.value.clone())))
            .collect(),
        global_parameter_overrides: [("AWS::Region".to_owned(), Value::String(region.clone()))]
            .into_iter()
            .collect(),
    };
    let (stacks, _) = sam_local::providers::get_stacks_with_language_extensions(
        template,
        &stack_opts,
        crate::commands::language_extensions_enabled(inv),
    )
    .map_err(|e| failed(e.to_string()))?;

    println!("\t#Shows you resources changes to be deployed and require a 'Y' to initiate deploy");
    let confirm_changeset = confirm(
        &bold("Confirm changes before deploy"),
        inv.flag("confirm_changeset"),
    )?;
    println!(
        "\t#SAM needs permission to be able to create roles to connect to the resources in your template"
    );
    let capabilities_confirm = confirm(&bold("Allow SAM CLI IAM role creation"), true)?;
    let mut input_capabilities: Option<Vec<String>> = None;
    if !capabilities_confirm {
        let shown = py_list_repr(&default_capabilities);
        // `_space_separated_list_func_type` on a typed answer; an empty one keeps the list
        // (even an answer that spells the default's text is split as typed).
        input_capabilities = Some(
            match Prompt::new(&bold("Capabilities"))
                .default(Some(&shown))
                .ask_typed()?
            {
                None => default_capabilities.clone(),
                Some(answer) => answer.split(' ').map(str::to_owned).collect(),
            },
        );
    }
    println!("\t#Preserves the state of previously provisioned resources when an operation fails");
    let disable_rollback = confirm(&bold("Disable rollback"), inv.flag("disable_rollback"))?;

    prompt_authorization(&stacks)?;
    let (signing_profiles, signing_declined) = prompt_code_signing_settings(stacks, cli_signing)?;

    let save_to_config = confirm(&bold("Save arguments to configuration file"), true)?;
    let (mut config_file, mut config_env) = (None, None);
    if save_to_config {
        config_file = Some(
            Prompt::new(&bold("SAM configuration file"))
                .default(Some(&default_config_file))
                .ask()?,
        );
        config_env = Some(
            Prompt::new(&bold("SAM configuration environment"))
                .default(Some(&default_config_env))
                .ask()?,
        );
    }

    println!("\n\tLooking for resources needed for deployment:");
    let aws = common::aws_in(region.clone(), profile.clone()).await;
    let console = sam_deploy::Console::live();
    let managed_s3_bucket = sam_deploy::bootstrap::manage_stack(
        aws.cfn.as_ref(),
        &console,
        &sam_deploy::sync::global_config_dir(),
    )
    .await
    .map_err(common::deploy_error)?;
    sam_deploy::bootstrap::print_managed_s3_bucket_info(&managed_s3_bucket, &console);

    let mut resolve_image_repos = inv.flag("resolve_image_repos");
    let companion = sam_deploy::companion_stack::CompanionClients {
        cloudformation: aws.cfn.clone(),
        stacks: aws.cfn.clone(),
        ecr: aws.ecr.clone(),
        s3: aws.s3.clone(),
        account: Arc::new(super::StsAccount {
            region: region.clone(),
            profile: profile.clone(),
        }),
    };
    let s3_prefix_opt = inv.str("s3_prefix").map(str::to_owned);
    let template_str = template.display().to_string();
    let image_repositories: BTreeMap<String, String> = if resolve_image_repos {
        sam_deploy::companion_stack::sync_ecr_stack(
            &template_str,
            &stack_name,
            &region,
            Some(managed_s3_bucket.clone()),
            s3_prefix_opt,
            cli_image_repositories,
            &companion,
            &console,
        )
        .await
        .map_err(common::deploy_error)?
    } else {
        prompt_image_repository(
            ImageRepoContext {
                template: &template_str,
                template_dict: &template_dict,
                stack_name: &stack_name,
                region: &region,
                s3_bucket: &managed_s3_bucket,
                s3_prefix: s3_prefix_opt,
                clients: companion,
                console: &console,
            },
            cli_image_repositories,
            &mut resolve_image_repos,
        )
        .await?
    };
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
            ("resolve_image_repos", Value::Bool(resolve_image_repos)),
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
            (!resolve_image_repos).then_some(&image_repositories),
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
        image_repositories,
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

/// `GuidedContext.prompt_authorization`.
fn prompt_authorization(stacks: &[sam_local::providers::Stack]) -> CmdResult {
    let auth = sam_local::auth::auth_per_resource(stacks).map_err(|e| failed(e.to_string()))?;
    for (resource, has_auth) in auth {
        if !has_auth {
            let ok = confirm(
                &format!("\t{resource} has no authentication. Is this okay?"),
                false,
            )?;
            if !ok {
                return Err(failed("Security Constraints Not Satisfied!"));
            }
        }
    }
    Ok(())
}

/// `GuidedContext.prompt_code_signing_settings` over `signer_config_per_function` of the
/// stacks (`SamLocalStackProvider.get_stacks` with the prompted parameters and region).
/// Functions come sorted (upstream iterates a set, in hash order).
fn prompt_code_signing_settings(
    stacks: Vec<sam_local::providers::Stack>,
    cli_signing: &SigningProfiles,
) -> CmdResult<(Option<SigningProfiles>, bool)> {
    let mut existing = Some(cli_signing.clone()).filter(|s| !s.is_empty());
    let targets = super::signer_config_per_function(stacks).map_err(|e| failed(e.to_string()))?;
    let funcs: Vec<String> = targets.functions.into_iter().collect();
    let layers: IndexMap<String, Vec<String>> = targets
        .layers
        .into_iter()
        .map(|(k, v)| (k, v.into_iter().collect()))
        .collect();
    if funcs.is_empty() && layers.is_empty() {
        tracing::debug!("No function or layer definition found with code sign config, skipping");
        return Ok((existing, false));
    }
    println!("\n\t#Found code signing configurations in your function definitions");
    if !confirm("\tDo you want to sign your code?", true)? {
        tracing::debug!("User skipped code signing, continuing rest of the process");
        return Ok((None, true));
    }
    let profiles = existing.get_or_insert_with(IndexMap::new);
    println!("\t#Please provide signing profile details for the following functions & layers");
    let ask = |name: &str, profiles: &mut SigningProfiles| {
        let (old_name, old_owner) = profiles
            .get(name)
            .map(|s| (Some(s.profile_name.clone()), s.profile_owner.clone()))
            .unwrap_or((None, None));
        let profile_name = Prompt::new("\tSigning Profile Name")
            .default(old_name.as_deref())
            .ask()?;
        let owner_default = old_owner.unwrap_or_default();
        let profile_owner = Prompt {
            show_default: !owner_default.is_empty(),
            ..Prompt::new("\tSigning Profile Owner Account ID (optional)")
                .default(Some(&owner_default))
        }
        .ask()?;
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
        ask(f, profiles)?;
    }
    for (layer, users) in &layers {
        println!(
            "\t#Signing profile details for layer '{layer}', which is used by functions {}",
            py_set_repr(users)
        );
        ask(layer, profiles)?;
    }
    tracing::debug!("Signing profile names and owners {profiles:?}");
    Ok((existing, false))
}

/// What `prompt_image_repository` works on.
struct ImageRepoContext<'a> {
    template: &'a str,
    template_dict: &'a Map<String, Value>,
    stack_name: &'a str,
    region: &'a str,
    s3_bucket: &'a str,
    s3_prefix: Option<String>,
    clients: sam_deploy::companion_stack::CompanionClients,
    console: &'a sam_deploy::Console,
}

/// `GuidedContext.prompt_image_repository`: for the template's Image functions, offer
/// managed (companion stack) repositories or ask for ECR URIs, confirm deleting
/// unreferenced managed repositories, and sync the companion stack.
async fn prompt_image_repository(
    ctx: ImageRepoContext<'_>,
    image_repositories: &BTreeMap<String, String>,
    resolve_image_repos: &mut bool,
) -> CmdResult<BTreeMap<String, String>> {
    let resources = ctx
        .template_dict
        .get("Resources")
        .and_then(Value::as_object);
    // `get_resource_full_path_by_id` (root stack): keep the keys naming a template resource.
    let mut updated: BTreeMap<String, String> = image_repositories
        .iter()
        .filter(|(k, _)| resources.is_some_and(|r| r.contains_key(k.as_str())))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mut manager = sam_deploy::companion_stack::CompanionStackManager::new(
        ctx.stack_name,
        ctx.region,
        Some(ctx.s3_bucket.to_owned()),
        ctx.s3_prefix,
        ctx.clients,
        ctx.console.clone(),
    )
    .await
    .map_err(common::deploy_error)?;
    let functions = sam_deploy::companion_stack::image_function_full_paths(ctx.template)
        .map_err(common::deploy_error)?;
    let without_repo: Vec<String> = functions
        .iter()
        .filter(|f| !updated.contains_key(f.as_str()))
        .cloned()
        .collect();
    manager.set_functions(&functions, &updated);
    if prompt_create_all_repos(&functions, &without_repo, &updated)? {
        updated.extend(manager.get_repository_mapping());
    } else {
        for f in &without_repo {
            let uri = Prompt::new(&format!("\t ECR repository for {f}"))
                .default(None)
                .ask()?;
            if !sam_deploy::paths::is_ecr_url(&uri) {
                return Err(failed(format!("Invalid Image Repository ECR URI: {uri}")));
            }
            *resolve_image_repos = false;
            updated.insert(f.clone(), uri);
        }
        manager.set_functions(&functions, &updated);
    }
    let unreferenced: Vec<String> = manager
        .get_unreferenced_repos()
        .await
        .map_err(common::deploy_error)?
        .iter()
        .map(|r| manager.deployed_repo_uri(r))
        .collect();
    if !unreferenced.is_empty() {
        println!(
            "\t Checking for unreferenced ECR repositories to clean-up: {} found",
            unreferenced.len()
        );
        for uri in &unreferenced {
            println!("\t  {uri}");
        }
        if !confirm(
            "\t Delete the unreferenced repositories listed above when deploying?",
            false,
        )? {
            println!("\t Deployment aborted!");
            println!(
                "\t #The deployment was aborted to prevent unreferenced managed ECR repositories from being deleted.\n\t #You may remove repositories from the AWS SAM CLI managed stack to retain them and resolve this unreferenced check."
            );
            return Err(failed(
                "Unreferenced Auto Created ECR Repos Must Be Deleted.",
            ));
        }
        // upstream drops the first function mapped to an unreferenced repository.
        if let Some(k) = updated
            .iter()
            .find(|(_, v)| unreferenced.contains(v))
            .map(|(k, _)| k.clone())
        {
            updated.remove(&k);
        }
    }
    verify_images_exist_locally(ctx.template_dict)?;
    manager.sync_repos().await.map_err(common::deploy_error)?;
    Ok(updated)
}

/// `GuidedContext.verify_images_exist_locally`: every Image function's local `ImageUri`
/// (not an ECR URI, `NonLocalImageException`) must be a Docker image here, before the
/// companion stack or samconfig change.
///
/// shortcut: the root template's functions only (upstream's function provider also reads
/// nested stacks).
fn verify_images_exist_locally(template: &Map<String, Value>) -> CmdResult {
    let resources = template.get("Resources").and_then(Value::as_object);
    let mut images = Vec::new();
    for r in resources.into_iter().flat_map(|r| r.values()) {
        let props = r.get("Properties");
        let uri = match r.get("Type").and_then(Value::as_str) {
            Some("AWS::Serverless::Function") => props.and_then(|p| p.get("ImageUri")),
            Some("AWS::Lambda::Function") => props
                .and_then(|p| p.get("Code"))
                .and_then(|c| c.get("ImageUri")),
            _ => continue,
        };
        let image = props
            .and_then(|p| p.get("PackageType"))
            .and_then(Value::as_str)
            == Some("Image");
        match uri.and_then(Value::as_str) {
            Some(u) if image && !sam_deploy::paths::is_ecr_url(u) => images.push(u.to_owned()),
            _ => {}
        }
    }
    if images.is_empty() {
        return Ok(());
    }
    // `tag_translation` -> `images.get`: docker-py's `APIError` text
    // (`DockerGetLocalImageFailedError`), e.g. a 404 for an image never built.
    let client = super::super::image_push::DockerImageClient::new(true);
    for image in images {
        client.image_id_blocking(&image).map_err(failed)?;
    }
    Ok(())
}

/// `GuidedContext.prompt_create_all_repos`.
fn prompt_create_all_repos(
    functions: &[String],
    without_repo: &[String],
    existing: &BTreeMap<String, String>,
) -> CmdResult<bool> {
    if functions.is_empty() {
        return Ok(false);
    }
    if functions == without_repo {
        println!("\t Image repositories: Not found.");
        println!(
            "\t #Managed repositories will be deleted when their functions are removed from the template and deployed"
        );
        return confirm(
            "\t Create managed ECR repositories for all functions?",
            true,
        );
    }
    println!(
        "\t Image repositories: Found ({} of {}) #Different image repositories can be set in samconfig.toml",
        functions.len() - without_repo.len(),
        functions.len()
    );
    for (f, uri) in existing {
        println!("\t {f}: {uri}");
    }
    if without_repo.is_empty() {
        return Ok(false);
    }
    println!(
        "\t #Managed repositories will be deleted when their functions are removed from the template and deployed"
    );
    confirm(
        &format!(
            "\t Create managed ECR repositories for the {} functions without?",
            without_repo.len()
        ),
        true,
    )
}

/// `GuidedConfig.save_config`.
fn save_config(
    config_dir: &Path,
    config_file: &str,
    config_env: &str,
    kwargs: &[(&str, Value)],
    parameter_overrides: &IndexMap<String, PromptedParam>,
    image_repositories: Option<&BTreeMap<String, String>>,
    signing_profiles: Option<&SigningProfiles>,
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
    // `None` only: an empty mapping is saved (`[]`).
    if let Some(repos) = image_repositories {
        samconfig.put(
            cmd,
            CONFIG_SECTION,
            "image_repositories",
            Value::Array(
                repos
                    .iter()
                    .map(|(k, v)| Value::String(format!("{k}={v}")))
                    .collect(),
            ),
            config_env,
        );
    }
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
