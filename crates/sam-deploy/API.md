# sam-deploy library API (for the `sam-cli` wiring)

`sam package`, `sam deploy` (non-guided) and `sam delete` as async functions. The CLI
parses flags/samconfig into an options struct, builds clients, and calls one function.
All output goes through a `sam_common::console::Console`; errors are `DeployError` whose `Display` is
upstream's user message.

```rust
use std::sync::Arc;
use sam_common::console::Console;
use sam_deploy::{package, deploy, delete};
use sam_deploy::sdk::{load_config, SdkS3, SdkCloudFormation, SdkEcr};

let cfg = load_config(region.clone(), profile.clone()).await;   // the only real-AWS path
let s3 = Arc::new(SdkS3::from_config(&cfg));
let cfn = Arc::new(SdkCloudFormation::from_config(&cfg));
let ecr = Arc::new(SdkEcr::from_config(&cfg));
let console = Console::live();
```

## package

```rust
let clients = sam_deploy::package::Clients {
    s3, ecr: Some(ecr), docker: Some(docker /* impl uploaders::ImageClient */),
    cloudformation: Some(cfn) /* --resolve-s3 */, signer: None,
};
let out = package(&PackageOptions { template_file, s3_bucket, s3_prefix, kms_key_id,
    output_template_file, use_json, force_upload, no_progressbar, metadata,
    image_repository, image_repositories, signing_profiles, resolve_s3, region,
    ..Default::default() }, &clients, &console).await?;
```

`PackageOutput { template_text, template, s3_bucket }`. With no
`output_template_file` the template is printed to stdout, as upstream.
`package::export` packages without writing (used by `deploy`).

## deploy

```rust
let clients = sam_deploy::deploy::DeployClients::new(package_clients, cfn);
let outcome = deploy(&DeployOptions { template_file, stack_name, s3_bucket, s3_prefix,
    parameter_overrides /* IndexMap, CLI order */, capabilities: Option<Vec<String>>,
    tags /* IndexMap */, no_execute_changeset, fail_on_empty_changeset /* default true */,
    confirm_changeset, disable_rollback, on_failure: FailureMode::Rollback,
    max_wait_duration: 60, express, output: OutputMode::Text, role_arn,
    notification_arns, resolve_s3, region, poll_delay: None /* SAM_CLI_POLL_DELAY */,
    ..Default::default() }, &clients, &console).await?;
```

`DeployOutcome::{Deployed, ChangesetCreated, Declined, NoChanges}`. `guided` and
`resolve_image_repos` return `DeployError::Usage` (not ported); guided prompting and the
samconfig write belong to the CLI.

## delete

```rust
let outcome = delete(&DeleteOptions { stack_name, region, no_prompts, s3_bucket,
    s3_prefix, express }, &DeleteClients { cloudformation: cfn, s3, ecr }, &console).await?;
```

`DeleteOutcome::{Deleted, Declined, NotFound}`. Prompting for a missing `--stack-name`
is the CLI's job (an empty name is `DeployError::Usage`).

## Lower-level pieces

- `deployer::Deployer` (change sets, event table, waiters), `bootstrap::manage_stack`
  (managed `aws-sam-cli-managed-default` bucket), `exporter::TemplateExport` (template
  walk), `archive` (dir checksum, deterministic zip), `table` (upstream's column tables +
  `textwrap`). The byte-exact `yaml_dump` is `sam_template::pyyaml::dump`.
- `sdk` also holds the SDK calls the other commands make (`caller_account`,
  `session_credentials`, `layer_version_location`, `PipelineStage`, `pipeline_user_secret`,
  `SdkSchemas`); sam-cli has no AWS SDK dependency of its own.
- Test doubles: `sam_common::aws::{s3::InMemoryS3, cloudformation::{InMemoryCloudFormation,
  ReplayCloudFormation}, ecr::InMemoryEcr}`, `uploaders::FakeImageClient`,
  `deployer::FixedClock`, `Console::capture(answers)`.

## Exit codes

Exit with `DeployError::exit_code()`:

- `DeployError::Usage` stands in for click's `UsageError` / `BadParameter` (missing
  `--stack-name`, `--confirm-changeset` or `--guided` with `--output json`, ...): exit
  **2**, printed the way click prints a usage error (the command's `Usage:` line and
  `Try '<command> -h' for help.`, a blank line, then `Error: {e}`).
- Every other variant is upstream's `UserException`: exit **1**, print `Error: {e}`.
