//! `lambda-builders`: JSON-RPC protocol 0.3 server, a drop-in for upstream's console script
//! (`python -m aws_lambda_builders`). Request from `argv[1]` or stdin; response on stdout; logs on
//! stderr at `LAMBDA_BUILDERS_LOG_LEVEL` (Python numeric levels, default 20 = INFO).

use std::io::{Read, Write};

fn main() {
    let level = match std::env::var("LAMBDA_BUILDERS_LOG_LEVEL")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(20)
    {
        0..=10 => tracing::Level::DEBUG,
        11..=20 => tracing::Level::INFO,
        21..=30 => tracing::Level::WARN,
        _ => tracing::Level::ERROR,
    };
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(level)
        .with_target(false)
        .without_time()
        .with_level(false)
        .init();
    // Upstream fails these with a traceback and exit 1, writing no response; so does this.
    let request = match std::env::args_os().nth(1) {
        Some(r) => r.into_string().unwrap_or_else(|r| {
            eprintln!("request argument is not valid UTF-8: {r:?}");
            std::process::exit(1)
        }),
        None => {
            let mut s = String::new();
            if let Err(e) = std::io::stdin().read_to_string(&mut s) {
                eprintln!("could not read the request from stdin: {e}");
                std::process::exit(1)
            }
            s
        }
    };
    let (response, code) = lambda_builders::rpc::handle_request(&request);
    let mut out = std::io::stdout();
    out.write_all(response.as_bytes()).expect("write stdout");
    out.flush().expect("flush stdout");
    std::process::exit(code);
}
