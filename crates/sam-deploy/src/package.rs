//! `sam package` (`samcli/commands/package/command.py::do_cli` +
//! `samcli/commands/package/package_context.py`).

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;

use sam_common::aws::cloudformation::CloudFormationApi;
use sam_common::aws::ecr::EcrApi;
use sam_common::aws::s3::S3Api;
use sam_template::pyjson;

use crate::bootstrap;
use crate::error::{DeployError, Result};
use crate::exporter::{ExportContext, TemplateExport};
use crate::paths;
use crate::uploaders::{
    CodeSigner, EcrUploader, ImageClient, S3Uploader, SignerApi, SigningProfiles, Uploaders,
};
use sam_common::console::Console;
use sam_template::pyyaml;

/// `sam package` options (upstream flag in parentheses).
#[derive(Debug, Clone, Default)]
pub struct PackageOptions {
    /// `--template-file`.
    pub template_file: String,
    /// `--s3-bucket`.
    pub s3_bucket: Option<String>,
    /// `--image-repository`.
    pub image_repository: Option<String>,
    /// `--image-repositories` (`FunctionId=uri`, function IDs as resource full paths).
    pub image_repositories: BTreeMap<String, String>,
    /// `--s3-prefix`.
    pub s3_prefix: Option<String>,
    /// `--kms-key-id`.
    pub kms_key_id: Option<String>,
    /// `--output-template-file`; `None` prints the template to stdout.
    pub output_template_file: Option<String>,
    /// `--use-json`.
    pub use_json: bool,
    /// `--force-upload`.
    pub force_upload: bool,
    /// `--no-progressbar`.
    pub no_progressbar: bool,
    /// `--metadata`.
    pub metadata: Option<BTreeMap<String, String>>,
    /// `--signing-profiles`.
    pub signing_profiles: SigningProfiles,
    /// `--resolve-s3`: create/use the `aws-sam-cli-managed-default` bucket.
    pub resolve_s3: bool,
    /// `GlobalConfig.config_dir` (the managed stack's installation id); `None` is
    /// [`crate::sync::global_config_dir`]. Tests point it at a temp dir.
    pub app_dir: Option<std::path::PathBuf>,
    /// `--region` (for `--resolve-s3` messages only; clients come pre-built).
    pub region: Option<String>,
    /// Set by `deploy`: do not print the "Successfully packaged" hint.
    pub on_deploy: bool,
    /// Process working directory (default: the current one).
    pub cwd: Option<String>,
    /// `--language-extensions`, already combined with `SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS`
    /// (`cfn_language_extensions::resolve_language_extensions_enabled`).
    pub language_extensions: bool,
    /// `--parameter-overrides`: only read when `language_extensions` is on (expansion
    /// input, as upstream).
    pub parameter_overrides: serde_json::Map<String, Value>,
    /// `web_function_stack_name` (`sam sync` without `--s3-bucket`): Web Function code
    /// goes to this stack's code bucket.
    pub web_function_stack_name: Option<String>,
}

/// The clients `package` uses. Only S3 is required; ECR/Docker are needed for image
/// functions, CloudFormation for `--resolve-s3`, a signer for `--signing-profiles`.
#[derive(Clone)]
pub struct Clients {
    pub s3: Arc<dyn S3Api>,
    pub ecr: Option<Arc<dyn EcrApi>>,
    pub docker: Option<Arc<dyn ImageClient>>,
    pub cloudformation: Option<Arc<dyn CloudFormationApi>>,
    pub signer: Option<Arc<dyn SignerApi>>,
}

impl Clients {
    pub fn s3_only(s3: Arc<dyn S3Api>) -> Self {
        Clients {
            s3,
            ecr: None,
            docker: None,
            cloudformation: None,
            signer: None,
        }
    }
}

const MSG_PACKAGED_TEMPLATE_WRITTEN: &str = "\nSuccessfully packaged artifacts and wrote output template to file {output_file_name}.\nExecute the following command to deploy the packaged template\nsam deploy --template-file {output_file_path} --stack-name <YOUR STACK NAME>\n";

/// What `package` produced.
#[derive(Debug, Clone, PartialEq)]
pub struct PackageOutput {
    /// The packaged template text (YAML via `yaml_dump`, or `json.dumps(indent=4)`).
    pub template_text: String,
    pub template: Value,
    /// The S3 bucket used (after `--resolve-s3`).
    pub s3_bucket: Option<String>,
}

/// `sam package`.
pub async fn package(
    opts: &PackageOptions,
    clients: &Clients,
    console: &Console,
) -> Result<PackageOutput> {
    let mut s3_bucket = opts.s3_bucket.clone();
    if opts.resolve_s3 {
        let cfn = clients.cloudformation.as_ref().ok_or_else(|| {
            DeployError::User("--resolve-s3 needs a CloudFormation client".into())
        })?;
        let app_dir = opts
            .app_dir
            .clone()
            .unwrap_or_else(crate::sync::global_config_dir);
        let bucket = bootstrap::manage_stack(cfn.as_ref(), console, &app_dir).await?;
        bootstrap::print_managed_s3_bucket_info(&bucket, console);
        s3_bucket = Some(bucket);
    }
    let out = export(opts, clients, s3_bucket.clone(), console).await?;
    write_output(
        opts.output_template_file.as_deref(),
        &out.template_text,
        console,
    )
    .map_err(|e| DeployError::PackageFailed {
        template_file: opts.template_file.clone(),
        ex: e.to_string(),
    })?;
    if let Some(f) = &opts.output_template_file {
        if !opts.on_deploy {
            let cwd = cwd_of(opts);
            console.echo(
                &MSG_PACKAGED_TEMPLATE_WRITTEN
                    .replace("{output_file_name}", f)
                    .replace("{output_file_path}", &paths::abspath(&cwd, f)),
            );
        }
    }
    Ok(PackageOutput { s3_bucket, ..out })
}

