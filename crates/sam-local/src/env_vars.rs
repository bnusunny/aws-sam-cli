//! Container environment for one invoke: port of `samcli/local/lambdafn/env_vars.py`, the
//! override selection of `LocalLambdaRunner._make_env_vars` and the `--env-vars` file reader of
//! `InvokeContext._get_env_vars_value`.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Map, Value};

use crate::LocalError;
use sam_providers::Function;

/// Credentials handed to the container. sam-local never reads credentials itself: the
/// caller resolves `--profile` and passes them here; `None` means upstream's dummy values.
/// `Debug` masks `key`, `secret` and `session_token` (r24 F05).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct AwsCreds {
    pub region: Option<String>,
    pub key: Option<String>,
    pub secret: Option<String>,
    pub session_token: Option<String>,
}

/// `Some("*****")` for a set secret, `None` for an unset one, in a `Debug` struct.
pub(crate) fn masked(v: &Option<String>) -> Option<&'static str> {
    v.as_ref().map(|_| "*****")
}

/// The keys of an environment map, for a `Debug` that must not print its values.
pub(crate) fn keys<'a>(k: impl Iterator<Item = &'a String>) -> Vec<&'a str> {
    k.map(String::as_str).collect()
}

impl std::fmt::Debug for AwsCreds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AwsCreds")
            .field("region", &self.region)
            .field("key", &masked(&self.key))
            .field("secret", &masked(&self.secret))
            .field("session_token", &masked(&self.session_token))
            .finish()
    }
}

/// `boto3.session.Session(profile_name=profile, region_name=explicit).region_name`: the
/// explicit region, else `AWS_DEFAULT_REGION`, else the profile's `region` in the AWS config
/// file (`AWS_CONFIG_FILE` or `~/.aws/config`). The profile is `profile`, else `AWS_PROFILE`,
/// else `AWS_DEFAULT_PROFILE`, else `default`. Only the config file is read, never the
/// credentials file. `env` is the environment boto would see.
pub fn session_region(
    explicit: Option<&str>,
    profile: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    let nonempty = |v: Option<&String>| v.filter(|s| !s.is_empty()).cloned();
    if let Some(r) = explicit.filter(|r| !r.is_empty()) {
        return Some(r.to_string());
    }
    if let Some(r) = nonempty(env.get("AWS_DEFAULT_REGION")) {
        return Some(r);
    }
    let profile = profile
        .map(str::to_string)
        .or_else(|| nonempty(env.get("AWS_PROFILE")))
        .or_else(|| nonempty(env.get("AWS_DEFAULT_PROFILE")))
        .unwrap_or_else(|| "default".into());
    let path = match nonempty(env.get("AWS_CONFIG_FILE")) {
        Some(p) => match p.strip_prefix("~/") {
            Some(rest) => Path::new(env.get("HOME")?).join(rest),
            None => p.into(),
        },
        None => Path::new(env.get("HOME")?).join(".aws/config"),
    };
    let text = std::fs::read_to_string(path).ok()?;
    config_region(&text, &profile)
}

/// `region` of `profile` in an AWS config file (botocore's section naming: `[default]` or
/// `[profile name]`; keys are case-insensitive; indented lines are sub-settings).
fn config_region(text: &str, profile: &str) -> Option<String> {
    let wanted = |section: &str| {
        let s = section.split_whitespace().collect::<Vec<_>>();
        match s.as_slice() {
            ["profile", name] => *name == profile,
            [name] => *name == "default" && profile == "default",
            _ => false,
        }
    };
    let mut inside = false;
    let mut found = None;
    for line in text.lines() {
        if line.starts_with([' ', '\t']) {
            continue;
        }
        let l = line.trim();
        if l.is_empty() || l.starts_with(['#', ';']) {
            continue;
        }
        if let Some(sec) = l.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
            inside = wanted(sec.trim());
        } else if inside {
            if let Some((k, v)) = l.split_once('=') {
                if k.trim().eq_ignore_ascii_case("region") {
                    found = Some(v.trim().to_string()).filter(|v| !v.is_empty());
                }
            }
        }
    }
    found
}

