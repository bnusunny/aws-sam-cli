//! Ports of upstream `tests/unit/lib/samconfig/{test_samconfig,test_file_manager}.py` and
//! `tests/unit/schema/test_schema_validation.py` (fixtures in `testdata/`, copied verbatim).

use std::path::Path;

use serde_json::{json, Value};

use super::*;

fn cfg(dir: &Path) -> SamConfig {
    SamConfig::new(dir, None).unwrap()
}

/// `_update_samconfig`: put, flush, and re-check the file is sane with version 0.1.
fn update(c: &mut SamConfig, cmd: &[&str], section: &str, key: &str, value: Value, env: &str) {
    c.put(cmd, section, key, value, env);
    c.flush().unwrap();
    assert!(c.exists());
    let reread = SamConfig::new(
        c.path().parent().unwrap(),
        c.path().file_name().and_then(|f| f.to_str()),
    )
    .unwrap();
    reread.sanity_check().unwrap();
    assert_eq!(reread.version(), Some(json!(SAM_CONFIG_VERSION)));
}

fn obj(v: Value) -> serde_json::Map<String, Value> {
    v.as_object().unwrap().clone()
}

#[test]
fn init_uses_default_file_name() {
    let d = tempfile::tempdir().unwrap();
    assert_eq!(
        cfg(d.path()).path(),
        d.path().join(DEFAULT_CONFIG_FILE_NAME)
    );
}

#[test]
fn stage_configuration_names() {
    let d = tempfile::tempdir().unwrap();
    let mut c = cfg(d.path());
    assert!(c.get_stage_configuration_names().is_empty());
    update(
        &mut c,
        &["myCommand"],
        "mySection",
        "port",
        json!(5401),
        "stage1",
    );
    update(
        &mut c,
        &["myCommand"],
        "mySection",
        "port",
        json!(5401),
        "stage2",
    );
    assert_eq!(c.get_stage_configuration_names(), ["stage1", "stage2"]);
    update(
        &mut c,
        &["myCommand"],
        "mySection",
        "port",
        json!(5401),
        DEFAULT_ENV,
    );
    assert_eq!(
        c.get_stage_configuration_names(),
        ["stage1", "stage2", DEFAULT_ENV]
    );
}

#[test]
fn param_overwrite() {
    let d = tempfile::tempdir().unwrap();
    let mut c = cfg(d.path());
    update(
        &mut c,
        &["myCommand"],
        "mySection",
        "port",
        json!(5401),
        "myEnv",
    );
    assert_eq!(
        c.get_all(&["myCommand"], "mySection", "myEnv"),
        obj(json!({"port": 5401}))
    );
    update(
        &mut c,
        &["myCommand"],
        "mySection",
        "port",
        json!(5402),
        "myEnv",
    );
    assert_eq!(
        c.get_all(&["myCommand"], "mySection", "myEnv"),
        obj(json!({"port": 5402}))
    );
}

