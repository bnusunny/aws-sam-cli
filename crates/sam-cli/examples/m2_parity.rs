//! M2 harness: diff the sam-rs surface against a click-tree dump of upstream `sam`.
//!
//! ```sh
//! python3 crates/sam-cli/tools/dump_click.py > py.json     # installed `sam`
//! cargo run -q -p sam-cli --example m2_parity -- py.json
//! ```
//!
//! Without an argument it uses the checked-in 1.174.1 dump. Exits 1 when flag parity is
//! incomplete. `--json` also prints both normalised trees.

use std::path::PathBuf;

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let print_json = args.iter().any(|a| a == "--json");
    args.retain(|a| a != "--json");
    let path = args.first().map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/click-tree-1.174.1.json")
    });
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let dump: serde_json::Value = serde_json::from_str(&text).expect("click dump is JSON");
    let overrides = sam_cli::parity::env_overrides();
    if !overrides.is_empty() {
        eprintln!("warning: env vars {overrides:?} are set and change the probed defaults");
    }
    let upstream = sam_cli::parity::python_tree(&dump);
    let ours = sam_cli::parity::rust_tree();
    if print_json {
        println!("{}", serde_json::to_string_pretty(&upstream).unwrap());
        println!("{}", serde_json::to_string_pretty(&ours).unwrap());
    }
    let report = sam_cli::parity::compare(&upstream, &ours);
    let reference = format!(
        "sam {} click tree ({})",
        dump["version"].as_str().unwrap_or("?"),
        path.display()
    );
    print!("{}", report.render(&reference));
    let complete = report.differences.is_empty() && report.longs_exact == report.longs_total;
    std::process::exit(if complete { 0 } else { 1 });
}