const DEFAULT_REGION: &str = "us-east-1";
const DEFAULT_KEY: &str = "defaultkey";
const DEFAULT_SECRET: &str = "defaultsecret";

/// `EnvironmentVariables`. `Debug` prints the keys of `variables`, `shell_env` and
/// `overrides` only, and masks the credentials (r24 F05).
#[derive(Clone, Default)]
pub struct EnvironmentVariables {
    pub name: String,
    pub memory: Option<i64>,
    pub timeout: Option<i64>,
    pub handler: Option<String>,
    pub logging_config: Map<String, Value>,
    /// Template `Environment.Variables` (resolved; intrinsics left over become "").
    pub variables: Map<String, Value>,
    pub shell_env: BTreeMap<String, String>,
    pub overrides: Map<String, Value>,
    pub aws_creds: AwsCreds,
    /// `CapacityProviderConfig.ExecutionEnvironmentMaxConcurrency` (default 4) when set.
    pub max_concurrency: Option<i64>,
    pub is_debugging: bool,
}

impl std::fmt::Debug for EnvironmentVariables {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnvironmentVariables")
            .field("name", &self.name)
            .field("memory", &self.memory)
            .field("timeout", &self.timeout)
            .field("handler", &self.handler)
            .field("logging_config", &self.logging_config)
            .field("variables", &keys(self.variables.keys()))
            .field("shell_env", &keys(self.shell_env.keys()))
            .field("overrides", &keys(self.overrides.keys()))
            .field("aws_creds", &self.aws_creds)
            .field("max_concurrency", &self.max_concurrency)
            .field("is_debugging", &self.is_debugging)
            .finish()
    }
}

/// `str()` of a Python value as the Lambda runtime expects (`_stringify_value`).
pub fn stringify(value: &Value) -> String {
    match value {
        Value::Null | Value::Array(_) | Value::Object(_) => String::new(),
        Value::Bool(true) => "true".into(),
        Value::Bool(false) => "false".into(),
        Value::String(s) => s.clone(),
        Value::Number(n) => sam_template::pyjson::number_repr(n),
    }
}

impl EnvironmentVariables {
    /// `resolve()`: AWS_* first, then template variables with shell < override priority.
    pub fn resolve(&self) -> BTreeMap<String, String> {
        let mut out = self.aws_variables();
        for (name, value) in &self.variables {
            let mut v = value.clone();
            if let Some(s) = self.shell_env.get(name) {
                v = Value::String(s.clone());
            }
            if let Some(o) = self.overrides.get(name) {
                v = o.clone();
            }
            out.insert(name.clone(), stringify(&v));
        }
        out
    }

