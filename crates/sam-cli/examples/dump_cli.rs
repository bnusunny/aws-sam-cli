//! Prints the sam-rs command surface in the M2 parity shape (see `sam_cli::parity`).
//!
//! `cargo run -q -p sam-cli --example dump_cli > rust-tree.json`

fn main() {
    let tree = sam_cli::parity::rust_tree();
    println!(
        "{}",
        serde_json::to_string_pretty(&tree).expect("tree serialises")
    );
}
