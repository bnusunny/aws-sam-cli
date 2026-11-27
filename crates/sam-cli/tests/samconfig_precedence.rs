//! Ports of upstream `tests/unit/commands/samconfig/test_samconfig.py` and the
//! `save_command_line_args_to_config` cases of `tests/unit/cli/test_cli_config_file.py`:
//! samconfig values reach each command with click's precedence and type conversion.

use std::ffi::OsString;
use std::path::Path;

use sam_cli::params::{self, Invocation, ParamsError, ResolveOptions, Source};
use sam_cli::Parsed;
use sam_common::samconfig::{SamConfig, DEFAULT_ENV};
use serde_json::{json, Value};

fn write_config(dir: &Path, cmd: &[&str], values: Value) {
    let mut c = SamConfig::new(dir, None).unwrap();
    for (k, v) in values.as_object().unwrap() {
        c.put(cmd, "parameters", k, v.clone(), DEFAULT_ENV);
    }
    c.flush().unwrap();
}

fn resolve_in(dir: &Path, argv: &[&str]) -> Result<Invocation, ParamsError> {
    let argv: Vec<OsString> = std::iter::once("sam")
        .chain(argv.iter().copied())
        .map(OsString::from)
        .collect();
    let (parsed, _) = sam_cli::parse(argv).expect("parses");
    let Parsed::Leaf {
        spec,
        command,
        matches,
    } = parsed
    else {
        panic!("not a leaf")
    };
    let opts = ResolveOptions {
        config_dir: dir.to_owned(),
        ..ResolveOptions::default()
    };
    params::resolve(&command, spec, &matches, &opts)
}

fn resolve(dir: &Path, argv: &[&str]) -> Invocation {
    resolve_in(dir, argv).unwrap_or_else(|e| panic!("{e:?}"))
}

fn usage_error(dir: &Path, argv: &[&str]) -> String {
    match resolve_in(dir, argv) {
        Err(ParamsError::Usage(e)) => {
            assert_eq!(e.exit_code(), 2);
            e.to_string()
        }
        other => panic!("expected a usage error, got {other:?}"),
    }
}

fn build_config() -> Value {
    json!({
        "resource_logical_id": "foo",
        "template_file": "mytemplate.yaml",
        "base_dir": "basedir",
        "build_dir": "builddir",
        "cache_dir": "cachedir",
        "cache": false,
        "use_container": true,
        "manifest": "requirements.txt",
        "docker_network": "mynetwork",
        "skip_pull_image": true,
        "parameter_overrides": "ParameterKey=Key,ParameterValue=Value ParameterKey=Key2,ParameterValue=Value2",
        "container_env_var": [""],
        "container_env_var_file": "file",
        "build_image": [""],
        "exclude": [""],
        "mount_with": "read",
        "mount_symlinks": true,
    })
}

#[test]
fn build_reads_every_parameter_from_samconfig() {
    let d = tempfile::tempdir().unwrap();
    write_config(d.path(), &["build"], build_config());
    let inv = resolve(d.path(), &["build"]);
    assert_eq!(inv.arguments["resource_logical_id"], json!("foo"));
    for (name, want) in [
        ("template_file", json!("mytemplate.yaml")),
        ("base_dir", json!("basedir")),
        ("build_dir", json!("builddir")),
        ("cache_dir", json!("cachedir")),
        ("use_container", json!(true)),
        ("cached", json!(false)),
        ("parallel", json!(false)),
        ("manifest", json!("requirements.txt")),
        ("docker_network", json!("mynetwork")),
        ("skip_pull_image", json!(true)),
        (
            "parameter_overrides",
            json!("ParameterKey=Key,ParameterValue=Value ParameterKey=Key2,ParameterValue=Value2"),
        ),
        ("container_env_var", json!([""])),
        ("container_env_var_file", json!("file")),
        ("build_image", json!([""])),
        ("exclude", json!([""])),
        // Case-insensitive choice, canonicalised as click does.
        ("mount_with", json!("READ")),
        ("mount_symlinks", json!(true)),
        ("hook_name", Value::Null),
        ("output", json!("text")),
    ] {
        assert_eq!(inv.get(name), &want, "{name}");
    }
    assert_eq!(
        inv.param("use_container").unwrap().source,
        Source::ConfigFile
    );
    assert_eq!(inv.param("parallel").unwrap().source, Source::Default);
    assert_eq!(
        inv.config_file.as_deref(),
        Some(d.path().join("samconfig.toml").as_path())
    );
}

#[test]
fn build_cli_negative_flag_overrides_samconfig() {
    let d = tempfile::tempdir().unwrap();
    write_config(d.path(), &["build"], build_config());
    let inv = resolve(d.path(), &["build", "--no-use-container"]);
    assert_eq!(inv.get("use_container"), &json!(false));
    assert_eq!(
        inv.param("use_container").unwrap().source,
        Source::CommandLine
    );
    let inv = resolve(d.path(), &["build", "--no-use-container", "-u"]);
    assert_eq!(
        inv.get("use_container"),
        &json!(true),
        "last of a flag pair wins"
    );
}