#[test]
fn params_from_different_envs_cmds_sections_keys() {
    let d = tempfile::tempdir().unwrap();
    let mut c = cfg(d.path());
    update(
        &mut c,
        &["myCommand"],
        "mySection",
        "port",
        json!(5401),
        "myEnvA",
    );
    update(
        &mut c,
        &["myCommand"],
        "mySection",
        "port",
        json!(5402),
        "myEnvB",
    );
    assert_eq!(
        c.get_all(&["myCommand"], "mySection", "myEnvA"),
        obj(json!({"port": 5401}))
    );
    assert_eq!(
        c.get_all(&["myCommand"], "mySection", "myEnvB"),
        obj(json!({"port": 5402}))
    );

    update(
        &mut c,
        &["myCommand1"],
        "mySection",
        "port",
        json!("ABC"),
        "myEnv",
    );
    update(
        &mut c,
        &["myCommand2", "mySubCommand"],
        "mySection",
        "port",
        json!("DEF"),
        "myEnv",
    );
    assert_eq!(
        c.get_all(&["myCommand1"], "mySection", "myEnv"),
        obj(json!({"port": "ABC"}))
    );
    assert_eq!(
        c.get_all(&["myCommand2", "mySubCommand"], "mySection", "myEnv"),
        obj(json!({"port": "DEF"}))
    );

    update(
        &mut c,
        &["myCommand"],
        "mySection1",
        "testKey1",
        json!(true),
        "myEnv",
    );
    update(
        &mut c,
        &["myCommand"],
        "mySection2",
        "testKey2",
        json!(false),
        "myEnv",
    );
    assert_eq!(
        c.get_all(&["myCommand"], "mySection1", "myEnv"),
        obj(json!({"testKey1": true}))
    );
    assert_eq!(
        c.get_all(&["myCommand"], "mySection2", "myEnv"),
        obj(json!({"testKey2": false}))
    );

    update(
        &mut c,
        &["myCommand"],
        "mySection1",
        "testKey3",
        json!(321),
        "myEnv",
    );
    assert_eq!(
        c.get_all(&["myCommand"], "mySection1", "myEnv"),
        obj(json!({"testKey1": true, "testKey3": 321}))
    );
}

#[test]
fn global_param_is_inherited_and_command_wins() {
    let d = tempfile::tempdir().unwrap();
    let mut c = cfg(d.path());
    update(
        &mut c,
        &["global"],
        "mySection",
        "testKey1",
        json!("ValueFromGlobal1"),
        "myEnv",
    );
    assert_eq!(
        c.get_all(&["myCommand"], "mySection", "myEnv"),
        obj(json!({"testKey1": "ValueFromGlobal1"}))
    );
    update(
        &mut c,
        &["myCommand"],
        "mySection",
        "testKey1",
        json!("ValueFromCommand"),
        "myEnv",
    );
    update(
        &mut c,
        &["global"],
        "mySection",
        "testKey1",
        json!("ValueFromGlobal2"),
        "myEnv",
    );
    assert_eq!(
        c.get_all(&["myCommand"], "mySection", "myEnv"),
        obj(json!({"testKey1": "ValueFromCommand"}))
    );
}

#[test]
fn dedup_global_param() {
    let d = tempfile::tempdir().unwrap();
    let mut c = cfg(d.path());
    update(
        &mut c,
        &["global"],
        "mySection",
        "testKey",
        json!("ValueFromGlobal"),
        "myEnv",
    );
    update(
        &mut c,
        &["myCommand"],
        "mySection",
        "testKey",
        json!("ValueFromGlobal"),
        "myEnv",
    );
    assert_eq!(
        c.get_all(&["myCommand"], "mySection", "myEnv"),
        obj(json!({"testKey": "ValueFromGlobal"}))
    );
    let doc = c.document();
    assert_eq!(doc["myEnv"]["myCommand"]["mySection"], json!({}));
    assert_eq!(
        doc["myEnv"]["global"]["mySection"],
        json!({"testKey": "ValueFromGlobal"})
    );
}

#[test]
fn check_config_get_and_exists() {
    let d = tempfile::tempdir().unwrap();
    let mut c = cfg(d.path());
    update(
        &mut c,
        &["local", "start", "api"],
        "parameters",
        "port",
        json!(5401),
        DEFAULT_ENV,
    );
    assert!(c.exists());
    assert_eq!(
        c.get_all(&["local", "start", "api"], "parameters", DEFAULT_ENV),
        obj(json!({"port": 5401}))
    );
}

#[test]
fn version_checks() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join(DEFAULT_CONFIG_FILE_NAME);
    for (text, ok) in [
        ("version = \"aadeff\"\n[a.b.c]\nx = 1\n", false),
        ("[a.b.c]\nx = 1\n", false),
        ("version = 1\n[a.b.c]\nx = 1\n", false),
        ("version = 0.2\n[a.b.c]\nx = 1\n", true),
        ("", true),
    ] {
        std::fs::write(&p, text).unwrap();
        assert_eq!(SamConfig::new(d.path(), None).is_ok(), ok, "{text:?}");
    }
}

