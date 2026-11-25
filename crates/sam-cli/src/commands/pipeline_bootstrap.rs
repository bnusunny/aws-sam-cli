//! `sam pipeline bootstrap` (upstream `samcli/commands/pipeline/bootstrap/{cli,guided_context,
//! oidc_config,pipeline_oidc_provider}.py` and `samcli/lib/pipeline/bootstrap/{stage,resource}.py`):
//! deploys the stage stack `aws-sam-cli-managed-<stage>-pipeline-resources`
//! (`pipeline/stage_resources.yaml`, upstream's template verbatim) and writes
//! `.aws-sam/pipeline/pipelineconfig.toml`.

use std::path::Path;

use aws_sdk_cloudformation::error::ProvideErrorMetadata;
use sam_common::samconfig::SamConfig;

use super::prompt::{confirm, echo, Prompt};
use super::{user, CmdError, CmdResult};
use crate::params::Invocation;

const STAGE_TEMPLATE: &str = include_str!("pipeline/stage_resources.yaml");
pub const PIPELINE_CONFIG_DIR: &str = ".aws-sam/pipeline";
pub const PIPELINE_CONFIG_FILENAME: &str = "pipelineconfig.toml";
const CMD_NAMES: &[&str] = &["pipeline", "bootstrap"];
const CONFIG_AWS_CRED_DOC_URL: &str =
    "https://docs.aws.amazon.com/cli/latest/userguide/cli-configure-files.html";
const CONFIG_AWS_CRED_ON_CICD_URL: &str = "https://docs.aws.amazon.com/serverless-application-model/latest/developerguide/serverless-generating-example-ci-cd-others.html";

pub const GITHUB_ACTIONS: &str = "github-actions";
pub const GITLAB: &str = "gitlab";
pub const BITBUCKET: &str = "bitbucket-pipelines";
const OIDC_SUPPORTED: &[&str] = &[GITHUB_ACTIONS, GITLAB, BITBUCKET];
const OPEN_ID_CONNECT: &str = "oidc";
const IAM: &str = "iam";
const OPENID_CONNECT_SAVED: &str = "OpenID Connect (OIDC)";

/// `do_cli`'s arguments.
#[derive(Debug, Clone, Default)]
pub struct BootstrapArgs {
    pub region: Option<String>,
    pub profile: Option<String>,
    pub interactive: bool,
    pub stage: Option<String>,
    pub pipeline_user: Option<String>,
    pub pipeline_execution_role: Option<String>,
    pub cloudformation_execution_role: Option<String>,
    pub bucket: Option<String>,
    pub create_image_repository: bool,
    pub image_repository: Option<String>,
    pub confirm_changeset: bool,
    pub permissions_provider: Option<String>,
    pub oidc_provider_url: Option<String>,
    pub oidc_client_id: Option<String>,
    pub github_org: Option<String>,
    pub github_repo: Option<String>,
    pub deployment_branch: Option<String>,
    pub oidc_provider: Option<String>,
    pub gitlab_group: Option<String>,
    pub gitlab_project: Option<String>,
    pub bitbucket_repo_uuid: Option<String>,
    pub cicd_provider: Option<String>,
}

fn opt(inv: &Invocation, k: &str) -> Option<String> {
    inv.str(k).map(str::to_owned)
}

pub async fn run(inv: &Invocation) -> CmdResult {
    let args = BootstrapArgs {
        region: opt(inv, "region"),
        profile: opt(inv, "profile"),
        interactive: inv.flag("interactive"),
        stage: opt(inv, "stage"),
        pipeline_user: opt(inv, "pipeline_user"),
        pipeline_execution_role: opt(inv, "pipeline_execution_role"),
        cloudformation_execution_role: opt(inv, "cloudformation_execution_role"),
        bucket: opt(inv, "bucket"),
        create_image_repository: inv.flag("create_image_repository"),
        image_repository: opt(inv, "image_repository"),
        confirm_changeset: inv.flag("confirm_changeset"),
        permissions_provider: opt(inv, "permissions_provider"),
        oidc_provider_url: opt(inv, "oidc_provider_url"),
        oidc_client_id: opt(inv, "oidc_client_id"),
        github_org: opt(inv, "github_org"),
        github_repo: opt(inv, "github_repo"),
        deployment_branch: opt(inv, "deployment_branch"),
        oidc_provider: opt(inv, "oidc_provider"),
        gitlab_group: opt(inv, "gitlab_group"),
        gitlab_project: opt(inv, "gitlab_project"),
        bitbucket_repo_uuid: opt(inv, "bitbucket_repo_uuid"),
        cicd_provider: opt(inv, "cicd_provider"),
    };
    do_cli(args, true).await
}

/// Truthy (`if x:`): set and not empty.
fn some(v: &Option<String>) -> Option<&str> {
    v.as_deref().filter(|s| !s.is_empty())
}

/// `x if x else y` (`update_values`).
fn keep(current: &mut Option<String>, saved: Option<String>) {
    if saved.as_deref().is_some_and(|s| !s.is_empty()) {
        *current = saved;
    }
}

#[derive(Debug, Clone, Default)]
struct Oidc {
    provider_url: Option<String>,
    client_id: Option<String>,
    provider: Option<String>,
    github_org: Option<String>,
    github_repo: Option<String>,
    deployment_branch: Option<String>,
    gitlab_group: Option<String>,
    gitlab_project: Option<String>,
    bitbucket_repo_uuid: Option<String>,
}

/// `PipelineOidcProvider`: the verified parameters (in save order) and the subject claim.
struct PipelineOidcProvider {
    params: Vec<(&'static str, Option<String>)>,
    name: &'static str,
}

impl PipelineOidcProvider {
    fn new(o: &Oidc) -> CmdResult<Self> {
        let mut params = vec![
            ("oidc-provider-url", o.provider_url.clone()),
            ("oidc-client-id", o.client_id.clone()),
        ];
        let name = match o.provider.as_deref() {
            Some(GITHUB_ACTIONS) => {
                params.push(("github-org", o.github_org.clone()));
                params.push(("github-repo", o.github_repo.clone()));
                params.push(("deployment-branch", o.deployment_branch.clone()));
                GITHUB_ACTIONS
            }
            Some(GITLAB) => {
                params.push(("gitlab-project", o.gitlab_project.clone()));
                params.push(("gitlab-group", o.gitlab_group.clone()));
                params.push(("deployment-branch", o.deployment_branch.clone()));
                GITLAB
            }
            Some(BITBUCKET) => {
                params.push(("bitbucket-repo-uuid", o.bitbucket_repo_uuid.clone()));
                BITBUCKET
            }
            _ => {
                return Err(CmdError::Usage(
                    "Missing required parameter '--oidc-provider'".into(),
                ))
            }
        };
        let mut missing = String::new();
        for (k, v) in &params {
            if some(v).is_none() {
                missing.push_str(&format!("Missing required parameter '--{k}'\n"));
            }
        }
        if !missing.is_empty() {
            return Err(CmdError::Usage(format!("\n{missing}")));
        }
        Ok(PipelineOidcProvider { params, name })
    }

