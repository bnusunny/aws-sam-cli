//! Library side of `sam publish`: a port of the vendored `samcli.vendor.serverlessrepo`
//! (`publish.publish_application`, `parser`, `application_metadata`) over the AWS
//! Serverless Application Repository SDK client.
//!
//! [`publish_application`] creates the application; on `ConflictException` it updates
//! the existing one (its id parsed from the conflict message) and, when a semantic version
//! is given, creates that version. The template sent is the input with the
//! `AWS::ServerlessRepo::Application` metadata stripped, dumped with
//! [`sam_template::pyyaml::dump`] (upstream `yaml_dump`).

use aws_sdk_serverlessapplicationrepository as sar;
use sar::error::ProvideErrorMetadata;
use serde_json::{Map, Value};

pub const METADATA: &str = "Metadata";
pub const SERVERLESS_REPO_APPLICATION: &str = "AWS::ServerlessRepo::Application";
pub const CREATE_APPLICATION: &str = "CREATE_APPLICATION";
pub const UPDATE_APPLICATION: &str = "UPDATE_APPLICATION";
pub const CREATE_APPLICATION_VERSION: &str = "CREATE_APPLICATION_VERSION";

/// `serverlessrepo.exceptions`: the publish failures the command distinguishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishError {
    /// `InvalidS3UriError` (the template is not packaged).
    InvalidS3Uri(String),
    /// Any other `ServerlessRepoError` (metadata missing/invalid, client errors, duplicate
    /// version), with its message.
    Repo(String),
    /// botocore's `ParamValidationError` (a metadata value that is not a string, no
    /// application id in a conflict message): not a `ServerlessRepoError`, so the command's
    /// `command_exception_handler` turns it into `SDKError(str(ex))`.
    ParamValidation(String),
}

impl std::fmt::Display for PublishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PublishError::InvalidS3Uri(m)
            | PublishError::Repo(m)
            | PublishError::ParamValidation(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for PublishError {}

/// What `publish_application` returns.
#[derive(Debug, Clone, PartialEq)]
pub struct PublishOutput {
    pub application_id: String,
    pub actions: Vec<&'static str>,
    /// The changed metadata, in template order.
    pub details: Map<String, Value>,
}

/// Python truthiness of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `ApplicationMetadata`.
#[derive(Debug, Clone)]
pub struct ApplicationMetadata {
    pub template_dict: Map<String, Value>,
}

impl ApplicationMetadata {
    fn get(&self, key: &str) -> Option<&Value> {
        self.template_dict.get(key).filter(|v| truthy(v))
    }

    /// A string property. Callers run [`validate_params`] first, so a non-string value never
    /// reaches a request (botocore refuses it); the JSON-text fallback is not sent.
    fn s(&self, key: &str) -> Option<String> {
        self.get(key).map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
    }

    fn labels(&self) -> Option<Vec<String>> {
        self.get("Labels").map(|v| {
            v.as_array()
                .into_iter()
                .flatten()
                .map(|x| {
                    x.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| x.to_string())
                })
                .collect()
        })
    }

    pub fn semantic_version(&self) -> Option<String> {
        self.s("SemanticVersion")
    }

    /// `validate(required_props)` with the attribute names upstream reports.
    fn validate(&self, required: &[(&str, &str)]) -> Result<(), PublishError> {
        let mut missing: Vec<&str> = required
            .iter()
            .filter(|(_, key)| self.get(key).is_none())
            .map(|(attr, _)| *attr)
            .collect();
        missing.sort_unstable();
        let invalid = |m: &str| PublishError::Repo(format!("Invalid application metadata: '{m}'"));
        if !missing.is_empty() {
            return Err(invalid(&format!(
                "{} properties not provided",
                missing.join(", ")
            )));
        }
        if self.get("LicenseBody").is_some() && self.get("LicenseUrl").is_some() {
            return Err(invalid("provide either LicenseBody or LicenseUrl"));
        }
        if self.get("ReadmeBody").is_some() && self.get("ReadmeUrl").is_some() {
            return Err(invalid("provide either ReadmeBody or ReadmeUrl"));
        }
        Ok(())
    }
}

/// `parser.get_app_metadata`.
pub fn get_app_metadata(template: &Value) -> Result<ApplicationMetadata, PublishError> {
    match template
        .get(METADATA)
        .and_then(|m| m.get(SERVERLESS_REPO_APPLICATION))
    {
        Some(Value::Object(m)) => Ok(ApplicationMetadata {
            template_dict: m.clone(),
        }),
        Some(_) => Ok(ApplicationMetadata {
            template_dict: Map::new(),
        }),
        None => Err(PublishError::Repo(format!(
            "Application metadata not found in the SAM template: 'missing {SERVERLESS_REPO_APPLICATION} section in template Metadata'"
        ))),
    }
}

