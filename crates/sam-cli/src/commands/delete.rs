//! `sam delete` (`samcli/commands/delete/{command,delete_context}.py`) over
//! `sam_deploy::delete`.

use std::io::BufRead;

use super::{common, CmdError, CmdResult};
use crate::params::Invocation;

pub async fn run(inv: &Invocation) -> CmdResult {
    let no_prompts = inv.flag("no_prompts");
    let stack_name = match inv.str("stack_name").filter(|s| !s.is_empty()) {
        Some(s) => s.to_owned(),
        None if no_prompts => {
            return Err(CmdError::Usage(
                "Missing option '--stack-name', provide a stack name that needs to be deleted."
                    .into(),
            ))
        }
        None => prompt("\tEnter stack name you want to delete")?,
    };
    // `DeleteContext.init_clients`: botocore's `NoRegionError` as delete words it.
    common::require_region(
        inv,
        "Unable to resolve a region. Please provide a region via the --region, via --profile or by the AWS_DEFAULT_REGION environment variable.",
    )?;
    let aws = common::aws(inv).await;
    let opts = sam_deploy::DeleteOptions {
        stack_name,
        region: aws.region.clone(),
        no_prompts,
        s3_bucket: inv.str("s3_bucket").map(str::to_owned),
        s3_prefix: inv.str("s3_prefix").map(str::to_owned),
        express: inv.flag("express"),
    };
    let clients = sam_deploy::delete::DeleteClients {
        cloudformation: aws.cfn.clone(),
        s3: aws.s3.clone(),
        ecr: aws.ecr.clone(),
    };
    let console = sam_common::console::Console::live();
    sam_deploy::delete(&opts, &clients, &console)
        .await
        .map_err(common::deploy_error)?;
    Ok(())
}

/// `click.prompt(text, type=STRING)`: repeats on an empty answer; end of input is click's
/// `Abort` (`Aborted!`, exit 1).
fn prompt(text: &str) -> CmdResult<String> {
    use std::io::Write;
    let stdin = std::io::stdin();
    loop {
        print!("{text}: ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if stdin.lock().read_line(&mut line)? == 0 {
            // click echoes a newline on EOF only for `hide_input` prompts.
            eprintln!("Aborted!");
            return Err(CmdError::Exit(1));
        }
        let answer = line.trim_end_matches(['\n', '\r']);
        if !answer.is_empty() {
            return Ok(answer.to_owned());
        }
    }
}