#[test]
fn write_keeps_non_standard_version() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("samconfig.toml"), "version = 0.2\n").unwrap();
    let mut c = cfg(d.path());
    c.put(
        &["local", "start", "api"],
        "parameters",
        "skip_pull_image",
        json!(true),
        DEFAULT_ENV,
    );
    c.flush().unwrap();
    assert_eq!(cfg(d.path()).version(), Some(json!(0.2)));
}

#[test]
fn flush_creates_file_and_dirs_only_when_non_empty() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("non-existing-dir");
    let mut c = SamConfig::new(&dir, Some("non-existing-file.toml")).unwrap();
    assert!(!c.exists());
    c.flush().unwrap();
    assert!(!c.exists(), "nothing to write, no need to create the file");
    c.put(
        &["any", "command"],
        "any-section",
        "any-key",
        json!("any-value"),
        DEFAULT_ENV,
    );
    c.flush().unwrap();
    assert!(c.exists());
}

#[test]
fn passed_filename_used() {
    let d = tempfile::tempdir().unwrap();
    let mut c = SamConfig::new(d.path(), Some("myconfigfile.toml")).unwrap();
    c.put(
        &["any", "command"],
        "section",
        "key",
        json!("value"),
        DEFAULT_ENV,
    );
    c.flush().unwrap();
    assert!(d.path().join("myconfigfile.toml").exists());
    assert!(!d.path().join(DEFAULT_CONFIG_FILE_NAME).exists());
}

#[test]
fn discovery_priority_toml_yaml_yml() {
    let d = tempfile::tempdir().unwrap();
    for ext in SUPPORTED_EXTENSIONS {
        let mut c = SamConfig::new(d.path(), Some(&format!("samconfig{ext}"))).unwrap();
        c.put(
            &["any", "command"],
            "section",
            "key",
            json!("value"),
            DEFAULT_ENV,
        );
        c.flush().unwrap();
    }
    for ext in SUPPORTED_EXTENSIONS {
        let c = cfg(d.path());
        assert_eq!(c.path(), d.path().join(format!("samconfig{ext}")));
        std::fs::remove_file(c.path()).unwrap();
    }
    assert_eq!(get_default_file(d.path()), DEFAULT_CONFIG_FILE_NAME);
}

#[test]
fn unsupported_extensions_are_errors() {
    let d = tempfile::tempdir().unwrap();
    for name in ["samconfig", "samconfig.jpeg", "samconfig.json"] {
        let err = SamConfig::new(d.path(), Some(name)).unwrap_err();
        assert!(
            err.to_string().contains("unsupported extension"),
            "{name}: {err}"
        );
        assert_eq!(err.exit_code(), 1);
    }
}

#[test]
fn to_key_joins_with_underscores() {
    assert_eq!(to_key(&["local", "start-api"]), "local_start_api");
    assert_eq!(
        to_key(&["remote", "test-event", "put"]),
        "remote_test_event_put"
    );
    assert_eq!(
        to_key(&["local generate-event", "s3"]),
        "local_generate_event_s3"
    );
}

// ---- file managers ----

#[test]
fn read_toml_and_invalid_toml() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("samconfig.toml"),
        "version = 0.1\n[config_env.topic.parameters]\nword = \"clarity\"\n",
    )
    .unwrap();
    assert_eq!(
        cfg(d.path()).document(),
        json!({"version": 0.1, "config_env": {"topic": {"parameters": {"word": "clarity"}}}})
    );
    std::fs::write(
        d.path().join("samconfig.toml"),
        "[config_env]\nword = clarity\n",
    )
    .unwrap();
    assert!(SamConfig::new(d.path(), None).is_err());
}

