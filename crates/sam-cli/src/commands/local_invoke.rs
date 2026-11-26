//! `sam local invoke` (`samcli/commands/local/invoke/cli.py`) over `sam_local::local_invoke`.

use std::io::{Read, Write};
use std::path::PathBuf;

use aws_credential_types::provider::ProvideCredentials;
use sam_local::env_vars::AwsCreds;
use sam_local::runtime::DebugOptions;
use sam_local::{LocalError, LocalInvokeOptions};
use serde_json::Value;

use super::{common, user, CmdError, CmdResult};
use crate::params::Invocation;

pub async fn run(inv: &Invocation) -> CmdResult {
    refuse_hook(inv)?;
    let function_identifier = inv
        .arguments
        .get("function_logical_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let event = match inv.str("event") {
        Some(path) => Some(read_event(path)?),
        None => None,
    };
    let opts = LocalInvokeOptions {
        function_identifier: function_identifier.clone(),
        event,
        ..invoke_options(inv).await?
    };
    match sam_local::local_invoke(opts).await {
        Ok(out) => {
            let mut stdout = std::io::stdout();
            stdout.write_all(&out.stdout)?;
            stdout.flush()?;
            if out.interrupted {
                return Err(CmdError::Exit(130));
            }
            Ok(())
        }
        Err(LocalError::FunctionNotFound(_)) => Err(user(format!(
            "Function {} not found in template",
            function_identifier.as_deref().unwrap_or("None")
        ))),
        Err(LocalError::OutOfMemory { stdout }) => {
            std::io::stdout().write_all(&stdout)?;
            Err(user(
                "Container invocation failed due to maximum memory usage",
            ))
        }
        Err(e) => Err(local_error(e)),
    }
}

/// The `InvokeContext` options shared by `local invoke`, `local start-api` and
/// `local start-lambda` (everything but the function id and the event).
pub(crate) async fn invoke_options(inv: &Invocation) -> CmdResult<LocalInvokeOptions> {
    let template = common::template_file(inv, true);
    let overrides = common::parameter_overrides(inv)?;
    let strings = |name: &str| -> Vec<String> {
        inv.get(name)
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    };
    let mut add_host = Vec::new();
    for h in strings("add_host") {
        match h.split_once(':') {
            Some((host, ip)) => add_host.push((host.to_owned(), ip.to_owned())),
            None => {
                return Err(common::bad_parameter(
                    inv,
                    "add_host",
                    &format!(
                        "{h} is not a valid format, it needs to be of the form hostname:IP-Address"
                    ),
                ))
            }
        }
    }
    let container_env_vars = match inv.str("container_env_vars") {
        Some(p) => sam_local::invoke::read_container_env_vars(std::path::Path::new(p))
            .map_err(local_error)?,
        None => Default::default(),
    };
    let debug_ports = inv
        .get("debug_port")
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_u64().and_then(|n| u16::try_from(n).ok()))
        .collect();
    let profile = common::profile(inv);
    let region = inv.str("region").map(str::to_owned);
    Ok(LocalInvokeOptions {
        template_file: template,
        parameter_overrides: common::overrides_map(&overrides),
        region: region.clone(),
        profile: profile.clone(),
        env_vars_file: inv.str("env_vars").map(PathBuf::from),
        debug: DebugOptions {
            debug_ports,
            debug_args: inv.str("debug_args").map(str::to_owned),
            debugger_path: inv.str("debugger_path").map(str::to_owned),
            container_env_vars,
        },
        docker_volume_basedir: inv.str("docker_volume_basedir").map(PathBuf::from),
        log_file: inv.str("log_file").map(PathBuf::from),
        skip_pull_image: inv.flag("skip_pull_image"),
        force_image_build: inv.flag("force_image_build"),
        docker_network: inv.str("docker_network").map(str::to_owned),
        container_host: inv.str("container_host").unwrap_or("localhost").to_owned(),
        container_host_interface: inv
            .str("container_host_interface")
            .unwrap_or("127.0.0.1")
            .to_owned(),
        add_host,
        container_dns: strings("container_dns"),
        invoke_images: strings("invoke_image"),
        no_memory_limit: inv.flag("no_memory_limit"),
        runtime: inv.str("runtime").map(str::to_owned),
        tenant_id: inv.str("tenant_id").map(str::to_owned),
        account_id: caller_account(region.clone(), profile.clone()).await,
        aws_creds: session_credentials(region.clone(), profile.clone()).await,
        language_extensions: super::language_extensions_enabled(inv),
        shutdown: inv.flag("shutdown"),
        mount_symlinks: inv.flag("mount_symlinks"),
        layer_cache_basedir: inv.str("layer_cache_basedir").map(PathBuf::from),
        durable_execution_name: inv.str("durable_execution_name").map(str::to_owned),
        layer_fetcher: Some(layer_fetcher(region, profile)),
        ..Default::default()
    })
}

