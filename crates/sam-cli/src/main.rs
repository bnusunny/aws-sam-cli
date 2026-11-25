//! `sam` binary entry point.

mod cli;

use clap::{CommandFactory, Parser};
use sam_common::{telemetry, Error};

use cli::{Cli, Command};

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    init_logging(cli.debug);

    if cli.info {
        print_info();
        return;
    }
    let Some(command) = cli.command else {
        // Upstream prints help when no command is given.
        Cli::command().print_help().ok();
        return;
    };

    let path = command.path().join(" ");
    let code = match run(command).await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: {e}");
            e.exit_code()
        }
    };
    telemetry::emit(&telemetry::CommandRun {
        command: path,
        exit_code: code,
    });
    std::process::exit(code);
}

async fn run(command: Command) -> Result<(), Error> {
    tracing::debug!(?command, "dispatching");
    // shortcut: every command is a stub; each arm moves to its own module as it is ported.
    Err(Error::NotImplemented(format!(
        "sam {}",
        command.path().join(" ")
    )))
}

fn init_logging(debug: bool) {
    let level = if debug { "debug" } else { "warn" };
    let filter = tracing_subscriber::EnvFilter::try_from_env("SAM_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

fn print_info() {
    let info = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "system": { "os": std::env::consts::OS, "arch": std::env::consts::ARCH },
        "additional_dependencies": {},
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&info).expect("static JSON serialises")
    );
}
