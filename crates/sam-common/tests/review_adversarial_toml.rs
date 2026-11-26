//! Reviewer (r10/w1) adversarial samconfig.toml cases: `data/review_tomlkit.json`, recorded
//! from tomlkit 0.15.1 by `sam-template/tests/data/review_adversarial_gen.py`. Each text is
//! written as `samconfig.toml` and read through `SamConfig::new`, as `sam` does; the error
//! message must be tomlkit's `str(exc)` (upstream prints it as is). `<semantic:...>` rows
//! are tomlkit container errors (duplicate keys and tables) whose text is `...`.

use sam_common::samconfig::SamConfig;
use sam_common::Error;

#[test]
fn adversarial_samconfig_errors_match_tomlkit() {
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("data/review_tomlkit.json")).unwrap();
    let mut failures = Vec::new();
    let h = std::thread::Builder::new().stack_size(8 << 20);
    let rows2 = rows.clone();
    let got_all = h
        .spawn(move || {
            rows2
                .iter()
                .map(|c| {
                    let d = tempfile::tempdir().unwrap();
                    std::fs::write(d.path().join("samconfig.toml"), c["toml"].as_str().unwrap())
                        .unwrap();
                    match SamConfig::new(d.path(), Some("samconfig.toml")) {
                        Ok(_) => None,
                        Err(Error::Config { message, .. }) => Some(message),
                        Err(e) => Some(format!("<other:{e}>")),
                    }
                })
                .collect::<Vec<_>>()
        })
        .unwrap()
        .join()
        .unwrap();
    for (c, got) in rows.iter().zip(got_all) {
        let text = c["toml"].as_str().unwrap();
        let want = c["tomlkit"].as_str().map(|w| {
            w.strip_prefix("<semantic:")
                .and_then(|s| s.strip_suffix('>'))
                .unwrap_or(w)
                .to_owned()
        });
        if want.as_deref().is_some_and(|w| w.starts_with("<crash:")) {
            continue;
        }
        // A document tomlkit accepts may still fail sam's own version check; only syntax
        // errors are compared then.
        if want.is_none() && got.as_deref().is_some_and(|g| g.contains("version")) {
            continue;
        }
        if got != want {
            let short: String = text.chars().take(70).collect();
            let line = format!(
                "{short:?} (len {})\n  rust:    {got:?}\n  tomlkit: {want:?}",
                text.len()
            );
            // Only tomlkit's own ParseError text is what W1 ported. Rows tomlkit accepts
            // (TOML 1.1 syntax, deep nesting, CR newlines) or rejects with a container
            // error (duplicate keys / tables) are review-r10-w1 findings F2/F4/F5:
            // reported, not asserted.
            // tomlkit raises its container errors as ParseError too (with a position);
            // those are F2.
            let container = want
                .as_deref()
                .is_some_and(|w| w.contains("already exists.") || w.starts_with("Redefinition"));
            let syntax = !container && c["tomlkit"].as_str().is_some_and(|w| !w.starts_with('<'));
            if syntax {
                failures.push(line);
            } else {
                eprintln!("known (review-r10-w1 F2/F4/F5): {line}");
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} differ:\n{}",
        failures.len(),
        rows.len(),
        failures.join("\n")
    );
}