/// `LayerDownloader._fetch_layer_uri`: `GetLayerVersion` through the session (honouring
/// `AWS_ENDPOINT_URL`), with upstream's messages for the errors it names.
fn layer_fetcher(
    region: Option<String>,
    profile: Option<String>,
) -> sam_local::layers::LayerFetcher {
    sam_local::layers::LayerFetcher(std::sync::Arc::new(
        move |layer_arn: String, version: i64| {
            let (region, profile) = (region.clone(), profile.clone());
            Box::pin(async move {
                use aws_sdk_lambda::error::ProvideErrorMetadata;
                let cfg = sam_deploy::sdk::load_config(region, profile).await;
                if cfg.credentials_provider().is_none() {
                    return Err(LocalError::User(
                        "Layers require credentials to download the layers locally.".into(),
                    ));
                }
                let out = aws_sdk_lambda::Client::new(&cfg)
                    .get_layer_version()
                    .layer_name(&layer_arn)
                    .version_number(version)
                    .send()
                    .await;
                match out {
                Ok(o) => Ok(o
                    .content()
                    .and_then(|c| c.location())
                    .unwrap_or_default()
                    .to_owned()),
                Err(e) => Err(LocalError::User(match e.code() {
                    Some("AccessDeniedException") => "Credentials provided are missing lambda:Getlayerversion policy that is needed to download the layer or you do not have permission to download the layer".into(),
                    Some("ResourceNotFoundException") => format!("{layer_arn}:{version} was not found."),
                    Some(code) => format!(
                        "An error occurred ({code}) when calling the GetLayerVersion operation: {}",
                        e.message().unwrap_or_default()
                    ),
                    // Upstream maps only `NoCredentialsError`; the SDK reports a credentials
                    // failure as a dispatch failure, so look for it in the source chain and
                    // let a connection error through with its cause.
                    None if caused_by_credentials(&e) => {
                        "Layers require credentials to download the layers locally.".into()
                    }
                    None => format!("GetLayerVersion failed: {}", error_chain(&e)),
                })),
            }
            })
        },
    ))
}

fn caused_by_credentials(e: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur = Some(e);
    while let Some(x) = cur {
        if x.is::<aws_credential_types::provider::error::CredentialsError>() {
            return true;
        }
        cur = x.source();
    }
    false
}

/// `e: cause: cause …`, as the SDK's `Display` names only the outermost kind.
fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut out = e.to_string();
    let mut cur = e.source();
    while let Some(x) = cur {
        out.push_str(": ");
        out.push_str(&x.to_string());
        cur = x.source();
    }
    out
}

/// The Terraform hook options of `local invoke` (`hook_name_click_option`,
/// `skip_prepare_infra_option`): `--hook-name` runs the prepare hook, not ported, so it is
/// refused by name; `--skip-prepare-infra` without it is click's `BadOptionUsage`;
/// `--terraform-plan-file` without it is never read upstream either.
fn refuse_hook(inv: &Invocation) -> CmdResult {
    if inv.str("hook_name").is_some() {
        return Err(CmdError::Sam(sam_common::Error::NotImplemented(
            "sam local invoke --hook-name (Terraform hook support is not ported)".into(),
        )));
    }
    if inv.flag("skip_prepare_infra") {
        return Err(CmdError::Usage("Missing option --hook-name".into()));
    }
    Ok(())
}

fn local_error(e: LocalError) -> CmdError {
    CmdError::Sam(e.into())
}

/// `_get_event`: the file's text, or stdin for `-`.
fn read_event(path: &str) -> CmdResult<String> {
    if path == "-" {
        tracing::info!(
            "Reading invoke payload from stdin (you can also pass it from file with --event)"
        );
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        return Ok(s);
    }
    std::fs::read_to_string(path)
        .map_err(|e| user(format!("[Errno 2] No such file or directory: '{path}'")).or_io(e))
}

trait OrIo {
    fn or_io(self, e: std::io::Error) -> CmdError;
}

impl OrIo for CmdError {
    /// Only a missing file is upstream's `FileNotFoundError` text; anything else stays I/O.
    fn or_io(self, e: std::io::Error) -> CmdError {
        if e.kind() == std::io::ErrorKind::NotFound {
            self
        } else {
            CmdError::Sam(sam_common::Error::Io(e))
        }
    }
}

/// `_add_account_id_to_global`: STS `GetCallerIdentity` through the session (honouring
/// `AWS_ENDPOINT_URL`); on any failure upstream's warning and the default account.
async fn caller_account(region: Option<String>, profile: Option<String>) -> Option<String> {
    let cfg = sam_deploy::sdk::load_config(region, profile).await;
    match aws_sdk_sts::Client::new(&cfg)
        .get_caller_identity()
        .send()
        .await
    {
        Ok(out) if out.account().is_some() => out.account().map(str::to_owned),
        Ok(_) => None,
        Err(e) => {
            tracing::debug!("GetCallerIdentity failed: {e:?}");
            tracing::warn!("No current session found, using default AWS::AccountId");
            None
        }
    }
}

/// The boto session's credentials, passed into the container as upstream's
/// `InvokeContext` does (`get_credentials`). `None` when the chain has none, so sam-local
/// uses its dummy keys.
async fn session_credentials(region: Option<String>, profile: Option<String>) -> Option<AwsCreds> {
    let cfg = sam_deploy::sdk::load_config(region.clone(), profile).await;
    let provider = cfg.credentials_provider()?;
    let creds = provider.provide_credentials().await.ok()?;
    Some(AwsCreds {
        region: cfg.region().map(|r| r.to_string()),
        key: Some(creds.access_key_id().to_owned()),
        secret: Some(creds.secret_access_key().to_owned()),
        session_token: creds.session_token().map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review r10/w5 F8: only a credentials failure reads "Layers require credentials";
    /// a connection error keeps its cause.
    #[derive(Debug)]
    struct Wrap(Box<dyn std::error::Error + 'static>);
    impl std::fmt::Display for Wrap {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("dispatch failure")
        }
    }
    impl std::error::Error for Wrap {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&*self.0)
        }
    }

    #[test]
    fn layer_errors_tell_credentials_from_connection() {
        let creds = Wrap(Box::new(
            aws_credential_types::provider::error::CredentialsError::not_loaded_no_source(),
        ));
        assert!(caused_by_credentials(&creds));
        let refused = Wrap(Box::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "Connection refused",
        )));
        assert!(!caused_by_credentials(&refused));
        assert_eq!(
            error_chain(&refused),
            "dispatch failure: Connection refused"
        );
    }
}
