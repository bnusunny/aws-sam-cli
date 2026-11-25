//! `sam` binary entry point.

#[tokio::main]
async fn main() {
    let code = sam_cli::run(std::env::args_os().collect()).await;
    std::process::exit(code);
}