    fn get(&self, k: &str) -> &str {
        self.params
            .iter()
            .find(|(n, _)| *n == k)
            .and_then(|(_, v)| v.as_deref())
            .unwrap_or("")
    }

    fn subject_claim(&self) -> String {
        match self.name {
            GITHUB_ACTIONS => format!(
                "repo:{}/{}:ref:refs/heads/{}",
                self.get("github-org"),
                self.get("github-repo"),
                self.get("deployment-branch")
            ),
            GITLAB => format!(
                "project_path:{}/{}:ref_type:branch:ref:{}",
                self.get("gitlab-group"),
                self.get("gitlab-project"),
                self.get("deployment-branch")
            ),
            _ => format!("{}:*", self.get("bitbucket-repo-uuid")),
        }
    }

    fn save(&self, cfg: &mut SamConfig) {
        for (k, v) in &self.params {
            put(
                cfg,
                &k.replace('-', "_"),
                v.as_deref().unwrap_or(""),
                "default",
            );
        }
        put(cfg, "oidc_provider", self.name, "default");
        put(cfg, "permissions_provider", OPENID_CONNECT_SAVED, "default");
    }
}

fn put(cfg: &mut SamConfig, key: &str, value: &str, env: &str) {
    cfg.put(
        CMD_NAMES,
        "parameters",
        key,
        serde_json::Value::String(value.into()),
        env,
    )
}

/// `_load_config_values`: `[default.pipeline_bootstrap.parameters]` of pipelineconfig.toml.
fn load_config_values() -> serde_json::Map<String, serde_json::Value> {
    let path = Path::new(PIPELINE_CONFIG_DIR).join(PIPELINE_CONFIG_FILENAME);
    if !path.exists() {
        return Default::default();
    }
    SamConfig::new(PIPELINE_CONFIG_DIR, Some(PIPELINE_CONFIG_FILENAME))
        .ok()
        .map(|c| c.get_all(CMD_NAMES, "parameters", "default"))
        .unwrap_or_default()
}

fn cfg_str(m: &serde_json::Map<String, serde_json::Value>, k: &str) -> Option<String> {
    match m.get(k)? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Null => None,
        other => Some(other.to_string()),
    }
}