/// `parser.strip_app_metadata`: drops the SAR metadata (the whole `Metadata` section when
/// it is the only key there).
pub fn strip_app_metadata(template: &Value) -> Value {
    let mut out = template.clone();
    let Some(root) = out.as_object_mut() else {
        return out;
    };
    let only = match root.get(METADATA).and_then(Value::as_object) {
        Some(m) if m.contains_key(SERVERLESS_REPO_APPLICATION) => {
            m.keys().all(|k| k == SERVERLESS_REPO_APPLICATION)
        }
        _ => return out,
    };
    if only {
        root.shift_remove(METADATA);
    } else if let Some(m) = root.get_mut(METADATA).and_then(Value::as_object_mut) {
        m.shift_remove(SERVERLESS_REPO_APPLICATION);
    }
    out
}

/// `parser.parse_application_id` (`arn:[\w\-]+:serverlessrepo:[\w\-]+:[0-9]+:applications\/[\S]+`).
pub fn parse_application_id(text: &str) -> Option<String> {
    regex::Regex::new(r"arn:[\w\-]+:serverlessrepo:[\w\-]+:[0-9]+:applications/\S+")
        .expect("static regex")
        .find(text)
        .map(|m| m.as_str().to_owned())
}

/// `--semantic-version` overriding the template metadata (only when the section exists).
pub fn override_semantic_version(template: &mut Value, version: &str) {
    if let Some(Value::Object(m)) = template
        .get_mut(METADATA)
        .and_then(|m| m.get_mut(SERVERLESS_REPO_APPLICATION))
    {
        m.insert("SemanticVersion".into(), Value::String(version.into()));
    }
}

/// The SAR client for a loaded config (`boto3.client("serverlessrepo")`).
pub fn client(cfg: &aws_config::SdkConfig) -> sar::Client {
    sar::Client::new(cfg)
}

/// A botocore `ClientError` (code, message).
struct ClientError {
    code: String,
    message: String,
}

fn client_error<E: ProvideErrorMetadata + std::fmt::Debug>(e: &E) -> ClientError {
    ClientError {
        code: e.code().unwrap_or("").to_owned(),
        message: e
            .message()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{e:?}")),
    }
}

/// `_wrap_client_error`.
fn wrap(e: ClientError) -> PublishError {
    if e.code == "BadRequestException" {
        if e.message
            .contains("Failed to copy S3 object. Access denied:")
        {
            let re = regex::Regex::new(r"bucket=(.+?), key=(.+?)$").expect("static regex");
            if let Some(c) = re.captures(&e.message) {
                return PublishError::Repo(format!(
                    "The AWS Serverless Application Repository does not have read access to bucket '{}', key '{}'. Please update your Amazon S3 bucket policy to grant the service read permissions to the application artifacts you have uploaded to your S3 bucket. See https://docs.aws.amazon.com/serverlessrepo/latest/devguide/serverless-app-publishing-applications.html for more details.",
                    &c[1], &c[2]
                ));
            }
        }
        if e.message.contains("Invalid S3 URI") {
            return PublishError::InvalidS3Uri(e.message);
        }
    }
    PublishError::Repo(e.message)
}

/// One request parameter for [`validate_params`]: its name and value (`None`: left out).
type Param<'a> = (&'a str, Option<&'a Value>);

/// botocore's `ParamValidator` for a request of string members (`Labels`: a list of
/// strings): the missing required members, then the members whose type is wrong, as
/// `ParamValidationError` words them.
fn validate_params(params: &[Param<'_>], required: &[&str]) -> Result<(), PublishError> {
    let mut errors: Vec<String> = Vec::new();
    for r in required {
        if !params.iter().any(|(k, v)| k == r && v.is_some()) {
            errors.push(format!("Missing required parameter in input: \"{r}\""));
        }
    }
    let invalid = |name: &str, v: &Value, valid: &str| {
        format!(
            "Invalid type for parameter {name}, value: {}, type: <class '{}'>, valid types: {valid}",
            py_str(v),
            py_type(v)
        )
    };
    for (k, v) in params {
        let Some(v) = v else { continue };
        if *k == "Labels" {
            match v.as_array() {
                Some(items) => {
                    for (i, x) in items.iter().enumerate() {
                        if !x.is_string() {
                            errors.push(invalid(&format!("Labels[{i}]"), x, "<class 'str'>"));
                        }
                    }
                }
                None => errors.push(invalid(k, v, "<class 'list'>, <class 'tuple'>")),
            }
        } else if !v.is_string() {
            errors.push(invalid(k, v, "<class 'str'>"));
        }
    }
    if errors.is_empty() {
        return Ok(());
    }
    Err(PublishError::ParamValidation(format!(
        "Parameter validation failed:\n{}",
        errors.join("\n")
    )))
}

/// Python `type(v)` (inside `<class '...'>`) of a loaded template value.
fn py_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        // The template loader's mappings are `OrderedDict`s.
        Value::Object(_) => "collections.OrderedDict",
    }
}