#[test]
fn write_toml_layout_matches_tomlkit() {
    let d = tempfile::tempdir().unwrap();
    let mut c = cfg(d.path());
    c.put(
        &["deploy"],
        "parameters",
        "stack_name",
        json!("app"),
        DEFAULT_ENV,
    );
    c.put(
        &["deploy"],
        "parameters",
        "capabilities",
        json!(["CAPABILITY_IAM", "X"]),
        DEFAULT_ENV,
    );
    c.put(
        &["local", "start-api"],
        "parameters",
        "port",
        json!(3000),
        DEFAULT_ENV,
    );
    c.put(
        &["global"],
        "parameters",
        "region",
        json!("us-east-1"),
        DEFAULT_ENV,
    );
    c.put(
        &["deploy"],
        "parameters",
        "region",
        json!("us-east-1"),
        DEFAULT_ENV,
    );
    c.put(
        &["deploy"],
        "parameters",
        "confirm_changeset",
        json!(true),
        DEFAULT_ENV,
    );
    c.flush().unwrap();
    // Observed output of upstream SamConfig for the same puts (blank lines aside).
    let expected = "version = 0.1\n\n[default.deploy.parameters]\nstack_name = \"app\"\n\
                    capabilities = [\"CAPABILITY_IAM\", \"X\"]\nconfirm_changeset = true\n\n\
                    [default.local_start_api.parameters]\nport = 3000\n\n\
                    [default.global.parameters]\nregion = \"us-east-1\"\n";
    let text = std::fs::read_to_string(c.path()).unwrap();
    assert_eq!(text.trim(), expected.trim());
}

#[test]
fn write_toml_preserves_comments_and_formatting() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("samconfig.toml"),
        "# top comment\nversion = 0.1\n\n[default.deploy.parameters]\n# keep me\nstack_name = \"old\" # trailing\n",
    )
    .unwrap();
    let mut c = cfg(d.path());
    c.put(
        &["deploy"],
        "parameters",
        "stack_name",
        json!("new"),
        DEFAULT_ENV,
    );
    c.put(
        &["deploy"],
        "parameters",
        "s3_prefix",
        json!("p"),
        DEFAULT_ENV,
    );
    c.put(&["build"], "parameters", "cached", json!(true), DEFAULT_ENV);
    c.flush().unwrap();
    let text = std::fs::read_to_string(c.path()).unwrap();
    assert!(text.starts_with("# top comment\nversion = 0.1\n"), "{text}");
    assert!(
        text.contains("# keep me\nstack_name = \"new\" # trailing\ns3_prefix = \"p\"\n"),
        "{text}"
    );
    assert!(
        text.contains("[default.build.parameters]\ncached = true"),
        "{text}"
    );
}

#[test]
fn toml_put_comment_and_empty_write() {
    let d = tempfile::tempdir().unwrap();
    let mut c = cfg(d.path());
    c.put_comment("This is a comment");
    c.flush().unwrap();
    assert!(!c.exists(), "comment-only document is empty");
    c.put(
        &["topic2"],
        "parameters",
        "word",
        json!("clarity"),
        "config_env",
    );
    c.flush().unwrap();
    let text = std::fs::read_to_string(c.path()).unwrap();
    assert!(text.contains("version = 0.1"));
    assert!(text.contains("[config_env.topic2.parameters]"));
    assert!(text.contains("word = \"clarity\""));
    assert!(text.starts_with("# This is a comment\n"));
    // The comment does not turn into data.
    assert!(cfg(d.path()).document().get("__comment__").is_none());
}