#[test]
fn build_no_cached_override_and_multiple_from_cli() {
    let d = tempfile::tempdir().unwrap();
    let mut cfg = build_config();
    cfg["cached"] = json!(true);
    write_config(d.path(), &["build"], cfg);
    let inv = resolve(
        d.path(),
        &[
            "build",
            "--no-cached",
            // ContainerOptions: samconfig's use_container does not count (click `opts`).
            "-u",
            "-e",
            "A=1",
            "--container-env-var",
            "B=2",
            "-bi",
            "img",
        ],
    );
    assert_eq!(inv.get("cached"), &json!(false));
    // CLI values replace (not extend) the samconfig list, as with click's default_map.
    assert_eq!(inv.get("container_env_var"), &json!(["A=1", "B=2"]));
    assert_eq!(inv.get("build_image"), &json!(["img"]));
}

#[test]
fn scalar_for_multiple_option_becomes_a_list() {
    let d = tempfile::tempdir().unwrap();
    write_config(
        d.path(),
        &["build"],
        json!({"container_env_var": "A=1", "exclude": "Fn"}),
    );
    let inv = resolve(d.path(), &["build"]);
    assert_eq!(inv.get("container_env_var"), &json!(["A=1"]));
    assert_eq!(inv.get("exclude"), &json!(["Fn"]));
}

#[test]
fn local_start_api_integer_and_global_section() {
    let d = tempfile::tempdir().unwrap();
    write_config(
        d.path(),
        &["local", "start-api"],
        json!({"port": 12345, "host": "127.0.0.1", "debug_port": [1, 2, 3], "warm_containers": "eager"}),
    );
    write_config(
        d.path(),
        &["global"],
        json!({"region": "eu-west-1", "port": 1, "profile": "dev"}),
    );
    let inv = resolve(d.path(), &["local", "start-api"]);
    assert_eq!(
        inv.get("port"),
        &json!(12345),
        "command section wins over global"
    );
    assert_eq!(inv.get("region"), &json!("eu-west-1"));
    assert_eq!(inv.get("profile"), &json!("dev"));
    assert_eq!(inv.get("debug_port"), &json!([1, 2, 3]));
    assert_eq!(inv.get("warm_containers"), &json!("EAGER"));
    let inv = resolve(d.path(), &["local", "start-api", "--port", "9999"]);
    assert_eq!(inv.get("port"), &json!(9999));
}

#[test]
fn string_values_are_converted_like_click() {
    let d = tempfile::tempdir().unwrap();
    write_config(
        d.path(),
        &["local", "start-api"],
        json!({"port": "3005", "skip_pull_image": "yes"}),
    );
    let inv = resolve(d.path(), &["local", "start-api"]);
    assert_eq!(inv.get("port"), &json!(3005));
    assert_eq!(inv.get("skip_pull_image"), &json!(true));
}

#[test]
fn invalid_samconfig_values_are_usage_errors() {
    let d = tempfile::tempdir().unwrap();
    write_config(d.path(), &["local", "start-api"], json!({"port": "abc"}));
    let e = usage_error(d.path(), &["local", "start-api"]);
    assert!(
        e.contains("Invalid value for '--port' / '-p': 'abc' is not a valid integer."),
        "{e}"
    );
    write_config(d.path(), &["build"], json!({"mount_with": "SOMETIMES"}));
    let e = usage_error(d.path(), &["build"]);
    assert!(
        e.contains("'SOMETIMES' is not one of 'READ', 'WRITE'."),
        "{e}"
    );
}

#[test]
fn required_option_from_samconfig_satisfies_requirement() {
    let d = tempfile::tempdir().unwrap();
    let e = usage_error(d.path(), &["sync"]);
    assert!(e.contains("Missing option '--stack-name'."), "{e}");
    write_config(d.path(), &["sync"], json!({"stack_name": "app"}));
    assert_eq!(
        resolve(d.path(), &["sync"]).get("stack_name"),
        &json!("app")
    );
}

#[test]
fn required_argument_can_come_from_samconfig() {
    let d = tempfile::tempdir().unwrap();
    let e = usage_error(d.path(), &["remote", "callback", "succeed"]);
    assert!(e.contains("Missing argument 'CALLBACK_ID'."), "{e}");
    write_config(
        d.path(),
        &["remote", "callback", "succeed"],
        json!({"callback_id": "cb-1"}),
    );
    let inv = resolve(d.path(), &["remote", "callback", "succeed"]);
    assert_eq!(inv.arguments["callback_id"], json!("cb-1"));
}

#[test]
fn secondary_option_name_template_validate() {
    // "--template" is an alias of "--template-file".
    let d = tempfile::tempdir().unwrap();
    write_config(
        d.path(),
        &["validate"],
        json!({"template": "mytemplate.yaml"}),
    );
    assert_eq!(
        resolve(d.path(), &["validate"]).get("template_file"),
        &json!("mytemplate.yaml")
    );
    assert_eq!(
        resolve(d.path(), &["validate", "--template", "t.yaml"]).get("template_file"),
        &json!("t.yaml")
    );
}

