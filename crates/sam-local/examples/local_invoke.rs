//! Minimal driver over [`sam_local::local_invoke`] for the M4 harness (not the `sam` CLI).
//!
//! ```text
//! cargo run -p sam-local --example local_invoke -- -t <template> [-e <event.json>] \
//!     [--skip-pull-image] [--force-image-build] [--rie-dir <dir>] [FUNCTION]
//! ```
//! The response goes to stdout, container logs to stderr, like `sam local invoke`.

use std::io::Write;

#[tokio::main]
async fn main() {
    let mut opts = sam_local::LocalInvokeOptions::default();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-t" | "--template" => opts.template_file = args.next().expect("-t <file>").into(),
            "-e" | "--event" => {
                let p = args.next().expect("-e <file>");
                opts.event = Some(std::fs::read_to_string(&p).expect("read event"));
            }
            "--skip-pull-image" => opts.skip_pull_image = true,
            "--force-image-build" => opts.force_image_build = true,
            "--rie-dir" => opts.rie_dir = Some(args.next().expect("--rie-dir <dir>").into()),
            "--env-vars" => opts.env_vars_file = Some(args.next().expect("--env-vars <f>").into()),
            other => opts.function_identifier = Some(other.to_string()),
        }
    }
    match sam_local::local_invoke(opts).await {
        Ok(out) => {
            std::io::stdout().write_all(&out.stdout).unwrap();
            std::io::stdout().flush().unwrap();
        }
        Err(e) => {
            if let sam_local::LocalError::OutOfMemory { stdout } = &e {
                std::io::stdout().write_all(stdout).unwrap();
                std::io::stdout().flush().unwrap();
            }
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    }
}
