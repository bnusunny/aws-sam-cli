//! SAM CLI's bundled `sam init` templates (`samcli/lib/init/templates`, aws-sam-cli 1.174.1,
//! Apache-2.0; see NOTICE), embedded in the binary by `build.rs`, and the bundled manifest
//! `samcli/lib/init/local_manifest.json`. Upstream uses them when the app-templates repo
//! cannot be cloned, or its manifest lacks the runtime.

use std::path::Path;

use crate::cookiecutter::{CcError, Fetched};

include!(concat!(env!("OUT_DIR"), "/bundled_templates.rs"));

/// `get_local_manifest_path()`'s content.
pub const LOCAL_MANIFEST: &str = include_str!("../../../assets/local_manifest.json");

/// Marks a bundled template location (`_templates/<dir>` upstream) until it is extracted.
/// The NUL byte keeps a user's `--location` (a command-line argument cannot hold one) from
/// ever naming a bundled template (review-r10-w3 F7).
pub const LOCATION_PREFIX: &str = "\0sam-rs-bundled-template:";

/// The location string for the bundled template `dir` (`cookiecutter-aws-sam-hello-*`).
pub fn location(dir: &str) -> String {
    format!("{LOCATION_PREFIX}{dir}")
}

/// Writes the bundled template named by `location` into a run-owned temp dir (removed when
/// the value is dropped); `None` when `location` is not a bundled one.
pub fn extract(location: &str) -> Option<Result<Fetched, CcError>> {
    let name = location.strip_prefix(LOCATION_PREFIX)?;
    // Only plain names below the bundle: a mapped template dir, or `image_templates/...`.
    let first = name.split('/').next().unwrap_or_default();
    let known = first == "image_templates"
        || super::data::RUNTIME_DEP_TEMPLATE_MAPPING
            .iter()
            .any(|(_, _, dir)| *dir == first);
    if !known
        || name
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
    {
        return None;
    }
    Some((|| {
        let out = Fetched::temp_with(name)?;
        let prefix = format!("{name}/");
        for (rel, body, exec) in FILES {
            let Some(rel) = rel.strip_prefix(&prefix) else {
                continue;
            };
            let target = out.dir.join(Path::new(rel));
            if let Some(p) = target.parent() {
                std::fs::create_dir_all(p)?;
            }
            std::fs::write(&target, body)?;
            if *exec {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
            }
        }
        Ok(out)
    })())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_bundled_template_is_embedded() {
        for (_, _, dir) in super::super::data::RUNTIME_DEP_TEMPLATE_MAPPING {
            let prefix = format!("{dir}/");
            assert!(
                FILES
                    .iter()
                    .any(|(p, _, _)| *p == format!("{prefix}cookiecutter.json")),
                "{dir}"
            );
        }
        assert!(FILES.iter().any(|(p, _, x)| p.ends_with("/gradlew") && *x));
        serde_json::from_str::<serde_json::Value>(LOCAL_MANIFEST).unwrap();
    }
}