pub async fn do_cli(mut a: BootstrapArgs, standalone: bool) -> CmdResult {
    let config = load_config_values();
    if a.pipeline_user.as_deref().is_none_or(str::is_empty)
        && a.permissions_provider.as_deref() != Some(OPEN_ID_CONNECT)
    {
        a.pipeline_user = cfg_str(&config, "pipeline_user");
    }
    let mut enable_oidc_option = false;
    if some(&a.cicd_provider).is_none()
        || OIDC_SUPPORTED.contains(&a.cicd_provider.as_deref().unwrap_or(""))
    {
        enable_oidc_option = true;
        // Upstream overwrites --oidc-provider with --cicd-provider (None when absent).
        a.oidc_provider = a.cicd_provider.clone();
    }
    let mut oidc = Oidc {
        provider_url: a.oidc_provider_url.clone(),
        client_id: a.oidc_client_id.clone(),
        provider: a.oidc_provider.clone(),
        github_org: a.github_org.clone(),
        github_repo: a.github_repo.clone(),
        deployment_branch: a.deployment_branch.clone(),
        gitlab_group: a.gitlab_group.clone(),
        gitlab_project: a.gitlab_project.clone(),
        bitbucket_repo_uuid: a.bitbucket_repo_uuid.clone(),
    };
    // GitLab and GitHub keep their own deployment branch upstream; one field is enough
    // because only the chosen provider's is ever read.
    if !config.is_empty() {
        match cfg_str(&config, "permissions_provider").as_deref() {
            Some(OPENID_CONNECT_SAVED) => {
                a.permissions_provider = Some(OPEN_ID_CONNECT.into());
                keep(&mut oidc.provider, cfg_str(&config, "oidc_provider"));
                keep(
                    &mut oidc.provider_url,
                    cfg_str(&config, "oidc_provider_url"),
                );
                keep(&mut oidc.client_id, cfg_str(&config, "oidc_client_id"));
                keep(&mut oidc.github_org, cfg_str(&config, "github_org"));
                keep(&mut oidc.github_repo, cfg_str(&config, "github_repo"));
                keep(
                    &mut oidc.deployment_branch,
                    cfg_str(&config, "deployment_branch"),
                );
                keep(&mut oidc.gitlab_group, cfg_str(&config, "gitlab_group"));
                keep(&mut oidc.gitlab_project, cfg_str(&config, "gitlab_project"));
                keep(
                    &mut oidc.bitbucket_repo_uuid,
                    cfg_str(&config, "bitbucket_repo_uuid"),
                );
            }
            Some("AWS IAM") => a.permissions_provider = Some(IAM.into()),
            _ => {}
        }
    }

    if a.interactive {
        if standalone {
            echo("\nsam pipeline bootstrap generates the required AWS infrastructure resources to connect\nto your CI/CD system. This step must be run for each deployment stage in your pipeline,\nprior to running the sam pipeline init command.\n\nWe will ask for [1] stage definition, [2] account details, and\n[3] references to existing resources in order to bootstrap these pipeline resources.\n");
        }
        Guided {
            a: &mut a,
            oidc: &mut oidc,
            enable_oidc_option,
        }
        .run()
        .await?;
    }

    let use_oidc = a.permissions_provider.as_deref() == Some(OPEN_ID_CONNECT);
    let mut pipeline_oidc = None;
    let mut subject_claim = None;
    if use_oidc {
        let p = PipelineOidcProvider::new(&oidc)?;
        subject_claim = Some(p.subject_claim());
        pipeline_oidc = Some(p);
    }
    let Some(name) = some(&a.stage).map(str::to_owned) else {
        return Err(CmdError::Usage(
            "Missing required parameter '--stage'".into(),
        ));
    };
    let mut stage = Stage {
        name,
        use_oidc,
        profile: a.profile.clone(),
        region: a.region.clone(),
        pipeline_user: Res::new(&a.pipeline_user, "Pipeline IAM user"),
        pipeline_execution_role: Res::new(&a.pipeline_execution_role, "Pipeline execution role"),
        cloudformation_execution_role: Res::new(
            &a.cloudformation_execution_role,
            "CloudFormation execution role",
        ),
        artifacts_bucket: Res::new(&a.bucket, "Artifact bucket"),
        create_image_repository: a.create_image_repository,
        image_repository: Res::new(&a.image_repository, "ECR image repository"),
        oidc_provider: Res::new(&None, "IAM OIDC Identity Provider"),
        oidc_provider_url: oidc.provider_url.clone(),
        oidc_client_id: oidc.client_id.clone(),
        subject_claim,
        access_key: None,
    };
    if stage.bootstrap(a.confirm_changeset).await? {
        stage.print_resources_summary();
        // `save_config_safe`: any failure is swallowed.
        let _ = stage.save_config(pipeline_oidc.as_ref());
        echo("View the definition in .aws-sam/pipeline/pipelineconfig.toml,\nrun sam pipeline bootstrap to generate another set of resources, or proceed to\nsam pipeline init to create your pipeline configuration file.\n");
        if !stage.pipeline_user.user_provided && !stage.use_oidc {
            echo(&format!("Before running sam pipeline init, we recommend first setting up AWS credentials\nin your CI/CD account. Read more about how to do so with your provider in\n{CONFIG_AWS_CRED_ON_CICD_URL}.\n"));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Guided context

struct Guided<'a> {
    a: &'a mut BootstrapArgs,
    oidc: &'a mut Oidc,
    enable_oidc_option: bool,
}

/// botocore's `Session().available_profiles`: config-file profiles, then credentials-file
/// sections not already listed.
fn available_profiles() -> Vec<String> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let read = |var: &str, default: &str| {
        let file = env(var)
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(crate::spec::Dflt::home_path(default)));
        std::fs::read_to_string(file).unwrap_or_default()
    };
    let sections = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|l| !l.starts_with([' ', '\t']))
            .filter_map(|l| {
                l.trim()
                    .strip_prefix('[')
                    .and_then(|l| l.strip_suffix(']'))
                    .map(|n| n.trim().to_owned())
            })
            .collect()
    };
    let mut out: Vec<String> = Vec::new();
    for s in sections(&read("AWS_CONFIG_FILE", ".aws/config")) {
        let name = match s.strip_prefix("profile ") {
            Some(p) => p.trim().to_owned(),
            None if s == "default" => s,
            None => continue,
        };
        if !out.contains(&name) {
            out.push(name);
        }
    }
    for s in sections(&read("AWS_SHARED_CREDENTIALS_FILE", ".aws/credentials")) {
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

/// `get_current_account_id(profile)`.
pub async fn current_account_id(profile: Option<&str>) -> CmdResult<String> {
    let cfg = sam_deploy::sdk::load_config(None, profile.map(str::to_owned)).await;
    let sts = aws_sdk_sts::Client::new(&cfg);
    match sts.get_caller_identity().send().await {
        Ok(r) => r
            .account
            .ok_or_else(|| user("Cannot identify account based on configured credentials.")),
        Err(e) if e.code() == Some("InvalidClientTokenId") => Err(user(
            "Cannot identify account due to invalid configured credentials.",
        )),
        Err(_) => Err(user(
            "Cannot identify account based on configured credentials.",
        )),
    }
}

fn err_message(e: CmdError) -> CmdResult<String> {
    match e {
        CmdError::Sam(sam_common::Error::User(m)) => Ok(m),
        other => Err(other),
    }
}

impl Guided<'_> {
    fn prompt_stage(&mut self) -> CmdResult {
        echo("Enter a configuration name for this stage. This will be referenced later when you use the sam pipeline init command:");
        let v = Prompt::new("Stage configuration name")
            .default(self.a.stage.as_deref())
            .ask()?;
        self.a.stage = Some(v);
        Ok(())
    }

    async fn prompt_account_id(&mut self) -> CmdResult {
        loop {
            let profiles = available_profiles();
            echo("The following AWS credential sources are available to use.");
            echo(&format!("To know more about configuration AWS credentials, visit the link below:\n{CONFIG_AWS_CRED_DOC_URL}                "));
            let has_env = std::env::var("AWS_ACCESS_KEY_ID").is_ok_and(|v| !v.is_empty())
                && std::env::var("AWS_SECRET_ACCESS_KEY").is_ok_and(|v| !v.is_empty());
            echo(&format!(
                "\t1 - Environment variables{}",
                if has_env { "" } else { " (not available)" }
            ));
            for (i, p) in profiles.iter().enumerate() {
                echo(&format!("\t{} - {p} (named profile)", i + 2));
            }
            echo("\tq - Quit and configure AWS credentials");
            let mut choices: Vec<String> = Vec::new();
            if has_env {
                choices.push("1".into());
            }
            choices.extend((0..profiles.len()).map(|i| (i + 2).to_string()));
            choices.push("q".into());
            let answer = Prompt::new("Select a credential source to associate with this stage")
                .choices(&choices)
                .hide_choices()
                .hide_default()
                .ask()?;
            if answer == "q" {
                let _ = std::io::Write::flush(&mut std::io::stdout());
                return Err(CmdError::Exit(0));
            } else if answer == "1" {
                self.a.profile = None;
            } else {
                let i: usize = answer.parse().unwrap_or(2);
                self.a.profile = profiles.get(i - 2).cloned();
            }
            match current_account_id(self.a.profile.as_deref()).await {
                Ok(id) => {
                    echo(&format!(
                        "Associated account {id} with configuration {}.",
                        self.a.stage.as_deref().unwrap_or("None")
                    ));
                    return Ok(());
                }
                Err(e) => echo(&format!("{}\n", err_message(e)?)),
            }
        }
    }

    fn prompt_region(&mut self) -> CmdResult {
        let d = crate::params::default_aws_region(self.a.profile.as_deref());
        let v = Prompt::new("Enter the region in which you want these resources to be created")
            .default(Some(&d))
            .ask()?;
        self.a.region = Some(v);
        Ok(())
    }

    fn prompt_arn(text: &str) -> CmdResult<Option<String>> {
        Prompt::new(text).default(Some("")).ask().map(Some)
    }

    fn prompt_pipeline_user(&mut self) -> CmdResult {
        self.a.pipeline_user = Self::prompt_arn(
            "Enter the pipeline IAM user ARN if you have previously created one, or we will create one for you",
        )?;
        Ok(())
    }
    fn prompt_exec_role(&mut self) -> CmdResult {
        self.a.pipeline_execution_role = Self::prompt_arn("Enter the pipeline execution role ARN if you have previously created one, or we will create one for you")?;
        Ok(())
    }
    fn prompt_cfn_role(&mut self) -> CmdResult {
        self.a.cloudformation_execution_role = Self::prompt_arn("Enter the CloudFormation execution role ARN if you have previously created one, or we will create one for you")?;
        Ok(())
    }
    fn prompt_bucket(&mut self) -> CmdResult {
        self.a.bucket = Self::prompt_arn("Please enter the artifact bucket ARN for your Lambda function. If you do not have a bucket, we will create one for you")?;
        Ok(())
    }
    fn prompt_image_repository(&mut self) -> CmdResult {
        if confirm(
            "Does your application contain any IMAGE type Lambda functions?",
            false,
        )? {
            self.a.image_repository = Self::prompt_arn("Please enter the ECR image repository ARN(s) for your Image type function(s).If you do not yet have a repository, we will create one for you")?;
            self.a.create_image_repository = some(&self.a.image_repository).is_none();
        } else {
            self.a.create_image_repository = false;
        }
        Ok(())
    }

    fn prompt_permissions_provider(&mut self) -> CmdResult {
        echo("Select a user permissions provider:");
        echo("\t1 - IAM (default)");
        echo("\t2 - OpenID Connect (OIDC)");
        let c = vec!["1".to_string(), "2".to_string()];
        let v = Prompt::new("Choice")
            .choices(&c)
            .hide_default()
            .default(Some("1"))
            .ask()?;
        self.a.permissions_provider = Some(if v == "2" { OPEN_ID_CONNECT } else { IAM }.into());
        Ok(())
    }

    fn prompt_oidc_provider(&mut self) -> CmdResult {
        echo("Select an OIDC provider:");
        echo("\t1 - GitHub Actions");
        echo("\t2 - GitLab");
        echo("\t3 - Bitbucket");
        let c: Vec<String> = ["1", "2", "3"].iter().map(|s| s.to_string()).collect();
        let v = Prompt::new("Choice").choices(&c).hide_default().ask()?;
        self.oidc.provider = Some(
            match v.as_str() {
                "1" => GITHUB_ACTIONS,
                "2" => GITLAB,
                _ => BITBUCKET,
            }
            .into(),
        );
        Ok(())
    }

    fn default_url(&self) -> Option<&'static str> {
        match self.oidc.provider.as_deref() {
            Some(GITHUB_ACTIONS) => Some("https://token.actions.githubusercontent.com"),
            Some(GITLAB) => Some("https://gitlab.com"),
            _ => None,
        }
    }
    fn default_client_id(&self) -> Option<&'static str> {
        match self.oidc.provider.as_deref() {
            Some(GITHUB_ACTIONS) => Some("sts.amazonaws.com"),
            Some(GITLAB) => Some("https://gitlab.com"),
            _ => None,
        }
    }
    fn prompt_oidc_url(&mut self) -> CmdResult {
        let d = self.default_url();
        self.oidc.provider_url = Some(
            Prompt::new("Enter the URL of the OIDC provider")
                .default(d)
                .ask()?,
        );
        Ok(())
    }
    fn prompt_oidc_client_id(&mut self) -> CmdResult {
        let d = self.default_client_id();
        self.oidc.client_id = Some(
            Prompt::new("Enter the OIDC client ID (sometimes called audience)")
                .default(d)
                .ask()?,
        );
        Ok(())
    }
    fn prompt_github_org(&mut self) -> CmdResult {
        self.oidc.github_org = Some(Prompt::new("Enter the GitHub organization that the code repository belongs to. If there is no organization enter your username instead").ask()?);
        Ok(())
    }
    fn prompt_github_repo(&mut self) -> CmdResult {
        self.oidc.github_repo = Some(Prompt::new("Enter GitHub repository name").ask()?);
        Ok(())
    }
    fn prompt_gitlab_group(&mut self) -> CmdResult {
        self.oidc.gitlab_group = Some(Prompt::new("Enter the GitLab group that the code repository belongs to. If there is no group enter your username instead").ask()?);
        Ok(())
    }
    fn prompt_gitlab_project(&mut self) -> CmdResult {
        self.oidc.gitlab_project = Some(Prompt::new("Enter GitLab project name").ask()?);
        Ok(())
    }
    fn prompt_bitbucket_uuid(&mut self) -> CmdResult {
        self.oidc.bitbucket_repo_uuid =
            Some(Prompt::new("Enter the Bitbucket repository UUID").ask()?);
        Ok(())
    }
    fn prompt_branch(&mut self) -> CmdResult {
        self.oidc.deployment_branch = Some(
            Prompt::new("Enter the name of the branch that deployments will occur from")
                .default(Some("main"))
                .ask()?,
        );
        Ok(())
    }

    fn prompt_subject_claim(&mut self) -> CmdResult {
        match self.oidc.provider.as_deref() {
            Some(GITHUB_ACTIONS) => {
                if some(&self.oidc.github_org).is_none() {
                    self.prompt_github_org()?;
                }
                if some(&self.oidc.github_repo).is_none() {
                    self.prompt_github_repo()?;
                }
                if some(&self.oidc.deployment_branch).is_none() {
                    self.prompt_branch()?;
                }
            }
            Some(GITLAB) => {
                if some(&self.oidc.gitlab_group).is_none() {
                    self.prompt_gitlab_group()?;
                }
                if some(&self.oidc.gitlab_project).is_none() {
                    self.prompt_gitlab_project()?;
                }
                if some(&self.oidc.deployment_branch).is_none() {
                    self.prompt_branch()?;
                }
            }
            Some(BITBUCKET) => {
                if some(&self.oidc.bitbucket_repo_uuid).is_none() {
                    self.prompt_bitbucket_uuid()?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn validate_oidc_url(&mut self) -> CmdResult {
        while some(&self.oidc.provider_url).is_none() {
            echo("Please enter the URL of the OIDC provider");
            self.prompt_oidc_url()?;
        }
        while !self
            .oidc
            .provider_url
            .as_deref()
            .unwrap_or("")
            .contains("https://")
        {
            echo("Please ensure the OIDC URL begins with 'https://'");
            self.prompt_oidc_url()?;
        }
        Ok(())
    }

    fn py(v: &Option<String>) -> &str {
        v.as_deref().unwrap_or("None")
    }

    /// `_get_user_inputs`: the summary rows, each with the prompt that edits it.
    async fn summary(&self) -> CmdResult<Vec<(String, Edit)>> {
        let a = &self.a;
        let o = &self.oidc;
        let mut rows = vec![
            (
                format!(
                    "Account: {}",
                    current_account_id(a.profile.as_deref()).await?
                ),
                Edit::Account,
            ),
            (
                format!("Stage configuration name: {}", Self::py(&a.stage)),
                Edit::Stage,
            ),
            (format!("Region: {}", Self::py(&a.region)), Edit::Region),
        ];
        if a.permissions_provider.as_deref() == Some(OPEN_ID_CONNECT) {
            rows.push((
                format!("OIDC identity provider URL: {}", Self::py(&o.provider_url)),
                Edit::OidcUrl,
            ));
            rows.push((
                format!("OIDC client ID: {}", Self::py(&o.client_id)),
                Edit::OidcClientId,
            ));
            match o.provider.as_deref() {
                Some(GITHUB_ACTIONS) => {
                    rows.push((
                        format!("GitHub organization: {}", Self::py(&o.github_org)),
                        Edit::GithubOrg,
                    ));
                    rows.push((
                        format!("GitHub repository: {}", Self::py(&o.github_repo)),
                        Edit::GithubRepo,
                    ));
                    rows.push((
                        format!("Deployment branch:  {}", Self::py(&o.deployment_branch)),
                        Edit::Branch,
                    ));
                }
                Some(GITLAB) => {
                    rows.push((
                        format!("GitLab group: {}", Self::py(&o.gitlab_group)),
                        Edit::GitlabGroup,
                    ));
                    rows.push((
                        format!("GitLab project: {}", Self::py(&o.gitlab_project)),
                        Edit::GitlabProject,
                    ));
                    rows.push((
                        format!("Deployment branch: {}", Self::py(&o.deployment_branch)),
                        Edit::Branch,
                    ));
                }
                Some(BITBUCKET) => rows.push((
                    format!(
                        "Bitbucket repository UUID: {}",
                        Self::py(&o.bitbucket_repo_uuid)
                    ),
                    Edit::BitbucketUuid,
                )),
                _ => {}
            }
        } else {
            rows.push((
                match some(&a.pipeline_user) {
                    Some(u) => format!("Pipeline user ARN: {u}"),
                    None => "Pipeline user: [to be created]".into(),
                },
                Edit::PipelineUser,
            ));
        }
        let arn_row = |v: &Option<String>, with: &str, without: String| match some(v) {
            Some(x) => format!("{with}: {x}"),
            None => without,
        };
        rows.push((
            arn_row(
                &a.pipeline_execution_role,
                "Pipeline execution role ARN",
                "Pipeline execution role: [to be created]".into(),
            ),
            Edit::ExecRole,
        ));
        rows.push((
            arn_row(
                &a.cloudformation_execution_role,
                "CloudFormation execution role ARN",
                "CloudFormation execution role: [to be created]".into(),
            ),
            Edit::CfnRole,
        ));
        rows.push((
            arn_row(
                &a.bucket,
                "Artifacts bucket ARN",
                "Artifacts bucket: [to be created]".into(),
            ),
            Edit::Bucket,
        ));
        rows.push((
            arn_row(
                &a.image_repository,
                "ECR image repository ARN",
                format!(
                    "ECR image repository: [{}]",
                    if a.create_image_repository {
                        "to be created"
                    } else {
                        "skipped"
                    }
                ),
            ),
            Edit::ImageRepo,
        ));
        Ok(rows)
    }

    async fn edit(&mut self, e: Edit) -> CmdResult {
        match e {
            Edit::Account => self.prompt_account_id().await,
            Edit::Stage => self.prompt_stage(),
            Edit::Region => self.prompt_region(),
            Edit::OidcUrl => self.prompt_oidc_url(),
            Edit::OidcClientId => self.prompt_oidc_client_id(),
            Edit::GithubOrg => self.prompt_github_org(),
            Edit::GithubRepo => self.prompt_github_repo(),
            Edit::GitlabGroup => self.prompt_gitlab_group(),
            Edit::GitlabProject => self.prompt_gitlab_project(),
            Edit::BitbucketUuid => self.prompt_bitbucket_uuid(),
            Edit::Branch => self.prompt_branch(),
            Edit::PipelineUser => self.prompt_pipeline_user(),
            Edit::ExecRole => self.prompt_exec_role(),
            Edit::CfnRole => self.prompt_cfn_role(),
            Edit::Bucket => self.prompt_bucket(),
            Edit::ImageRepo => self.prompt_image_repository(),
        }
    }

    async fn run(&mut self) -> CmdResult {
        echo("[1] Stage definition");
        match some(&self.a.stage) {
            Some(s) => echo(&format!("Stage configuration name: {s}")),
            None => self.prompt_stage()?,
        }
        echo("");
        echo("[2] Account details");
        self.prompt_account_id().await?;
        echo("");
        if some(&self.a.region).is_none() {
            self.prompt_region()?;
        }
        let oidc = |s: &Self| s.a.permissions_provider.as_deref() == Some(OPEN_ID_CONNECT);
        if self.enable_oidc_option && !oidc(self) && some(&self.a.pipeline_user).is_none() {
            self.prompt_permissions_provider()?;
        }
        if oidc(self) {
            if some(&self.oidc.provider).is_none() {
                self.prompt_oidc_provider()?;
            }
            if some(&self.oidc.provider_url).is_none() {
                self.prompt_oidc_url()?;
            }
            self.validate_oidc_url()?;
            if some(&self.oidc.client_id).is_none() {
                self.prompt_oidc_client_id()?;
            }
            self.prompt_subject_claim()?;
        } else if let Some(u) = some(&self.a.pipeline_user) {
            echo(&format!("Pipeline IAM user ARN: {u}"));
        } else {
            self.prompt_pipeline_user()?;
        }
        echo("");
        echo("[3] Reference application build resources");
        match some(&self.a.pipeline_execution_role) {
            Some(r) => echo(&format!("Pipeline execution role ARN: {r}")),
            None => self.prompt_exec_role()?,
        }
        match some(&self.a.cloudformation_execution_role) {
            Some(r) => echo(&format!("CloudFormation execution role ARN: {r}")),
            None => self.prompt_cfn_role()?,
        }
        if some(&self.a.bucket).is_some() {
            // Upstream prints the CloudFormation execution role here.
            echo(&format!(
                "Artifacts bucket ARN: {}",
                Self::py(&self.a.cloudformation_execution_role)
            ));
        } else {
            self.prompt_bucket()?;
        }
        match some(&self.a.image_repository) {
            Some(r) => echo(&format!("ECR image repository ARN: {r}")),
            None => self.prompt_image_repository()?,
        }
        echo("");
        echo("[4] Summary");
        loop {
            let rows = self.summary().await?;
            echo("Below is the summary of the answers:");
            for (i, (text, _)) in rows.iter().enumerate() {
                echo(&format!("\t{} - {text}", i + 1));
            }
            let choices: Vec<String> = (0..=rows.len()).map(|i| i.to_string()).collect();
            let v = Prompt::new(
                "Press enter to confirm the values above, or select an item to edit the value",
            )
            .default(Some("0"))
            .hide_choices()
            .hide_default()
            .choices(&choices)
            .ask()?;
            echo("");
            let i: usize = v.parse().unwrap_or(0);
            if i == 0 {
                break;
            }
            self.edit(rows[i - 1].1).await?;
            echo("");
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Edit {
    Account,
    Stage,
    Region,
    OidcUrl,
    OidcClientId,
    GithubOrg,
    GithubRepo,
    GitlabGroup,
    GitlabProject,
    BitbucketUuid,
    Branch,
    PipelineUser,
    ExecRole,
    CfnRole,
    Bucket,
    ImageRepo,
}

// ---------------------------------------------------------------------------------------
// Stage

/// `Resource`: an ARN, its comment, and whether the user provided it.
#[derive(Debug, Clone)]
struct Res {
    arn: Option<String>,
    comment: &'static str,
    user_provided: bool,
}

impl Res {
    fn new(arn: &Option<String>, comment: &'static str) -> Self {
        Res {
            arn: arn.clone(),
            comment,
            user_provided: some(arn).is_some(),
        }
    }
}

/// `ARNParts`: `(resource_type, resource_id, account, region)`, or `None` (`InvalidArnValue`).
fn arn_parts(arn: &str) -> Option<(String, String, String, String)> {
    let re = regex::Regex::new(
        r"^arn:([a-zA-Z0-9_-]+):([a-zA-Z0-9_-]+):([a-zA-Z0-9_-]*):([a-zA-Z0-9_-]*)(?::([a-zA-Z0-9_-]+))?(?::(.+))",
    )
    .expect("static regex");
    let c = re.captures(arn)?;
    let g = |i: usize| c.get(i).map(|m| m.as_str().to_owned()).unwrap_or_default();
    let (rtype, rid) = if c.get(5).is_some() {
        (g(5), g(6))
    } else if g(6).contains('/') {
        let s = g(6);
        let (a, b) = s.split_once('/').unwrap_or_default();
        (a.to_owned(), b.to_owned())
    } else {
        (String::new(), g(6))
    };
    Some((rtype, rid, g(4), g(3)))
}

struct Stage {
    name: String,
    use_oidc: bool,
    profile: Option<String>,
    region: Option<String>,
    pipeline_user: Res,
    pipeline_execution_role: Res,
    cloudformation_execution_role: Res,
    artifacts_bucket: Res,
    create_image_repository: bool,
    image_repository: Res,
    oidc_provider: Res,
    oidc_provider_url: Option<String>,
    oidc_client_id: Option<String>,
    subject_claim: Option<String>,
    access_key: Option<(String, String)>,
}

/// `str(ClientError)` of an SDK call.
fn sdk_error<E, R>(op: &str, e: &aws_sdk_cloudformation::error::SdkError<E, R>) -> String
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
    R: std::fmt::Debug,
{
    match (e.code(), e.message()) {
        (Some(code), msg) => format!(
            "An error occurred ({code}) when calling the {op} operation: {}",
            msg.unwrap_or("")
        ),
        _ => {
            let mut s = e.to_string();
            let mut src = std::error::Error::source(e);
            while let Some(x) = src {
                s = x.to_string();
                src = x.source();
            }
            s
        }
    }
}

impl Stage {
    fn resources(&self) -> Vec<&Res> {
        let mut r = vec![
            &self.pipeline_execution_role,
            &self.cloudformation_execution_role,
            &self.artifacts_bucket,
        ];
        if self.use_oidc {
            r.push(&self.oidc_provider);
        } else {
            r.push(&self.pipeline_user);
        }
        if self.create_image_repository || some(&self.image_repository.arn).is_some() {
            r.push(&self.image_repository);
        }
        r
    }

    fn missing_resources_msg(&self) -> String {
        let mut c: Vec<&str> = Vec::new();
        if !(self.pipeline_user.user_provided || self.use_oidc) {
            c.push(self.pipeline_user.comment);
        }
        if self.use_oidc {
            c.push(self.oidc_provider.comment);
        }
        for r in [
            &self.pipeline_execution_role,
            &self.cloudformation_execution_role,
            &self.artifacts_bucket,
        ] {
            if !r.user_provided {
                c.push(r.comment);
            }
        }
        if !(self.image_repository.user_provided || !self.create_image_repository) {
            c.push(self.image_repository.comment);
        }
        c.iter()
            .map(|x| format!("\t- {x}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn stack_name(&self) -> String {
        let re = regex::Regex::new("[^0-9a-zA-Z]+").expect("static regex");
        format!(
            "aws-sam-cli-managed-{}-pipeline-resources",
            re.replace_all(&self.name, "-")
        )
    }

    async fn sdk_config(&self) -> aws_config::SdkConfig {
        sam_deploy::sdk::load_config(self.region.clone(), self.profile.clone()).await
    }

    async fn bootstrap(&mut self, confirm_changeset: bool) -> CmdResult<bool> {
        if self.resources().iter().all(|r| r.user_provided) {
            echo(&format!(
                "\nAll required resources for the {} configuration exist, skipping creation.",
                self.name
            ));
            return Ok(true);
        }
        echo(&format!(
            "This will create the following required resources for the '{}' configuration: \n{}",
            self.name,
            self.missing_resources_msg()
        ));
        if confirm_changeset && !confirm("Should we proceed with the creation?", false)? {
            echo("Canceling pipeline bootstrap creation.");
            return Ok(false);
        }
        let stack_name = self.stack_name();
        let cfg = self.sdk_config().await;
        let mut create_new_oidc = false;
        if self.use_oidc {
            create_new_oidc = self.should_create_new_provider(&cfg, &stack_name).await?;
            if create_new_oidc {
                // shortcut: the thumbprint comes from a TLS connection to the provider's
                // jwks host (requests + pyOpenSSL upstream); not ported yet.
                return Err(CmdError::Sam(sam_common::Error::NotImplemented(
                    "sam pipeline bootstrap: creating a new IAM OIDC identity provider (downloading the provider's TLS certificate thumbprint)".into(),
                )));
            }
        }
        let b = |v: bool| if v { "true" } else { "false" }.to_owned();
        let params: Vec<(&str, String)> = vec![
            (
                "PipelineUserArn",
                self.pipeline_user.arn.clone().unwrap_or_default(),
            ),
            (
                "PipelineExecutionRoleArn",
                self.pipeline_execution_role.arn.clone().unwrap_or_default(),
            ),
            (
                "CloudFormationExecutionRoleArn",
                self.cloudformation_execution_role
                    .arn
                    .clone()
                    .unwrap_or_default(),
            ),
            (
                "ArtifactsBucketArn",
                self.artifacts_bucket.arn.clone().unwrap_or_default(),
            ),
            ("CreateImageRepository", b(self.create_image_repository)),
            (
                "ImageRepositoryArn",
                self.image_repository.arn.clone().unwrap_or_default(),
            ),
            ("IdentityProviderThumbprint", String::new()),
            (
                "OidcClientId",
                self.oidc_client_id.clone().unwrap_or_default(),
            ),
            (
                "OidcProviderUrl",
                self.oidc_provider_url.clone().unwrap_or_default(),
            ),
            ("UseOidcProvider", b(self.use_oidc)),
            (
                "SubjectClaim",
                self.subject_claim.clone().unwrap_or_default(),
            ),
            ("CreateNewOidcProvider", b(create_new_oidc)),
        ];
        let cfn = aws_sdk_cloudformation::Client::new(&cfg);
        let outputs = update_stack(&cfn, &stack_name, &params).await?;
        let out = |k: &str| outputs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        if !self.use_oidc {
            let secret = out("PipelineUserSecretKey");
            self.pipeline_user.arn = out("PipelineUser");
            if let Some(id) = secret.filter(|s| !s.is_empty()) {
                self.access_key = Some(self.secret_pair(&id).await?);
            }
        }
        self.pipeline_execution_role.arn = out("PipelineExecutionRole");
        self.cloudformation_execution_role.arn = out("CloudFormationExecutionRole");
        self.artifacts_bucket.arn = out("ArtifactsBucket");
        self.image_repository.arn = out("ImageRepository");
        Ok(true)
    }

    async fn should_create_new_provider(
        &self,
        cfg: &aws_config::SdkConfig,
        stack_name: &str,
    ) -> CmdResult<bool> {
        let Some(url) = some(&self.oidc_provider_url) else {
            return Ok(false);
        };
        let iam = aws_sdk_iam::Client::new(cfg);
        let cfn = aws_sdk_cloudformation::Client::new(cfg);
        let providers = iam
            .list_open_id_connect_providers()
            .send()
            .await
            .map_err(|e| user(sdk_error("ListOpenIDConnectProviders", &e)))?;
        let url = url.replace("https://", "");
        for p in providers.open_id_connect_provider_list() {
            if p.arn().unwrap_or("").contains(&url) {
                return match cfn
                    .describe_stack_resource()
                    .stack_name(stack_name)
                    .logical_resource_id("OidcProvider")
                    .send()
                    .await
                {
                    Ok(r) => Ok(r
                        .stack_resource_detail()
                        .and_then(|d| d.physical_resource_id())
                        .unwrap_or("")
                        .contains(&url)),
                    Err(e) => {
                        let msg = sdk_error("DescribeStackResource", &e);
                        if msg.contains("does not exist") {
                            Ok(false)
                        } else {
                            Err(user(msg))
                        }
                    }
                };
            }
        }
        Ok(true)
    }

    async fn secret_pair(&self, id: &str) -> CmdResult<(String, String)> {
        let cfg = self.sdk_config().await;
        let sm = aws_sdk_secretsmanager::Client::new(&cfg);
        let r = sm
            .get_secret_value()
            .secret_id(id)
            .send()
            .await
            .map_err(|e| user(sdk_error("GetSecretValue", &e)))?;
        let v: serde_json::Value = serde_json::from_str(r.secret_string().unwrap_or(""))
            .map_err(|e| user(e.to_string()))?;
        let g = |k: &str| v[k].as_str().unwrap_or("").to_owned();
        Ok((g("aws_access_key_id"), g("aws_secret_access_key")))
    }

    fn print_resources_summary(&self) {
        let created: Vec<&Res> = self
            .resources()
            .into_iter()
            .filter(|r| !r.user_provided)
            .collect();
        if !created.is_empty() {
            echo("The following resources were created in your account:");
            for r in created {
                echo(&format!("\t- {}", r.comment));
            }
        }
        if !self.pipeline_user.user_provided && !self.use_oidc {
            let (k, s) = self
                .access_key
                .clone()
                .unwrap_or_else(|| ("None".into(), "None".into()));
            echo("Pipeline IAM user credential:");
            echo(&format!("\tAWS_ACCESS_KEY_ID: {k}"));
            echo(&format!("\tAWS_SECRET_ACCESS_KEY: {s}"));
        }
    }

    fn save_config(&self, oidc: Option<&PipelineOidcProvider>) -> sam_common::Result<()> {
        let mut cfg = SamConfig::new(PIPELINE_CONFIG_DIR, Some(PIPELINE_CONFIG_FILENAME))?;
        if let Some(u) = some(&self.pipeline_user.arn) {
            put(&mut cfg, "pipeline_user", u, "default");
            put(&mut cfg, "permissions_provider", "AWS IAM", "default");
        }
        if self.use_oidc {
            if let Some(p) = oidc {
                p.save(&mut cfg);
            }
        }
        let bucket_name: Option<String> = match &self.artifacts_bucket.arn {
            None => None,
            Some(a) if a.is_empty() => None,
            Some(a) => Some(arn_parts(a).map(|p| p.1).unwrap_or_default()),
        };
        let image_uri = match some(&self.image_repository.arn) {
            None => String::new(),
            Some(a) => match arn_parts(a) {
                Some((t, id, acct, region)) if t == "repository" => {
                    format!("{acct}.dkr.ecr.{region}.amazonaws.com/{id}")
                }
                _ => String::new(),
            },
        };
        let env_configs: Vec<(&str, Option<String>)> = vec![
            (
                "pipeline_execution_role",
                self.pipeline_execution_role.arn.clone(),
            ),
            (
                "cloudformation_execution_role",
                self.cloudformation_execution_role.arn.clone(),
            ),
            ("artifacts_bucket", bucket_name),
            ("image_repository", Some(image_uri)),
            ("region", self.region.clone()),
        ];
        for (k, v) in env_configs {
            if let Some(v) = v {
                put(&mut cfg, k, &v, &self.name);
            }
        }
        cfg.flush()
    }
}

/// `managed_cloudformation_stack.update_stack` -> stack outputs.
async fn update_stack(
    cfn: &aws_sdk_cloudformation::Client,
    stack_name: &str,
    params: &[(&str, String)],
) -> CmdResult<Vec<(String, String)>> {
    use aws_sdk_cloudformation::types::{Capability, ChangeSetType, Parameter, Tag};
    let parameters: Vec<Parameter> = params
        .iter()
        .map(|(k, v)| {
            Parameter::builder()
                .parameter_key(*k)
                .parameter_value(v)
                .build()
        })
        .collect();
    let tag = Tag::builder()
        .key("ManagedStackSource")
        .value("AwsSamCli")
        .build();
    let managed = |e: String| user(format!("Failed to create managed resources: {e}"));

    if cfn
        .describe_stacks()
        .stack_name(stack_name)
        .send()
        .await
        .is_ok()
    {
        echo("\tUpdating the required resources...");
        let updated = cfn
            .update_stack()
            .stack_name(stack_name)
            .template_body(STAGE_TEMPLATE)
            .tags(tag.clone())
            .capabilities(Capability::CapabilityIam)
            .capabilities(Capability::CapabilityAutoExpand)
            .set_parameters(Some(parameters.clone()))
            .send()
            .await;
        if let Ok(r) = updated {
            let id = r.stack_id().unwrap_or(stack_name).to_owned();
            wait_stack(
                cfn,
                &id,
                "StackUpdateComplete",
                "UPDATE_COMPLETE",
                &[
                    "UPDATE_FAILED",
                    "UPDATE_ROLLBACK_FAILED",
                    "UPDATE_ROLLBACK_COMPLETE",
                ],
            )
            .await
            .map_err(user)?;
            let stack = describe(cfn, stack_name).await.map_err(user)?;
            echo("\tSuccessfully updated!");
            return sanity(&stack, stack_name);
        }
        // A ClientError (e.g. "No updates are to be performed") falls through to create.
    }
    echo("\tCreating the required resources...");
    let create = async {
        let r = cfn
            .create_change_set()
            .stack_name(stack_name)
            .template_body(STAGE_TEMPLATE)
            .tags(tag)
            .change_set_type(ChangeSetType::Create)
            .change_set_name("InitialCreation")
            .capabilities(Capability::CapabilityIam)
            .set_parameters(Some(parameters))
            .send()
            .await
            .map_err(|e| sdk_error("CreateChangeSet", &e))?;
        let stack_id = r.stack_id().unwrap_or(stack_name).to_owned();
        wait_change_set(cfn, stack_name, "InitialCreation").await?;
        cfn.execute_change_set()
            .change_set_name("InitialCreation")
            .stack_name(stack_name)
            .send()
            .await
            .map_err(|e| sdk_error("ExecuteChangeSet", &e))?;
        wait_stack(
            cfn,
            &stack_id,
            "StackCreateComplete",
            "CREATE_COMPLETE",
            &[
                "CREATE_FAILED",
                "DELETE_COMPLETE",
                "DELETE_FAILED",
                "ROLLBACK_FAILED",
                "ROLLBACK_COMPLETE",
            ],
        )
        .await?;
        let stack = describe(cfn, stack_name).await?;
        echo("\tSuccessfully created!");
        Ok::<_, String>(stack)
    };
    let stack = create.await.map_err(managed)?;
    sanity(&stack, stack_name)
}

async fn describe(
    cfn: &aws_sdk_cloudformation::Client,
    name: &str,
) -> Result<aws_sdk_cloudformation::types::Stack, String> {
    let r = cfn
        .describe_stacks()
        .stack_name(name)
        .send()
        .await
        .map_err(|e| sdk_error("DescribeStacks", &e))?;
    r.stacks()
        .first()
        .cloned()
        .ok_or_else(|| format!("Stack {name} not found"))
}

/// botocore's stack waiters (delay 15 s, 60 attempts).
async fn wait_stack(
    cfn: &aws_sdk_cloudformation::Client,
    id: &str,
    waiter: &str,
    success: &str,
    failure: &[&str],
) -> Result<(), String> {
    for attempt in 0..60 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
        }
        match cfn.describe_stacks().stack_name(id).send().await {
            Ok(r) => {
                let statuses: Vec<&str> = r
                    .stacks()
                    .iter()
                    .filter_map(|s| s.stack_status().map(|x| x.as_str()))
                    .collect();
                if !statuses.is_empty() && statuses.iter().all(|s| *s == success) {
                    return Ok(());
                }
                if let Some(s) = statuses.iter().find(|s| failure.contains(s)) {
                    return Err(format!("Waiter {waiter} failed: Waiter encountered a terminal failure state: For expression \"Stacks[].StackStatus\" we matched expected path: \"{s}\" at least once"));
                }
            }
            Err(e) if e.code() == Some("ValidationError") => {
                return Err(format!(
                    "Waiter {waiter} failed: Waiter encountered a terminal failure state: Matched expected service error code: ValidationError"
                ))
            }
            Err(e) => return Err(sdk_error("DescribeStacks", &e)),
        }
    }
    Err(format!("Waiter {waiter} failed: Max attempts exceeded"))
}

async fn wait_change_set(
    cfn: &aws_sdk_cloudformation::Client,
    stack: &str,
    name: &str,
) -> Result<(), String> {
    for attempt in 0..60 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
        }
        match cfn
            .describe_change_set()
            .stack_name(stack)
            .change_set_name(name)
            .send()
            .await
        {
            Ok(r) => match r.status().map(|s| s.as_str()) {
                Some("CREATE_COMPLETE") => return Ok(()),
                Some("FAILED") => return Err("Waiter ChangeSetCreateComplete failed: Waiter encountered a terminal failure state: For expression \"Status\" we matched expected path: \"FAILED\"".into()),
                _ => {}
            },
            Err(e) if e.code() == Some("ValidationError") => {
                return Err("Waiter ChangeSetCreateComplete failed: Waiter encountered a terminal failure state: Matched expected service error code: ValidationError".into())
            }
            Err(e) => return Err(sdk_error("DescribeChangeSet", &e)),
        }
    }
    Err("Waiter ChangeSetCreateComplete failed: Max attempts exceeded".into())
}

/// `_check_sanity_of_stack`, then the outputs.
fn sanity(
    stack: &aws_sdk_cloudformation::types::Stack,
    name: &str,
) -> CmdResult<Vec<(String, String)>> {
    let tags = stack.tags.as_ref();
    let outputs = stack.outputs.as_ref();
    let (Some(tags), Some(outputs)) = (tags, outputs) else {
        return Err(user(format!(
            "Stack {name} is missing Tags and/or Outputs information and therefore not in a healthy state (Current state:{}). Failing as the stack was likely not created by the AWS SAM CLI",
            stack.stack_status().map(|s| s.as_str()).unwrap_or("None")
        )));
    };
    match tags.iter().find(|t| t.key() == Some("ManagedStackSource")) {
        Some(t) if t.value() != Some("AwsSamCli") => {
            return Err(user(format!(
                "Stack {name} ManagedStackSource tag shows {} which does not match the AWS SAM CLI generated tag value of AwsSamCli. Failing as the stack was likely not created by the AWS SAM CLI.",
                t.value().unwrap_or("")
            )))
        }
        Some(_) => {}
        None => {
            return Err(user(format!(
                "Stack  {name} exists, but the ManagedStackSource tag is missing. Failing as the stack was likely not created by the AWS SAM CLI."
            )))
        }
    }
    Ok(outputs
        .iter()
        .map(|o| {
            (
                o.output_key().unwrap_or("").to_owned(),
                o.output_value().unwrap_or("").to_owned(),
            )
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arn_parts_like_upstream() {
        assert_eq!(
            arn_parts("arn:aws:s3:::my-bucket").map(|p| p.1),
            Some("my-bucket".into())
        );
        let (t, id, acct, region) =
            arn_parts("arn:aws:ecr:us-east-1:123456789012:repository/my-repo").unwrap();
        assert_eq!((t.as_str(), id.as_str()), ("repository", "my-repo"));
        assert_eq!(
            (acct.as_str(), region.as_str()),
            ("123456789012", "us-east-1")
        );
        assert!(arn_parts("not-an-arn").is_none());
    }
}
