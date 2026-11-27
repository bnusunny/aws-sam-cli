//! `hooks/prepare/makefile_generator.py`: the Makefile with one `build-<LogicalId>` rule
//! per Lambda resource, the `*.args.json` files those rules read, the backend override and
//! the copied helper scripts.

use std::io::Write;
use std::path::Path;

use serde_json::json;

use crate::error::{os_error, PrepareError};
use crate::pyfmt::{convert_path_to_unix_path, os_join, pathlib_relative_to, pathlib_str};
use crate::types::SamMetadataResource;
use crate::utils::str_checksum;

type Result<T> = std::result::Result<T, PrepareError>;

const TERRAFORM_BUILD_SCRIPT: &str = "copy_terraform_built_artifacts.py";
const ZIP_UTILS_MODULE: &str = "zip.py";
const TF_BACKEND_OVERRIDE_FILENAME: &str = "z_samcli_backend_override";
const ARGS_FILE_SUFFIX: &str = ".args.json";
const ARGS_FILE_NAME_HASH_LEN: usize = 16;

/// `samcli/hook_packages/terraform/copy_terraform_built_artifacts.py`, verbatim.
pub const COPY_TERRAFORM_BUILT_ARTIFACTS_PY: &str =
    include_str!("../py/copy_terraform_built_artifacts.py");
/// `samcli/local/lambdafn/zip.py`, verbatim.
pub const ZIP_PY: &str = include_str!("../py/zip.py");

/// `PendingArgsFile`: an args file built with its rule but written only by
/// [`generate_makefile`], once every rule generated without error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingArgsFile {
    pub path: String,
    pub expression: String,
    pub target: String,
}

/// `generate_makefile_rule_for_lambda_resource`.
pub fn generate_makefile_rule_for_lambda_resource(
    sam_metadata_resource: &SamMetadataResource,
    logical_id: &str,
    terraform_application_dir: &str,
    python_command_name: &str,
    output_dir: &str,
    mount_symlinks: bool,
) -> Result<(String, PendingArgsFile)> {
    let target = get_makefile_build_target(logical_id);
    let resource_address = sam_metadata_resource
        .resource
        .get("address")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let (command, pending) = build_makerule_python_command(
        python_command_name,
        output_dir,
        resource_address,
        sam_metadata_resource,
        terraform_application_dir,
        logical_id,
        mount_symlinks,
    )?;
    Ok((
        format!("{target}{}", format_makefile_recipe(&command)),
        pending,
    ))
}

/// `generate_makefile`: writes the args files (after pruning stale ones), the backend
/// override, the helper scripts and the Makefile.
pub fn generate_makefile(
    makefile_rules: &[String],
    pending_args_files: &[PendingArgsFile],
    output_directory_path: &str,
) -> Result<()> {
    let out = Path::new(output_directory_path);
    if !out.exists() {
        std::fs::create_dir_all(out).map_err(|e| os_error(&e, out))?;
    }
    let entries = std::fs::read_dir(out).map_err(|e| os_error(&e, out))?;
    for entry in entries {
        let entry = entry.map_err(|e| os_error(&e, out))?;
        if entry
            .file_name()
            .to_string_lossy()
            .ends_with(ARGS_FILE_SUFFIX)
        {
            let p = entry.path();
            std::fs::remove_file(&p).map_err(|e| os_error(&e, &p))?;
        }
    }
    for pending in pending_args_files {
        let content = sam_template::pyjson::dumps(
            &json!({"expression": pending.expression, "target": pending.target}),
            &Default::default(),
        );
        write_file(Path::new(&pending.path), &content)?;
    }
    generate_backend_override_file(output_directory_path)?;
    write_file(
        &out.join(TERRAFORM_BUILD_SCRIPT),
        COPY_TERRAFORM_BUILT_ARTIFACTS_PY,
    )?;
    write_file(&out.join(ZIP_UTILS_MODULE), ZIP_PY)?;
    write_file(&out.join("Makefile"), &makefile_rules.concat())
}

fn write_file(path: &Path, content: &str) -> Result<()> {
    let mut f = std::fs::File::create(path).map_err(|e| os_error(&e, path))?;
    f.write_all(content.as_bytes())
        .map_err(|e| os_error(&e, path))
}

