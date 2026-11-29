//! `sam` binary entry point.

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() {
    let code = sam_cli::run(std::env::args_os().collect()).await;
    std::process::exit(code);
}