fn cwd_of(opts: &PackageOptions) -> String {
    opts.cwd.clone().unwrap_or_else(|| {
        std::env::current_dir()
            .map(|p| paths::path_str(&p))
            .unwrap_or_else(|_| "/".into())
    })
}

/// `PackageContext._export`: package the template and render it; nothing is written.
pub async fn export(
    opts: &PackageOptions,
    clients: &Clients,
    s3_bucket: Option<String>,
    console: &Console,
) -> Result<PackageOutput> {
    let cwd = cwd_of(opts);
    let mut s3 = S3Uploader::new(
        clients.s3.clone(),
        s3_bucket.clone(),
        opts.s3_prefix.clone(),
        console.clone(),
    );
    s3.kms_key_id = opts.kms_key_id.clone();
    s3.force_upload = opts.force_upload;
    s3.no_progressbar = opts.no_progressbar;
    s3.artifact_metadata = opts.metadata.clone();
    let ecr = EcrUploader::new(
        clients.ecr.clone(),
        clients.docker.clone(),
        opts.image_repository.clone(),
        opts.image_repositories.clone(),
        console.clone(),
    );
    let mut ctx = ExportContext {
        uploaders: Uploaders {
            s3,
            ecr,
            web_function: None,
        },
        code_signer: CodeSigner {
            signing_profiles: opts.signing_profiles.clone(),
            signer: clients.signer.clone(),
        },
        cwd: cwd.clone(),
        console: console.clone(),
        language_extensions: opts.language_extensions,
    };
    let path = paths::abspath(&cwd, &opts.template_file);
    if !std::path::Path::new(&path).exists() {
        return Err(DeployError::TemplateNotFound(opts.template_file.clone()));
    }
    let text = std::fs::read_to_string(&path).map_err(|e| DeployError::PackageFailed {
        template_file: opts.template_file.clone(),
        ex: e.to_string(),
    })?;
    let value = sam_template::yaml::load_template(&text, sam_template::LoadMode::Cli)
        .map_err(|e| DeployError::Template(e.to_string()))?;
    // `_web_function_code_uploader`: `sam sync` without `--s3-bucket` puts local Web
    // Function code in the stack's own code bucket.
    // shortcut: only the root template's Web Functions are looked at (upstream also checks
    // nested stacks); look into nested templates when sync builds them.
    if let Some(stack) = &opts.web_function_stack_name {
        let resources = value.get("Resources").and_then(Value::as_object);
        if resources.is_some_and(crate::web_function_code_bucket::has_local_web_functions) {
            let cfn = clients.cloudformation.as_ref().ok_or_else(|| {
                DeployError::User(
                    "the Web Function code bucket needs a CloudFormation client".into(),
                )
            })?;
            let (bucket, export) =
                crate::web_function_code_bucket::manage_web_function_code_bucket(
                    cfn.as_ref(),
                    console,
                    stack,
                )
                .await?;
            let mut u = S3Uploader::new(clients.s3.clone(), Some(bucket), None, console.clone());
            u.force_upload = opts.force_upload;
            u.no_progressbar = opts.no_progressbar;
            u.artifact_metadata = opts.metadata.clone();
            ctx.uploaders.web_function = Some((u, export));
        }
    }
    // Structural fork on the opt-in flag, as upstream: with it off no language-extension
    // code runs at all.
    let exported = if opts.language_extensions {
        let Value::Object(original) = value else {
            return Err(DeployError::Template("template is not a mapping".into()));
        };
        let pv = crate::lang_ext::package_parameter_values(
            &opts.parameter_overrides,
            opts.region.as_deref(),
        );
        Value::Object(
            crate::lang_ext::export_with_language_extensions(
                &ctx,
                &opts.template_file,
                &path,
                original,
                pv,
            )
            .await?,
        )
    } else {
        let template = TemplateExport::from_value(&ctx, &opts.template_file, &cwd, value)?;
        Value::Object(template.export().await?)
    };
    let template_text = if opts.use_json {
        pyjson::dumps(
            &exported,
            &pyjson::DumpOptions {
                ensure_ascii: false,
                ..pyjson::DumpOptions::indented(4)
            },
        )
    } else {
        pyyaml::dump(&exported)
    };
    Ok(PackageOutput {
        template_text,
        template: exported,
        s3_bucket,
    })
}

/// `PackageContext.write_output`.
fn write_output(file: Option<&str>, data: &str, console: &Console) -> std::io::Result<()> {
    match file {
        None => {
            console.echo(data);
            Ok(())
        }
        Some(f) => std::fs::write(f, data),
    }
}