/// Python `str(v)` (containers show their items' `repr`; Python 3.12's `OrderedDict`
/// form).
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => sam_template::pyjson::number_repr(n),
        Value::String(s) => {
            let q = if s.contains('\'') && !s.contains('"') {
                '"'
            } else {
                '\''
            };
            let mut out = String::from(q);
            for c in s.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c == q => {
                        out.push('\\');
                        out.push(c);
                    }
                    c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                        out.push_str(&format!("\\x{:02x}", c as u32))
                    }
                    c => out.push(c),
                }
            }
            out.push(q);
            out
        }
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(o) => format!(
            "OrderedDict({{{}}})",
            o.iter()
                .map(|(k, v)| format!("{}: {}", py_repr(&Value::String(k.clone())), py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// `publish_application(template, sar_client, fail_on_same_version)`.
pub async fn publish_application(
    client: &sar::Client,
    template: &Value,
    fail_on_same_version: bool,
    console: &sam_common::console::Console,
) -> Result<PublishOutput, PublishError> {
    let app = get_app_metadata(template)?;
    let stripped = sam_template::pyyaml::dump(&strip_app_metadata(template));

    app.validate(&[
        ("author", "Author"),
        ("description", "Description"),
        ("name", "Name"),
    ])?;
    // `_create_application_request` (falsy values dropped), validated by botocore.
    let create_keys = [
        "Author",
        "Description",
        "HomePageUrl",
        "Labels",
        "LicenseBody",
        "LicenseUrl",
        "Name",
        "ReadmeBody",
        "ReadmeUrl",
        "SemanticVersion",
        "SourceCodeUrl",
        "SpdxLicenseId",
    ];
    let create: Vec<Param<'_>> = create_keys.iter().map(|k| (*k, app.get(k))).collect();
    validate_params(&create, &["Author", "Description", "Name"])?;
    let created = client
        .create_application()
        .set_author(app.s("Author"))
        .set_description(app.s("Description"))
        .set_home_page_url(app.s("HomePageUrl"))
        .set_labels(app.labels())
        .set_license_body(app.s("LicenseBody"))
        .set_license_url(app.s("LicenseUrl"))
        .set_name(app.s("Name"))
        .set_readme_body(app.s("ReadmeBody"))
        .set_readme_url(app.s("ReadmeUrl"))
        .set_semantic_version(app.s("SemanticVersion"))
        .set_source_code_url(app.s("SourceCodeUrl"))
        .set_spdx_license_id(app.s("SpdxLicenseId"))
        .template_body(&stripped)
        .send()
        .await;
    let (application_id, actions) = match created {
        Ok(r) => (
            r.application_id().unwrap_or_default().to_owned(),
            vec![CREATE_APPLICATION],
        ),
        Err(e) => {
            let e = client_error(&e);
            if e.code != "ConflictException" {
                return Err(wrap(e));
            }
            let application_id = parse_application_id(&e.message);
            let id_value = application_id.clone().map(Value::String);
            if fail_on_same_version {
                let Some(version) = app.semantic_version() else {
                    return Err(PublishError::Repo(
                        "--fail-on-same-version is set, but no semantic version is specified.\nPlease provide a semantic version in either the template metadata or with the --semantic-version option."
                            .into(),
                    ));
                };
                // `get_application(ApplicationId=application_id, ...)`: `None` is sent.
                validate_params(
                    &[
                        (
                            "ApplicationId",
                            Some(id_value.as_ref().unwrap_or(&Value::Null)),
                        ),
                        ("SemanticVersion", app.get("SemanticVersion")),
                    ],
                    &["ApplicationId"],
                )?;
                let application_id = application_id.as_deref().unwrap_or_default();
                let got = client
                    .get_application()
                    .application_id(application_id)
                    .semantic_version(&version)
                    .send()
                    .await;
                match got {
                    Ok(_) => {
                        return Err(PublishError::Repo(format!(
                            "Cannot publish version {version} for application {application_id} because it already exists"
                        )))
                    }
                    Err(e) => {
                        let e = client_error(&e);
                        if e.code != "NotFoundException" {
                            return Err(wrap(e));
                        }
                    }
                }
            }
            // `_update_application_request` (falsy values, a missing id too, dropped).
            let update_keys = [
                "Author",
                "Description",
                "HomePageUrl",
                "Labels",
                "ReadmeBody",
                "ReadmeUrl",
            ];
            let mut update: Vec<Param<'_>> = vec![("ApplicationId", id_value.as_ref())];
            update.extend(update_keys.iter().map(|k| (*k, app.get(k))));
            validate_params(&update, &["ApplicationId"])?;
            let application_id = application_id.unwrap_or_default();
            client
                .update_application()
                .application_id(&application_id)
                .set_author(app.s("Author"))
                .set_description(app.s("Description"))
                .set_home_page_url(app.s("HomePageUrl"))
                .set_labels(app.labels())
                .set_readme_body(app.s("ReadmeBody"))
                .set_readme_url(app.s("ReadmeUrl"))
                .send()
                .await
                .map_err(|e| wrap(client_error(&e)))?;
            let mut actions = vec![UPDATE_APPLICATION];
            if let Some(version) = app.semantic_version() {
                app.validate(&[("semantic_version", "SemanticVersion")])?;
                validate_params(
                    &[
                        ("ApplicationId", id_value.as_ref()),
                        ("SemanticVersion", app.get("SemanticVersion")),
                        ("SourceCodeUrl", app.get("SourceCodeUrl")),
                    ],
                    &["ApplicationId", "SemanticVersion"],
                )?;
                let r = client
                    .create_application_version()
                    .application_id(&application_id)
                    .semantic_version(&version)
                    .set_source_code_url(app.s("SourceCodeUrl"))
                    .template_body(&stripped)
                    .send()
                    .await;
                match r {
                    Ok(_) => actions.push(CREATE_APPLICATION_VERSION),
                    Err(e) => {
                        let e = client_error(&e);
                        if e.code != "ConflictException" {
                            return Err(wrap(e));
                        }
                        console.info(
                            "WARNING: Publishing with semantic version that already exists. This may cause issues deploying.",
                        );
                    }
                }
            }
            (application_id, actions)
        }
    };
    let details = publish_details(&actions, &app.template_dict);
    Ok(PublishOutput {
        application_id,
        actions,
        details,
    })
}

/// `_get_publish_details`.
fn publish_details(actions: &[&str], meta: &Map<String, Value>) -> Map<String, Value> {
    let keep = |k: &str| -> bool {
        if actions == [CREATE_APPLICATION] {
            return true;
        }
        let mut keys = vec![
            "Author",
            "Description",
            "HomePageUrl",
            "Labels",
            "ReadmeUrl",
            "ReadmeBody",
        ];
        if actions.contains(&CREATE_APPLICATION_VERSION) {
            keys.extend(["SemanticVersion", "SourceCodeUrl"]);
        }
        keys.contains(&k)
    };
    meta.iter()
        .filter(|(k, v)| keep(k) && truthy(v))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strips_metadata() {
        let t = json!({"A": 1, "Metadata": {"AWS::ServerlessRepo::Application": {}}, "B": 2});
        assert_eq!(strip_app_metadata(&t), json!({"A": 1, "B": 2}));
        let t = json!({"Metadata": {"AWS::ServerlessRepo::Application": {}, "X": 1}});
        assert_eq!(strip_app_metadata(&t), json!({"Metadata": {"X": 1}}));
    }

    #[test]
    fn parses_application_id() {
        assert_eq!(
            parse_application_id(
                "Application with id arn:aws:serverlessrepo:us-east-1:123456789012:applications/app already exists"
            )
            .as_deref(),
            Some("arn:aws:serverlessrepo:us-east-1:123456789012:applications/app")
        );
        assert_eq!(parse_application_id("nope"), None);
    }

    #[test]
    fn validates_required() {
        let m = ApplicationMetadata {
            template_dict: json!({"Name": "x"}).as_object().unwrap().clone(),
        };
        let e = m
            .validate(&[
                ("author", "Author"),
                ("description", "Description"),
                ("name", "Name"),
            ])
            .unwrap_err();
        assert_eq!(
            e.to_string(),
            "Invalid application metadata: 'author, description properties not provided'"
        );
    }
}