#[test]
fn config_env_selects_environment() {
    let d = tempfile::tempdir().unwrap();
    let mut c = SamConfig::new(d.path(), None).unwrap();
    c.put(
        &["deploy"],
        "parameters",
        "stack_name",
        json!("dev-stack"),
        "default",
    );
    c.put(
        &["deploy"],
        "parameters",
        "stack_name",
        json!("prod-stack"),
        "prod",
    );
    c.flush().unwrap();
    assert_eq!(
        resolve(d.path(), &["deploy"]).get("stack_name"),
        &json!("dev-stack")
    );
    assert_eq!(
        resolve(d.path(), &["deploy", "--config-env", "prod"]).get("stack_name"),
        &json!("prod-stack")
    );
    assert_eq!(
        resolve(d.path(), &["deploy", "--config-env", "none"]).get("stack_name"),
        &Value::Null
    );
}

#[test]
fn config_file_discovery_and_explicit_file() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("samconfig.yaml"),
        "version: 0.1\ndefault:\n  deploy:\n    parameters:\n      stack_name: from-yaml\n",
    )
    .unwrap();
    assert_eq!(
        resolve(d.path(), &["deploy"]).get("stack_name"),
        &json!("from-yaml")
    );
    std::fs::write(
        d.path().join("other.toml"),
        "version = 0.1\n[default.deploy.parameters]\nstack_name = \"other\"\n",
    )
    .unwrap();
    assert_eq!(
        resolve(d.path(), &["deploy", "--config-file", "other.toml"]).get("stack_name"),
        &json!("other")
    );
    let Err(ParamsError::Config(e)) =
        resolve_in(d.path(), &["deploy", "--config-file", "missing.toml"])
    else {
        panic!("expected a config error")
    };
    assert_eq!(
        e.to_string(),
        "Config file missing.toml does not exist or could not be read!"
    );
    assert_eq!(e.exit_code(), 1);
    // The default name may be missing without error.
    let empty = tempfile::tempdir().unwrap();
    assert!(
        resolve(empty.path(), &["deploy", "--config-file", "samconfig.toml"])
            .config_file
            .is_none()
    );
}

#[test]
fn broken_samconfig_is_a_config_error() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("samconfig.toml"),
        "[default.deploy.parameters\n",
    )
    .unwrap();
    let Err(ParamsError::Config(e)) = resolve_in(d.path(), &["deploy"]) else {
        panic!("expected a config error")
    };
    // As upstream (`SamConfig()` raises outside the "Error reading configuration" try):
    // tomlkit's own ParseError text.
    assert_eq!(
        e.to_string(),
        "Unexpected character: '\\n' at line 1 col 26",
        "{e}"
    );
}

#[test]
fn save_params_writes_command_line_values_only() {
    let d = tempfile::tempdir().unwrap();
    write_config(d.path(), &["build"], json!({"cached": true}));
    let inv = resolve(
        d.path(),
        &[
            "build",
            "--save-params",
            "--use-container",
            "-e",
            "A=1",
            "--region",
            "us-west-2",
            "--output",
            "json",
            "--config-env",
            "default",
            "--debug",
            "--profile",
            "dev",
            "--beta-features",
        ],
    );
    params::save_params(&inv, d.path()).unwrap();
    let doc = SamConfig::new(d.path(), None).unwrap().document();
    let saved = &doc["default"]["build"]["parameters"];
    assert_eq!(saved["use_container"], json!(true));
    assert_eq!(saved["container_env_var"], json!(["A=1"]));
    assert_eq!(saved["cached"], json!(true), "kept from the file");
    assert!(saved.get("save_params").is_none());
    assert!(saved.get("config_env").is_none());
    assert!(
        saved.get("output").is_none(),
        "structured output option is never saved"
    );
    // `--region`, `--profile`, `--debug`, `--beta-features` are `expose_value=False`
    // upstream: absent from `ctx.params`, so never saved to the command section. Region is
    // written to the global section only.
    for name in ["region", "profile", "debug", "beta_features"] {
        assert!(saved.get(name).is_none(), "{name} saved: {saved}");
    }
    assert_eq!(
        doc["default"]["global"]["parameters"],
        json!({"region": "us-west-2"})
    );
}

#[test]
fn without_save_params_nothing_is_written() {
    let d = tempfile::tempdir().unwrap();
    let inv = resolve(d.path(), &["build", "--use-container"]);
    params::save_params(&inv, d.path()).unwrap();
    assert!(!d.path().join("samconfig.toml").exists());
}

#[test]
fn save_params_writes_keys_in_command_line_order() {
    // Python sam 1.166.2, same argv: cached, parallel, use_container (spec order differs).
    let d = tempfile::tempdir().unwrap();
    let inv = resolve(
        d.path(),
        &["build", "--cached", "--parallel", "-u", "--save-params"],
    );
    params::save_params(&inv, d.path()).unwrap();
    let text = std::fs::read_to_string(d.path().join("samconfig.toml")).unwrap();
    assert!(
        text.starts_with(
            "version = 0.1\n\n[default.build.parameters]\ncached = true\nparallel = true\nuse_container = true\n\n[default.global.parameters]\nregion = "
        ),
        "{text}"
    );
}