/// `_generate_backend_override_file`: a local backend on a fresh `<uuid4>.tfstate`.
fn generate_backend_override_file(output_directory_path: &str) -> Result<()> {
    let content = format!(
        "terraform {{\n  backend \"local\" {{\n    path = \"./{}.tfstate\"\n  }}\n}}\n",
        uuid4()
    );
    write_file(
        &Path::new(output_directory_path).join(TF_BACKEND_OVERRIDE_FILENAME),
        &content,
    )
}

/// `str(uuid.uuid4())` from the OS random source.
fn uuid4() -> String {
    let mut bytes = [0u8; 16];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
        .is_ok();
    if !filled {
        // No /dev/urandom: derive the bytes from std's randomly seeded hasher.
        use std::hash::{BuildHasher, Hasher};
        for chunk in bytes.chunks_mut(8) {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u128(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos()),
            );
            chunk.copy_from_slice(&h.finish().to_le_bytes()[..chunk.len()]);
        }
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let h = hex::encode(bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// `_build_makerule_python_command`.
fn build_makerule_python_command(
    python_command_name: &str,
    output_dir: &str,
    resource_address: &str,
    sam_metadata_resource: &SamMetadataResource,
    terraform_application_dir: &str,
    logical_id: &str,
    mount_symlinks: bool,
) -> Result<(String, PendingArgsFile)> {
    let jpath = build_jpath_string(sam_metadata_resource, resource_address);
    let relative = |p: &str| -> Result<String> {
        let p = pathlib_str(p);
        pathlib_relative_to(&p, terraform_application_dir)
            .map(|r| convert_path_to_unix_path(&r))
            .ok_or_else(|| {
                // upstream: PurePath.relative_to -> ValueError (Python 3.12 wording)
                PrepareError::unexpected(
                    "ValueError",
                    format!(
                        "{} is not in the subpath of {}",
                        crate::pyfmt::repr_str(&p),
                        crate::pyfmt::repr_str(&pathlib_str(terraform_application_dir))
                    ),
                )
            })
    };
    let script_path = relative(&os_join(output_dir, TERRAFORM_BUILD_SCRIPT))?;
    let args_file_path = get_args_file_path(output_dir, logical_id);
    let args_relative = relative(&args_file_path)?;
    let mut command = format!(
        "{python_command_name} \"{script_path}\" --directory \"$(ARTIFACTS_DIR)\" --args-file \"{args_relative}\""
    );
    if mount_symlinks {
        command.push_str(" --mount-symlinks");
    }
    Ok((
        command,
        PendingArgsFile {
            path: args_file_path,
            expression: jpath,
            target: resource_address.to_string(),
        },
    ))
}

/// `_get_args_file_path`: `<output_dir>/<md5(logical_id)[:16]>.args.json`.
fn get_args_file_path(output_dir: &str, logical_id: &str) -> String {
    os_join(
        output_dir,
        &format!(
            "{}{ARGS_FILE_SUFFIX}",
            &str_checksum(logical_id)[..ARGS_FILE_NAME_HASH_LEN]
        ),
    )
}

/// `_get_makefile_build_target`.
fn get_makefile_build_target(logical_id: &str) -> String {
    format!("build-{logical_id}:\n")
}

/// `_format_makefile_recipe`.
fn format_makefile_recipe(rule: &str) -> String {
    format!("\t{rule}\n")
}

/// `_build_jpath_string`: the path from the plan's `values.root_module` to the metadata
/// resource's `built_output_path`.
pub fn build_jpath_string(
    sam_metadata_resource: &SamMetadataResource,
    resource_address: &str,
) -> String {
    let child_modules: String =
        get_parent_modules(sam_metadata_resource.current_module_address.as_deref())
            .iter()
            .map(|m| format!("|child_modules|[?address=={m}]"))
            .collect();
    format!(
        "|values|root_module{child_modules}|resources|[?address==\"{resource_address}\"]|values|triggers|built_output_path"
    )
}

/// `_get_parent_modules`: `module.a.module.b` -> [`module.a`, `module.a.module.b`].
pub fn get_parent_modules(module_address: Option<&str>) -> Vec<String> {
    let Some(address) = module_address.filter(|a| !a.is_empty()) else {
        return Vec::new();
    };
    let parts: Vec<&str> = address.split('.').collect();
    let modules: Vec<String> = parts.chunks(2).map(|c| c.join(".")).collect();
    let mut out: Vec<String> = Vec::new();
    for m in modules {
        let full = match out.last() {
            Some(prev) => format!("{prev}.{m}"),
            None => m,
        };
        out.push(full);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TfResource;

    fn metadata(module: Option<&str>, address: &str) -> SamMetadataResource {
        SamMetadataResource {
            current_module_address: module.map(str::to_string),
            resource: json!({"address": address}),
            config_resource: TfResource {
                address: String::new(),
                resource_type: String::new(),
                module: 0,
                attributes: Default::default(),
                module_full_address: None,
            },
        }
    }

    // test_makefile_generator.py::test_get_parent_modules
    #[test]
    fn parent_modules() {
        assert_eq!(
            get_parent_modules(Some("module.level1_lambda.module.level2_lambda")),
            vec![
                "module.level1_lambda".to_string(),
                "module.level1_lambda.module.level2_lambda".to_string()
            ]
        );
        assert!(get_parent_modules(None).is_empty());
    }

    // test_makefile_generator.py::test_build_jpath_string
    #[test]
    fn jpath() {
        let addr = "module.level1_lambda.module.level2_lambda.null_resource.sam_metadata_aws_lambda_function";
        assert_eq!(
            build_jpath_string(&metadata(Some("module.level1_lambda.module.level2_lambda"), addr), addr),
            "|values|root_module|child_modules|[?address==module.level1_lambda]\
             |child_modules|[?address==module.level1_lambda.module.level2_lambda]|resources|\
             [?address==\"module.level1_lambda.module.level2_lambda.null_resource.sam_metadata_aws_lambda_function\"]\
             |values|triggers|built_output_path"
        );
        assert_eq!(
            build_jpath_string(&metadata(None, "null_resource.sam_metadata_f"), "null_resource.sam_metadata_f"),
            "|values|root_module|resources|[?address==\"null_resource.sam_metadata_f\"]|values|triggers|built_output_path"
        );
    }

    #[test]
    fn rule_and_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        let out = format!("{root}/.aws-sam-iacs/iacs_metadata");
        let m = metadata(None, "null_resource.sam_metadata_f");
        let (rule, pending) = generate_makefile_rule_for_lambda_resource(
            &m,
            "AwsLambdaFunctionF1234ABCD",
            root,
            "python3",
            &out,
            false,
        )
        .unwrap();
        let hash = &str_checksum("AwsLambdaFunctionF1234ABCD")[..16];
        assert_eq!(
            rule,
            format!(
                "build-AwsLambdaFunctionF1234ABCD:\n\tpython3 \".aws-sam-iacs/iacs_metadata/copy_terraform_built_artifacts.py\" \
                 --directory \"$(ARTIFACTS_DIR)\" --args-file \".aws-sam-iacs/iacs_metadata/{hash}.args.json\"\n"
            )
        );
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(format!("{out}/stale.args.json"), "x").unwrap();
        generate_makefile(
            std::slice::from_ref(&rule),
            std::slice::from_ref(&pending),
            &out,
        )
        .unwrap();
        assert!(!Path::new(&format!("{out}/stale.args.json")).exists());
        assert_eq!(
            std::fs::read_to_string(format!("{out}/Makefile")).unwrap(),
            rule
        );
        assert_eq!(
            std::fs::read_to_string(&pending.path).unwrap(),
            "{\"expression\": \"|values|root_module|resources|[?address==\\\"null_resource.sam_metadata_f\\\"]|values|triggers|built_output_path\", \"target\": \"null_resource.sam_metadata_f\"}"
        );
        let over = std::fs::read_to_string(format!("{out}/z_samcli_backend_override")).unwrap();
        assert!(over.starts_with("terraform {\n  backend \"local\" {\n    path = \"./"));
        assert!(over.ends_with(".tfstate\"\n  }\n}\n"));
        assert_eq!(
            std::fs::read_to_string(format!("{out}/zip.py")).unwrap(),
            ZIP_PY
        );
        let (rule, _) =
            generate_makefile_rule_for_lambda_resource(&m, "X", root, "py", &out, true).unwrap();
        assert!(rule.ends_with(" --mount-symlinks\n"));
    }
}
