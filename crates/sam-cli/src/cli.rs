//! The `sam` command tree, mirroring upstream `samcli/cli/command.py`
//! (`_SAM_CLI_COMMAND_PACKAGES`) and each command's click group.
//!
//! Only the options shared across commands are declared here; each command gains its
//! full upstream option set when it is ported (see `docs/PROGRESS.md`).

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "sam",
    bin_name = "sam",
    version,
    about = "AWS Serverless Application Model (SAM) CLI",
    long_about = "The AWS Serverless Application Model Command Line Interface (AWS SAM CLI) is a \
                  command line tool that you can use with AWS SAM templates and supported \
                  third-party integrations to build and run your serverless applications.",
    propagate_version = true
)]
pub struct Cli {
    /// Show system and dependencies information.
    #[arg(long)]
    pub info: bool,

    /// Turn on debug logging to print debug messages and display timestamps.
    #[arg(long, global = true, env = "SAM_DEBUG")]
    pub debug: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Options most commands accept (upstream `common_options`, `aws_creds_options`,
/// `config_file_option`, `config_env_option`).
#[derive(Debug, Clone, Default, Args)]
pub struct CommonArgs {
    /// Configuration file containing default parameter values.
    #[arg(long, default_value = sam_common::config::DEFAULT_CONFIG_FILE)]
    pub config_file: PathBuf,
    /// Environment name specifying default parameter values in the configuration file.
    #[arg(long, default_value = sam_common::config::DEFAULT_ENV)]
    pub config_env: String,
    /// Select a specific profile from your credential file to get AWS credentials.
    #[arg(long)]
    pub profile: Option<String>,
    /// Set the AWS Region of the service. (e.g. us-east-1)
    #[arg(long)]
    pub region: Option<String>,
}

/// `--template-file / -t`.
#[derive(Debug, Clone, Default, Args)]
pub struct TemplateArg {
    /// AWS SAM template file.
    #[arg(short = 't', long = "template-file", visible_alias = "template")]
    pub template_file: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Initialize an AWS SAM application.
    Init(InitArgs),
    /// Validate an AWS SAM template.
    Validate(TemplateCmd),
    /// Build your AWS serverless function code.
    Build(BuildArgs),
    /// Run your AWS serverless function locally.
    #[command(subcommand)]
    Local(LocalCommand),
    /// Package an AWS SAM application.
    Package(TemplateCmd),
    /// Deploy an AWS SAM application.
    Deploy(DeployArgs),
    /// Delete an AWS SAM application and the artifacts created by sam deploy.
    Delete(StackCmd),
    /// Fetch logs for your AWS SAM application or AWS CloudFormation stack.
    Logs(StackCmd),
    /// Publish a packaged AWS SAM template to AWS Serverless Application Repository for easy sharing.
    Publish(TemplateCmd),
    /// Fetch AWS X-Ray traces.
    Traces(BasicCmd),
    /// Sync an AWS SAM project to AWS.
    Sync(SyncArgs),
    /// Manage the continuous delivery of your AWS serverless application.
    #[command(subcommand)]
    Pipeline(PipelineCommand),
    /// Get local and deployed state of your serverless application.
    #[command(subcommand)]
    List(ListCommand),
    /// Launch the AWS SAM CLI documentation in a browser.
    Docs,
    /// Invoke or send an event to resources in the cloud.
    #[command(subcommand)]
    Remote(RemoteCommand),
}

#[derive(Debug, Args)]
pub struct BasicCmd {
    #[command(flatten)]
    pub common: CommonArgs,
}

#[derive(Debug, Args)]
pub struct TemplateCmd {
    #[command(flatten)]
    pub template: TemplateArg,
    #[command(flatten)]
    pub common: CommonArgs,
}

#[derive(Debug, Args)]
pub struct StackCmd {
    /// Name of the AWS CloudFormation stack.
    #[arg(long)]
    pub stack_name: Option<String>,
    #[command(flatten)]
    pub common: CommonArgs,
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Disable interactive prompting for init parameters.
    #[arg(long)]
    pub no_interactive: bool,
    /// Lambda runtime of your app.
    #[arg(short = 'r', long)]
    pub runtime: Option<String>,
    /// Name of your project to be generated as a folder.
    #[arg(short = 'n', long)]
    pub name: Option<String>,
    /// Template location (git, mercurial, http(s), zip, path).
    #[arg(short = 'l', long)]
    pub location: Option<String>,
    #[command(flatten)]
    pub common: CommonArgs,
}

#[derive(Debug, Args)]
pub struct BuildArgs {
    /// Name of a single function or layer to build.
    pub resource_logical_id: Option<String>,
    #[command(flatten)]
    pub template: TemplateArg,
    /// Build functions inside a Lambda-like container.
    #[arg(short = 'u', long)]
    pub use_container: bool,
    /// Directory where the built artifacts will be stored.
    #[arg(short = 'b', long, default_value = ".aws-sam/build")]
    pub build_dir: PathBuf,
    /// Build functions and layers in parallel.
    #[arg(short = 'p', long)]
    pub parallel: bool,
    #[command(flatten)]
    pub common: CommonArgs,
}

#[derive(Debug, Args)]
pub struct DeployArgs {
    #[command(flatten)]
    pub template: TemplateArg,
    /// Name of the AWS CloudFormation stack you're deploying to.
    #[arg(long)]
    pub stack_name: Option<String>,
    /// Specify this option to have AWS SAM CLI guide you through the deployment using guided prompts.
    #[arg(short = 'g', long)]
    pub guided: bool,
    /// Do not execute the change set; only create it.
    #[arg(long)]
    pub no_execute_changeset: bool,
    #[command(flatten)]
    pub common: CommonArgs,
}

#[derive(Debug, Args)]
pub struct SyncArgs {
    #[command(flatten)]
    pub template: TemplateArg,
    /// Name of the AWS CloudFormation stack.
    #[arg(long)]
    pub stack_name: Option<String>,
    /// Watch local files and automatically sync with cloud.
    #[arg(long)]
    pub watch: bool,
    /// Sync only code resources (Lambda functions, APIs, Step Functions).
    #[arg(long)]
    pub code: bool,
    #[command(flatten)]
    pub common: CommonArgs,
}

#[derive(Debug, Subcommand)]
pub enum LocalCommand {
    /// Invoke AWS serverless functions locally.
    Invoke(LocalInvokeArgs),
    /// Run & test AWS serverless functions locally as a HTTP API.
    StartApi(LocalServerArgs),
    /// Emulate AWS serverless functions locally.
    StartLambda(LocalServerArgs),
    /// Generate events for Lambda functions.
    GenerateEvent(GenerateEventArgs),
    /// Manage durable function executions.
    #[command(subcommand)]
    Execution(ExecutionCommand),
    /// Send callbacks to durable function executions.
    #[command(subcommand)]
    Callback(CallbackCommand),
}

#[derive(Debug, Args)]
pub struct LocalInvokeArgs {
    /// Logical ID of the function to invoke.
    pub function_identifier: Option<String>,
    #[command(flatten)]
    pub template: TemplateArg,
    /// JSON file containing event data passed to the Lambda function during invoke.
    #[arg(short = 'e', long)]
    pub event: Option<PathBuf>,
    /// Invoke the function without an event (empty JSON object).
    #[arg(long)]
    pub no_event: bool,
    /// JSON file containing values for Lambda function's environment variables.
    #[arg(short = 'n', long)]
    pub env_vars: Option<PathBuf>,
    #[command(flatten)]
    pub common: CommonArgs,
}

#[derive(Debug, Args)]
pub struct LocalServerArgs {
    #[command(flatten)]
    pub template: TemplateArg,
    /// Local hostname or IP address to bind to.
    #[arg(long, default_value = sam_local::DEFAULT_HOST)]
    pub host: String,
    /// Local port number to listen on (default: 3000 for start-api, 3001 for start-lambda).
    #[arg(short = 'p', long)]
    pub port: Option<u16>,
    /// Lambda container warming strategy (EAGER, LAZY).
    #[arg(long)]
    pub warm_containers: Option<String>,
    #[command(flatten)]
    pub common: CommonArgs,
}

#[derive(Debug, Args)]
pub struct GenerateEventArgs {
    /// Service, event type and options, e.g. `s3 put --bucket b`.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum ExecutionCommand {
    /// Get details of a durable function execution.
    Get(ExecutionIdArg),
    /// Get the history of a durable function execution.
    History(ExecutionIdArg),
    /// Stop a durable function execution.
    Stop(ExecutionIdArg),
}

#[derive(Debug, Args)]
pub struct ExecutionIdArg {
    /// Durable execution ARN or ID.
    pub execution_id: String,
    #[command(flatten)]
    pub common: CommonArgs,
}

#[derive(Debug, Subcommand)]
pub enum CallbackCommand {
    /// Send a success callback.
    Succeed(CallbackIdArg),
    /// Send a failure callback.
    Fail(CallbackIdArg),
    /// Send a heartbeat callback.
    Heartbeat(CallbackIdArg),
}

#[derive(Debug, Args)]
pub struct CallbackIdArg {
    /// Callback ID.
    pub callback_id: String,
    #[command(flatten)]
    pub common: CommonArgs,
}

#[derive(Debug, Subcommand)]
pub enum PipelineCommand {
    /// Generate a pipeline configuration file.
    Init(BasicCmd),
    /// Generate the required AWS resources to connect your CI/CD system.
    Bootstrap(BasicCmd),
}

#[derive(Debug, Subcommand)]
pub enum ListCommand {
    /// Get a list of resources that will be deployed to CloudFormation.
    Resources(StackTemplateCmd),
    /// Get the stack outputs as defined in the SAM/CloudFormation template.
    StackOutputs(StackCmd),
    /// Get a summary of the cloud endpoints in the stack.
    Endpoints(StackTemplateCmd),
}

#[derive(Debug, Args)]
pub struct StackTemplateCmd {
    /// Name of the deployed stack.
    #[arg(long)]
    pub stack_name: Option<String>,
    #[command(flatten)]
    pub template: TemplateArg,
    #[command(flatten)]
    pub common: CommonArgs,
}

#[derive(Debug, Subcommand)]
pub enum RemoteCommand {
    /// Invoke or send an event to cloud resources in your CloudFormation stack.
    Invoke(RemoteInvokeArgs),
    /// Manage remote test events.
    #[command(subcommand)]
    TestEvent(TestEventCommand),
    /// Manage durable function executions in the cloud.
    #[command(subcommand)]
    Execution(ExecutionCommand),
    /// Send callbacks to durable function executions in the cloud.
    #[command(subcommand)]
    Callback(CallbackCommand),
}

#[derive(Debug, Args)]
pub struct RemoteInvokeArgs {
    /// Logical ID or physical ID / ARN of the resource.
    pub resource_id: Option<String>,
    /// Name of the stack to get the resource information from.
    #[arg(long)]
    pub stack_name: Option<String>,
    /// The event that will be sent to the resource.
    #[arg(short = 'e', long)]
    pub event: Option<String>,
    #[command(flatten)]
    pub common: CommonArgs,
}

#[derive(Debug, Subcommand)]
pub enum TestEventCommand {
    /// Delete a remote test event.
    Delete(TestEventArgs),
    /// Get a remote test event.
    Get(TestEventArgs),
    /// List remote test events.
    List(TestEventArgs),
    /// Save an event to the schema registry as a remote test event.
    Put(TestEventArgs),
}

#[derive(Debug, Args)]
pub struct TestEventArgs {
    /// Logical ID or ARN of the function.
    pub function_resource_id: Option<String>,
    /// Name of the remote test event.
    #[arg(long)]
    pub name: Option<String>,
    /// Name of the stack.
    #[arg(long)]
    pub stack_name: Option<String>,
    #[command(flatten)]
    pub common: CommonArgs,
}

impl Command {
    /// The command path as the user typed it (`["local", "start-api"]`), used for
    /// samconfig section lookup and "not implemented" messages.
    pub fn path(&self) -> Vec<&'static str> {
        use Command as C;
        match self {
            C::Init(_) => vec!["init"],
            C::Validate(_) => vec!["validate"],
            C::Build(_) => vec!["build"],
            C::Local(l) => {
                let mut p = vec!["local"];
                p.extend(match l {
                    LocalCommand::Invoke(_) => vec!["invoke"],
                    LocalCommand::StartApi(_) => vec!["start-api"],
                    LocalCommand::StartLambda(_) => vec!["start-lambda"],
                    LocalCommand::GenerateEvent(_) => vec!["generate-event"],
                    LocalCommand::Execution(e) => vec!["execution", e.name()],
                    LocalCommand::Callback(c) => vec!["callback", c.name()],
                });
                p
            }
            C::Package(_) => vec!["package"],
            C::Deploy(_) => vec!["deploy"],
            C::Delete(_) => vec!["delete"],
            C::Logs(_) => vec!["logs"],
            C::Publish(_) => vec!["publish"],
            C::Traces(_) => vec!["traces"],
            C::Sync(_) => vec!["sync"],
            C::Pipeline(p) => vec![
                "pipeline",
                match p {
                    PipelineCommand::Init(_) => "init",
                    PipelineCommand::Bootstrap(_) => "bootstrap",
                },
            ],
            C::List(l) => vec![
                "list",
                match l {
                    ListCommand::Resources(_) => "resources",
                    ListCommand::StackOutputs(_) => "stack-outputs",
                    ListCommand::Endpoints(_) => "endpoints",
                },
            ],
            C::Docs => vec!["docs"],
            C::Remote(r) => {
                let mut p = vec!["remote"];
                p.extend(match r {
                    RemoteCommand::Invoke(_) => vec!["invoke"],
                    RemoteCommand::TestEvent(t) => vec![
                        "test-event",
                        match t {
                            TestEventCommand::Delete(_) => "delete",
                            TestEventCommand::Get(_) => "get",
                            TestEventCommand::List(_) => "list",
                            TestEventCommand::Put(_) => "put",
                        },
                    ],
                    RemoteCommand::Execution(e) => vec!["execution", e.name()],
                    RemoteCommand::Callback(c) => vec!["callback", c.name()],
                });
                p
            }
        }
    }
}

impl ExecutionCommand {
    fn name(&self) -> &'static str {
        match self {
            ExecutionCommand::Get(_) => "get",
            ExecutionCommand::History(_) => "history",
            ExecutionCommand::Stop(_) => "stop",
        }
    }
}

