//! `sam` binary entry point.

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// install.sh tells a sam-rs `sam` from another program's (such as the Python AWS SAM CLI's)
/// by finding these bytes in the file; it never runs the file it replaces. scripts/dist.sh
/// refuses to pack a binary without them. Keep the three in sync.
const INSTALL_MARKER: &[u8] = b"sam-rs:install-marker:1";

#[tokio::main]
async fn main() {
    // Keeps the marker's bytes in the linked binary.
    std::hint::black_box(INSTALL_MARKER);
    let code = sam_cli::run(std::env::args_os().collect()).await;
    std::process::exit(code);
}