#[test]
fn read_and_write_yaml() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("samconfig.yaml");
    std::fs::write(
        &p,
        "version: 0.1\nconfig_env:\n  topic:\n    parameters:\n      word: clarity\n",
    )
    .unwrap();
    let mut c = cfg(d.path());
    assert_eq!(
        c.document(),
        json!({"version": 0.1, "config_env": {"topic": {"parameters": {"word": "clarity"}}}})
    );
    c.put(
        &["topic2"],
        "parameters",
        "word",
        json!("clarity"),
        "config_env",
    );
    c.put_comment("This is a comment");
    c.flush().unwrap();
    let text = std::fs::read_to_string(&p).unwrap();
    assert!(text.contains("version: 0.1"), "{text}");
    assert!(
        text.contains("config_env:\n  topic:\n    parameters:\n"),
        "{text}"
    );
    assert!(
        text.contains("  topic2:\n    parameters:\n      word: clarity"),
        "{text}"
    );
    assert!(text.contains("# This is a comment"), "{text}");
    std::fs::write(&p, "version: 0.1\nconfig_env: [unclosed\n").unwrap();
    assert!(SamConfig::new(d.path(), None).is_err());
}

// ---- schema (tests/unit/schema/test_schema_validation.py) ----

fn schema_cases(kind: &str) -> Vec<(String, Value)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/samconfig/testdata")
        .join(kind);
    let mut out: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .map(|p| {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            let doc = match SamConfig::new(p.parent().unwrap(), Some(&name)) {
                Ok(c) => c.document(),
                // A file without a usable version is rejected by the reader; validate its raw
                // content so the schema (which also requires `version`) gets to judge it.
                Err(_) => raw_document(&p),
            };
            (name, doc)
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn raw_document(p: &Path) -> Value {
    let text = std::fs::read_to_string(p).unwrap();
    if p.extension().is_some_and(|e| e == "toml") {
        table_to_json(text.parse::<DocumentMut>().unwrap().as_table())
    } else {
        Value::Object(read_yaml(p).unwrap())
    }
}

#[test]
fn schema_passing_cases_validate() {
    let cases = schema_cases("passing_tests");
    assert_eq!(cases.len(), 23);
    for (name, doc) in cases {
        assert_ne!(doc, json!({}), "{name} should be read");
        if let Err(e) = validate_schema(&doc) {
            panic!("{name} should validate: {e}");
        }
    }
}

#[test]
fn schema_failing_cases_are_rejected() {
    let cases = schema_cases("failing_tests");
    assert_eq!(cases.len(), 34);
    for (name, doc) in cases {
        assert_ne!(doc, json!({}), "{name} should be read");
        assert!(validate_schema(&doc).is_err(), "{name} should not validate");
    }
}

/// Review r8 H4: a samconfig that is not UTF-8 is an error (upstream's
/// `UnicodeDecodeError`), never an empty document a later flush would overwrite.
#[test]
fn non_utf8_samconfig_is_an_error_and_untouched() {
    for name in ["samconfig.toml", "samconfig.yaml"] {
        let d = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let p = d.path().join(name);
        let bytes = b"# caf\xe9\nversion = 0.1\n[default.build.parameters]\ncached = true\n";
        std::fs::write(&p, bytes).unwrap();
        let Err(e) = SamConfig::new(d.path(), Some(name)) else {
            panic!("{name} should not load");
        };
        let err = e.to_string();
        assert!(
            err.contains(
                "'utf-8' codec can't decode byte 0xe9 in position 5: invalid continuation byte"
            ),
            "{err}"
        );
        assert_eq!(std::fs::read(&p).unwrap(), bytes);
    }
}

#[test]
fn unicode_decode_error_messages() {
    let msg = |b: &[u8]| unicode_decode_error(b, std::str::from_utf8(b).unwrap_err());
    assert_eq!(
        msg(b"ab\x80"),
        "'utf-8' codec can't decode byte 0x80 in position 2: invalid start byte"
    );
    assert_eq!(
        msg(b"\xe2\x82x"),
        "'utf-8' codec can't decode bytes in position 0-1: invalid continuation byte"
    );
    assert_eq!(
        msg(b"a\xe2\x82"),
        "'utf-8' codec can't decode bytes in position 1-2: unexpected end of data"
    );
}