impl CallbackCommand {
    fn name(&self) -> &'static str {
        match self {
            CallbackCommand::Succeed(_) => "succeed",
            CallbackCommand::Fail(_) => "fail",
            CallbackCommand::Heartbeat(_) => "heartbeat",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn command_tree_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn top_level_commands_match_upstream() {
        let names: Vec<String> = Cli::command()
            .get_subcommands()
            .map(|c| c.get_name().to_owned())
            .collect();
        let upstream = [
            "init", "validate", "build", "local", "package", "deploy", "delete", "logs", "publish",
            "traces", "sync", "pipeline", "list", "docs", "remote",
        ];
        for u in upstream {
            assert!(names.iter().any(|n| n == u), "missing command {u}");
        }
    }

    #[test]
    fn parses_nested_paths() {
        let cases: &[&[&str]] = &[
            &["sam", "local", "start-api", "-p", "8080"],
            &[
                "sam",
                "local",
                "generate-event",
                "s3",
                "put",
                "--bucket",
                "b",
            ],
            &["sam", "remote", "test-event", "list", "Fn"],
            &["sam", "list", "stack-outputs", "--stack-name", "s"],
            &["sam", "deploy", "--guided", "-t", "template.yaml"],
        ];
        for argv in cases {
            let cli = Cli::try_parse_from(*argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            let path = cli.command.unwrap().path();
            assert_eq!(path, argv[1..1 + path.len()].to_vec());
        }
    }
}
