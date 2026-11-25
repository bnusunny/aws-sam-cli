//! Port of upstream `test_override_with_cli_params_and_envvars`: CLI > env var > samconfig.
//! Its own test binary (one test) because it sets process environment variables.

use std::ffi::OsString;

use sam_cli::params::{self, ResolveOptions, Source};
use sam_cli::Parsed;
use sam_common::samconfig::{SamConfig, DEFAULT_ENV};
use serde_json::json;

#[test]
fn cli_beats_env_beats_samconfig() {
    let d = tempfile::tempdir().unwrap();
    let mut c = SamConfig::new(d.path(), None).unwrap();
    let config = json!({
        "template_file": "mytemplate.yaml",
        "host": "127.0.0.1",
        "port": 12345,
        "env_vars": "envvar.json",
        "debug_port": [1, 2, 3],
        "debug_args": "args",
        "debugger_path": "mypath",
        "container_env_vars": "container-envvar.json",
        "docker_volume_basedir": "basedir",
        "docker_network": "mynetwork",
        "log_file": "logfile",
        "layer_cache_basedir": "basedir",
        "skip_pull_image": true,
        "force_image_build": false,
        "shutdown": false,
        "invoke_image": ["image"],
        "no_memory_limit": true,
    });
    for (k, v) in config.as_object().unwrap() {
        c.put(
            &["local", "start-lambda"],
            "parameters",
            k,
            v.clone(),
            DEFAULT_ENV,
        );
    }
    c.flush().unwrap();

    for (k, v) in [
        ("SAM_TEMPLATE_FILE", "envtemplate.yaml"),
        ("SAM_SKIP_PULL_IMAGE", "False"),
        ("SAM_FORCE_IMAGE_BUILD", "False"),
        ("SAM_DOCKER_NETWORK", "envnetwork"),
        ("SAM_DEBUG_PORT", "13579"),
        ("DEBUGGER_ARGS", "envargs"),
        ("SAM_DOCKER_VOLUME_BASEDIR", "envbasedir"),
        ("SAM_LAYER_CACHE_BASEDIR", "envlayercache"),
    ] {
        std::env::set_var(k, v);
    }
    let argv: Vec<OsString> = [
        "sam",
        "local",
        "start-lambda",
        "--host",
        "otherhost",
        "--port",
        "9999",
        "--env-vars",
        "otherenvvar.json",
        "--debugger-path",
        "otherpath",
        "--container-env-vars",
        "other-containerenvvar.json",
        "--log-file",
        "otherlogfile",
        "--force-image-build",
        "--parameter-overrides",
        "A=123 C=D E=F12! G=H",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    let (parsed, _) = sam_cli::parse(argv).unwrap();
    let Parsed::Leaf {
        spec,
        command,
        matches,
    } = parsed
    else {
        panic!("not a leaf")
    };
    let opts = ResolveOptions {
        config_dir: d.path().to_owned(),
        ..ResolveOptions::default()
    };
    let inv = params::resolve(&command, spec, &matches, &opts).unwrap();

    for (name, want, source) in [
        ("host", json!("otherhost"), Source::CommandLine),
        ("port", json!(9999), Source::CommandLine),
        (
            "template_file",
            json!("envtemplate.yaml"),
            Source::Environment,
        ),
        ("env_vars", json!("otherenvvar.json"), Source::CommandLine),
        ("debug_port", json!([13579]), Source::Environment),
        ("debug_args", json!("envargs"), Source::Environment),
        ("debugger_path", json!("otherpath"), Source::CommandLine),
        (
            "container_env_vars",
            json!("other-containerenvvar.json"),
            Source::CommandLine,
        ),
        (
            "docker_volume_basedir",
            json!("envbasedir"),
            Source::Environment,
        ),
        ("docker_network", json!("envnetwork"), Source::Environment),
        ("log_file", json!("otherlogfile"), Source::CommandLine),
        (
            "layer_cache_basedir",
            json!("envlayercache"),
            Source::Environment,
        ),
        ("skip_pull_image", json!(false), Source::Environment),
        ("force_image_build", json!(true), Source::CommandLine),
        (
            "parameter_overrides",
            json!(["A=123 C=D E=F12! G=H"]),
            Source::CommandLine,
        ),
        ("invoke_image", json!(["image"]), Source::ConfigFile),
        ("no_memory_limit", json!(true), Source::ConfigFile),
        ("shutdown", json!(false), Source::ConfigFile),
    ] {
        let p = inv.param(name).unwrap_or_else(|| panic!("{name}"));
        assert_eq!((&p.value, p.source), (&want, source), "{name}");
    }
    assert_eq!(inv.arguments["function_logical_ids"], json!([]));
}