    fn aws_variables(&self) -> BTreeMap<String, String> {
        let py = |o: Option<i64>| o.map_or("None".to_string(), |v| v.to_string());
        let region = self.aws_creds.region.as_deref().unwrap_or(DEFAULT_REGION);
        let mut r: BTreeMap<String, String> = [
            ("AWS_SAM_LOCAL", "true".to_string()),
            ("AWS_LAMBDA_FUNCTION_MEMORY_SIZE", py(self.memory)),
            ("AWS_LAMBDA_FUNCTION_TIMEOUT", py(self.timeout)),
            (
                "AWS_LAMBDA_FUNCTION_HANDLER",
                self.handler.clone().unwrap_or_default(),
            ),
            ("AWS_LAMBDA_FUNCTION_NAME", self.name.clone()),
            ("AWS_LAMBDA_FUNCTION_VERSION", "$LATEST".into()),
            (
                "AWS_LAMBDA_LOG_GROUP_NAME",
                format!("aws/lambda/{}", self.name),
            ),
            ("AWS_LAMBDA_LOG_STREAM_NAME", "$LATEST".into()),
            ("AWS_REGION", region.into()),
            ("AWS_DEFAULT_REGION", region.into()),
            (
                "AWS_ACCESS_KEY_ID",
                self.aws_creds.key.as_deref().unwrap_or(DEFAULT_KEY).into(),
            ),
            (
                "AWS_SECRET_ACCESS_KEY",
                self.aws_creds
                    .secret
                    .as_deref()
                    .unwrap_or(DEFAULT_SECRET)
                    .into(),
            ),
            ("AWS_ACCOUNT_ID", "123456789012".into()),
            ("AWS_LAMBDA_INITIALIZATION_TYPE", "on-demand".into()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        if let Some(t) = self
            .aws_creds
            .session_token
            .as_ref()
            .filter(|t| !t.is_empty())
        {
            r.insert("AWS_SESSION_TOKEN".into(), t.clone());
        }
        if let (Some(c), false) = (self.max_concurrency, self.is_debugging) {
            r.insert("AWS_LAMBDA_MAX_CONCURRENCY".into(), c.to_string());
        }
        if let Some(Value::String(g)) = self.logging_config.get("LogGroup") {
            if !g.is_empty() {
                r.insert("AWS_LAMBDA_LOG_GROUP_NAME".into(), g.clone());
            }
        }
        if let Some(Value::String(f)) = self.logging_config.get("LogFormat") {
            if !f.is_empty() {
                r.insert("AWS_LAMBDA_LOG_FORMAT".into(), f.clone());
                if f == "JSON" {
                    let lvl = match self.logging_config.get("ApplicationLogLevel") {
                        Some(v) => stringify(v),
                        None => "INFO".into(),
                    };
                    r.insert("AWS_LAMBDA_LOG_LEVEL".into(), lvl);
                }
            }
        }
        r
    }
}

/// `_make_env_vars`: pick the override block for this function out of an `--env-vars` value.
/// Global `Parameters` first, then the first non-empty of logical id, function id, function
/// name and full path.
pub fn make_env_vars(
    function: &Function,
    env_vars_file: Option<&Map<String, Value>>,
    shell_env: BTreeMap<String, String>,
    aws_creds: AwsCreds,
    is_debugging: bool,
) -> Result<EnvironmentVariables, LocalError> {
    let mut overrides = Map::new();
    if let Some(file) = env_vars_file {
        for v in file.values() {
            if !v.is_object() {
                return Err(LocalError::User(format!(
                    "Environment variables {} in incorrect format",
                    crate::py_repr(v)
                )));
            }
        }
        if let Some(Value::Object(p)) = file.get("Parameters") {
            overrides.extend(p.clone());
        }
        let pick = [
            &function.name,
            &function.function_id,
            &function.functionname,
            &function.full_path(),
        ]
        .into_iter()
        .filter_map(|k| file.get(k.as_str()))
        .find_map(|v| v.as_object().filter(|m| !m.is_empty()));
        if let Some(m) = pick {
            overrides.extend(m.clone());
        }
    }
    let variables = match &function.environment {
        Some(Value::Object(env)) => match env.get("Variables") {
            Some(Value::Object(v)) => v.clone(),
            _ => Map::new(),
        },
        _ => Map::new(),
    };
    let logging_config = match &function.logging_config {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    let max_concurrency = match &function.capacity_provider_config {
        Some(Value::Object(m)) => Some(
            m.get("ExecutionEnvironmentMaxConcurrency")
                .and_then(Value::as_i64)
                .unwrap_or(4),
        ),
        _ => None,
    };
    Ok(EnvironmentVariables {
        name: function.name.clone(),
        memory: function.memory,
        timeout: function.timeout,
        handler: function.handler.clone(),
        logging_config,
        variables,
        shell_env,
        overrides,
        aws_creds,
        max_concurrency,
        is_debugging,
    })
}

/// Read an `--env-vars` file: JSON, else `.env` lines wrapped as `{"Parameters": {...}}`.
pub fn read_env_vars_file(path: &Path) -> Result<Map<String, Value>, LocalError> {
    let err = |m: String| {
        LocalError::User(format!(
            "Could not read environment variables overrides from file {}: {m}",
            path.display()
        ))
    };
    let text = std::fs::read_to_string(path).map_err(|e| err(e.to_string()))?;
    if let Ok(v) = serde_json::from_str::<Value>(&text) {
        return match v {
            Value::Object(m) => Ok(m),
            _ => Err(err("file is not in valid JSON or .env format".into())),
        };
    }
    let env = parse_dotenv(&text);
    if env.is_empty() {
        return Err(err("file is not in valid JSON or .env format".into()));
    }
    let mut out = Map::new();
    out.insert("Parameters".into(), Value::Object(env));
    Ok(out)
}

/// shortcut: the common subset of python-dotenv (`KEY=VALUE`, `export`, `#` comments,
/// single/double quotes, `\n` escapes in double quotes); no `${VAR}` expansion or multi-line
/// values yet. Upgrade if a user template relies on them.
pub fn parse_dotenv(text: &str) -> Map<String, Value> {
    let mut out = Map::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        if k.is_empty() {
            continue;
        }
        let v = v.trim();
        let value = if let Some(inner) = v.strip_prefix('"').and_then(|s| s.rsplit_once('"')) {
            inner.0.replace("\\n", "\n").replace("\\\"", "\"")
        } else if let Some(inner) = v.strip_prefix('\'').and_then(|s| s.rsplit_once('\'')) {
            inner.0.to_string()
        } else {
            match v.find(" #") {
                Some(i) => v[..i].trim_end().to_string(),
                None => v.to_string(),
            }
        };
        out.insert(k.to_string(), Value::String(value));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// r24 F05: `Debug` of the credential and environment structs never prints a value.
    #[test]
    fn debug_masks_credentials_and_env_values() {
        let creds = AwsCreds {
            region: Some("us-east-1".into()),
            key: Some("ASIAFAKEFAKEFAKE0000".into()),
            secret: Some("fake-secret-value".into()),
            session_token: Some("fake-token-value".into()),
        };
        assert_eq!(
            format!("{creds:?}"),
            r#"AwsCreds { region: Some("us-east-1"), key: Some("*****"), secret: Some("*****"), session_token: Some("*****") }"#
        );
        assert_eq!(
            format!("{:?}", AwsCreds::default()),
            "AwsCreds { region: None, key: None, secret: None, session_token: None }"
        );
        let mut ev = EnvironmentVariables {
            name: "Fn".into(),
            aws_creds: creds,
            ..Default::default()
        };
        ev.variables
            .insert("DB_PASSWORD".into(), json!("fake-db-value"));
        ev.shell_env
            .insert("API_TOKEN".into(), "fake-shell-value".into());
        ev.overrides
            .insert("STAGE".into(), json!("fake-override-value"));
        let out = format!("{ev:?}");
        for v in ["fake-", "ASIAFAKE"] {
            assert!(!out.contains(v), "{v} leaked: {out}");
        }
        for k in [
            r#"["DB_PASSWORD"]"#,
            r#"["API_TOKEN"]"#,
            r#"["STAGE"]"#,
            "name: \"Fn\"",
        ] {
            assert!(out.contains(k), "{k} missing: {out}");
        }
    }

    fn base() -> EnvironmentVariables {
        EnvironmentVariables {
            name: "func".into(),
            memory: Some(1024),
            timeout: Some(123),
            handler: Some("handler".into()),
            ..Default::default()
        }
    }

    // tests/unit/local/lambdafn/test_env_vars.py::TestEnvironmentVariables_resolve
    #[test]
    fn resolve_with_defaults_and_priority() {
        let mut e = base();
        e.variables = json!({"a": 1, "b": true, "c": false, "d": [1], "e": {"Ref": "x"},
                              "f": null, "g": "str", "h": 1.5, "shell": "x", "ovr": "y"})
        .as_object()
        .unwrap()
        .clone();
        e.shell_env.insert("shell".into(), "from-shell".into());
        e.shell_env.insert("unused".into(), "z".into());
        e.overrides = json!({"ovr": "from-override", "notdeclared": "q"})
            .as_object()
            .unwrap()
            .clone();
        let r = e.resolve();
        assert_eq!(r["a"], "1");
        assert_eq!(r["b"], "true");
        assert_eq!(r["c"], "false");
        assert_eq!(r["d"], "");
        assert_eq!(r["e"], "");
        assert_eq!(r["f"], "");
        assert_eq!(r["g"], "str");
        assert_eq!(r["h"], "1.5");
        assert_eq!(r["shell"], "from-shell");
        assert_eq!(r["ovr"], "from-override");
        assert!(!r.contains_key("notdeclared"));
        assert!(!r.contains_key("unused"));
        assert_eq!(r["AWS_SAM_LOCAL"], "true");
        assert_eq!(r["AWS_LAMBDA_FUNCTION_MEMORY_SIZE"], "1024");
        assert_eq!(r["AWS_LAMBDA_FUNCTION_TIMEOUT"], "123");
        assert_eq!(r["AWS_LAMBDA_LOG_GROUP_NAME"], "aws/lambda/func");
        assert_eq!(r["AWS_REGION"], "us-east-1");
        assert_eq!(r["AWS_ACCESS_KEY_ID"], "defaultkey");
        assert_eq!(r["AWS_SECRET_ACCESS_KEY"], "defaultsecret");
        assert!(!r.contains_key("AWS_SESSION_TOKEN"));
    }

    #[test]
    fn creds_and_logging() {
        let mut e = base();
        e.aws_creds = AwsCreds {
            region: Some("eu-west-1".into()),
            key: Some("k".into()),
            secret: Some("s".into()),
            session_token: Some("t".into()),
        };
        e.logging_config = json!({"LogFormat": "JSON", "LogGroup": "g"})
            .as_object()
            .unwrap()
            .clone();
        e.max_concurrency = Some(4);
        let r = e.resolve();
        assert_eq!(r["AWS_DEFAULT_REGION"], "eu-west-1");
        assert_eq!(r["AWS_SESSION_TOKEN"], "t");
        assert_eq!(r["AWS_LAMBDA_LOG_FORMAT"], "JSON");
        assert_eq!(r["AWS_LAMBDA_LOG_LEVEL"], "INFO");
        assert_eq!(r["AWS_LAMBDA_LOG_GROUP_NAME"], "g");
        assert_eq!(r["AWS_LAMBDA_MAX_CONCURRENCY"], "4");
        e.is_debugging = true;
        assert!(!e.resolve().contains_key("AWS_LAMBDA_MAX_CONCURRENCY"));
    }

    #[test]
    fn dotenv() {
        let m =
            parse_dotenv("# c\nA=1\nexport B=\"two\\nlines\"\nC='x y' \nD=v # trailing\n\nbad\n");
        assert_eq!(m["A"], "1");
        assert_eq!(m["B"], "two\nlines");
        assert_eq!(m["C"], "x y");
        assert_eq!(m["D"], "v");
        assert_eq!(m.len(), 4);
    }

    #[test]
    fn session_region_follows_boto_precedence() {
        let d = tempfile::tempdir().unwrap();
        let cfg = d.path().join("config");
        std::fs::write(
            &cfg,
            "[default]\nregion = us-west-2\n[profile dev]\ns3 =\n  region = nope\nREGION=eu-west-3\n[dev]\nregion = wrong\n",
        )
        .unwrap();
        let env = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .chain([("AWS_CONFIG_FILE".into(), cfg.display().to_string())])
                .collect()
        };
        let r =
            |explicit, profile, e: &BTreeMap<String, String>| session_region(explicit, profile, e);
        assert_eq!(r(None, None, &env(&[])).as_deref(), Some("us-west-2"));
        assert_eq!(
            r(None, Some("dev"), &env(&[])).as_deref(),
            Some("eu-west-3")
        );
        assert_eq!(
            r(None, None, &env(&[("AWS_PROFILE", "dev")])).as_deref(),
            Some("eu-west-3")
        );
        assert_eq!(
            r(
                None,
                Some("dev"),
                &env(&[("AWS_DEFAULT_REGION", "sa-east-1")])
            )
            .as_deref(),
            Some("sa-east-1")
        );
        assert_eq!(
            r(
                Some("ap-south-1"),
                Some("dev"),
                &env(&[("AWS_DEFAULT_REGION", "x")])
            )
            .as_deref(),
            Some("ap-south-1")
        );
        assert_eq!(r(None, Some("missing"), &env(&[])), None);
        assert_eq!(session_region(None, None, &BTreeMap::new()), None);
    }
}
