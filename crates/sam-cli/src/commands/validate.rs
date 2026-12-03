//! `sam validate` (`samcli/commands/validate/validate.py`,
//! `samcli/lib/translate/sam_template_validator.py`).

use std::collections::BTreeMap;
use std::path::Path;

use sam_common::aws::sar::SarError;
use sam_common::aws::{AwsError, ManagedPolicyLoader, ServerlessRepo, StaticAwsContext};
use sam_template::yaml::{self, LoadMode};
use sam_translator::pyrepr::repr_str;
use sam_translator::{AllFeaturesOff, Cause, InvalidDocument, TransformContext, TransformError};
use serde_json::{Map, Value};

use super::{common, user, CmdError, CmdResult};
use crate::params::Invocation;

pub async fn run(inv: &Invocation) -> CmdResult {
    let template = common::template_file(inv, false);
    let shown = template.display().to_string();
    let text = read_sam_file(&template)?;

    if inv.flag("lint") {
        return lint(inv, &shown);
    }
    let doc = yaml::load_template(&text, LoadMode::Cli)
        .map_err(|e| user(format!("Failed to parse template: {e}")))?;
    let region = common::region(inv);
    let enabled = super::language_extensions_enabled(inv);
    match translate_for_validate(doc, region.as_deref(), enabled, &Map::new()) {
        Ok(_) => {
            println!(
                "{shown} is a valid SAM Template. This is according to basic SAM Validation, for additional validation, please run with \"--lint\" option"
            );
            Ok(())
        }
        Err(ValidateError::Invalid(d)) => {
            println!("Template provided at '{shown}' was invalid SAM Template.");
            Err(user(sam_cli_message(&d)))
        }
        Err(ValidateError::NoRegion) => Err(user(
            "AWS Region was not found. Please configure your region through a profile or --region option",
        )),
        Err(ValidateError::Other(m)) => Err(user(m)),
        Err(ValidateError::LanguageExtensions(m)) => {
            println!("Template provided at '{shown}' was invalid SAM Template.");
            Err(user(m))
        }
    }
}

/// `_read_sam_file`.
fn read_sam_file(template: &Path) -> CmdResult<String> {
    if !template.exists() {
        println!("SAM Template Not Found");
        return Err(user(format!(
            "Template at {} is not found",
            template.display()
        )));
    }
    Ok(std::fs::read_to_string(template)?)
}

pub enum ValidateError {
    Invalid(InvalidDocument),
    NoRegion,
    Other(String),
    /// `expand_language_extensions` raised `InvalidSamDocumentException` (its text).
    LanguageExtensions(String),
}

/// `SamTemplateValidator.get_translated_template_if_valid`: local code locations replaced
/// by a dummy S3 URI, then the transform with `parameter_values` (`sam validate` passes
/// none: it takes no `--parameter-overrides`; `sam list` passes its overrides). With
/// `language_extensions` the template is first expanded with the same parameter values and
/// the default pseudo parameters.
pub fn translate_for_validate(
    doc: Value,
    region: Option<&str>,
    language_extensions: bool,
    parameter_values: &Map<String, Value>,
) -> Result<Value, ValidateError> {
    let mut doc = cfn_language_extensions::sam_integration::expand_before_transform(
        doc,
        parameter_values,
        language_extensions,
    )
    .map_err(ValidateError::LanguageExtensions)?;
    replace_local_codeuri(&mut doc);
    replace_local_image(&mut doc);
    let Some(region) = region else {
        return Err(ValidateError::NoRegion);
    };
    let aws = StaticAwsContext::new(region);
    let ctx = TransformContext {
        aws: &aws,
        managed_policies: &NoManagedPolicies,
        sar: &NoSar,
        feature_toggle: &AllFeaturesOff,
        passthrough_metadata: false,
        non_string_keys: None,
    };
    match sam_translator::transform(doc, parameter_values, &ctx) {
        Ok(v) => Ok(v),
        Err(TransformError::InvalidDocument(d)) => Err(ValidateError::Invalid(d)),
        Err(e @ TransformError::NotImplemented(_)) => Err(ValidateError::Other(e.to_string())),
    }
}

/// shortcut: no IAM client yet, so managed policy names are not resolved to ARNs (upstream
/// calls IAM `ListPolicies` only when a template names a policy). Validation outcome is the
/// same: an unresolved name stays as given. Add an `aws-sdk-iam` loader with `sam build`'s
/// translated-template output if a caller ever needs the ARNs.
struct NoManagedPolicies;

impl ManagedPolicyLoader for NoManagedPolicies {
    fn load(&self) -> Result<BTreeMap<String, String>, AwsError> {
        Ok(BTreeMap::new())
    }
}

/// shortcut: no Serverless Application Repository client; `AWS::Serverless::Application`
/// with a SAR `ApplicationId` fails with this error instead of fetching the application.
struct NoSar;

impl ServerlessRepo for NoSar {
    fn get_application(&self, _: &Value, _: &Value) -> Result<Map<String, Value>, SarError> {
        Err(no_sar())
    }
    fn create_cloud_formation_template(
        &self,
        _: &Value,
        _: &Value,
    ) -> Result<Map<String, Value>, SarError> {
        Err(no_sar())
    }
    fn get_cloud_formation_template(
        &self,
        _: &Value,
        _: &Value,
    ) -> Result<Map<String, Value>, SarError> {
        Err(no_sar())
    }
}

fn no_sar() -> SarError {
    SarError::Client {
        code: "NotSupported".into(),
        message: "sam-rs does not call the Serverless Application Repository yet".into(),
    }
}

fn is_s3_uri(v: &Value) -> bool {
    v.as_str().is_some_and(|s| s.starts_with("s3://"))
}

/// `_update_to_s3_uri`: a missing key counts as `"."` (local).
fn update_to_s3_uri(key: &str, props: &mut Map<String, Value>) {
    match props.get(key) {
        Some(Value::Object(_)) => {}
        Some(v) if is_s3_uri(v) => {}
        _ => {
            props.insert(key.into(), Value::String("s3://bucket/value".into()));
        }
    }
}

fn package_type(props: Option<&Value>) -> &str {
    props
        .and_then(|p| p.get("PackageType"))
        .and_then(Value::as_str)
        .unwrap_or("Zip")
}

/// `_replace_local_codeuri`.
fn replace_local_codeuri(doc: &mut Value) {
    let all_zip = {
        let resources = doc.get("Resources").and_then(Value::as_object);
        let globals = doc.get("Globals").and_then(Value::as_object);
        resources
            .into_iter()
            .flatten()
            .filter(|(k, v)| !is_foreach_key(k) && v.is_object())
            .all(|(_, r)| package_type(r.get("Properties")) == "Zip")
            && globals
                .into_iter()
                .flatten()
                .all(|(_, g)| package_type(Some(g)) == "Zip")
    };
    if all_zip {
        if let Some(f) = doc
            .get_mut("Globals")
            .and_then(Value::as_object_mut)
            .and_then(|g| g.get_mut("Function"))
            .and_then(Value::as_object_mut)
        {
            update_to_s3_uri("CodeUri", f);
        }
    }
    let Some(resources) = doc.get_mut("Resources").and_then(Value::as_object_mut) else {
        return;
    };
    for (key, resource) in resources.iter_mut() {
        if is_foreach_key(key) {
            continue;
        }
        let Some(r) = resource.as_object_mut() else {
            continue;
        };
        let ty = r
            .get("Type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        // `resource.get("Properties", {})`: without Properties the edit is lost upstream too.
        let Some(props) = r.get_mut("Properties").and_then(Value::as_object_mut) else {
            continue;
        };
        match ty.as_str() {
            "AWS::Serverless::Function" if package_type_of(props) == "Zip" => {
                update_to_s3_uri("CodeUri", props)
            }
            "AWS::Serverless::LayerVersion" => update_to_s3_uri("ContentUri", props),
            "AWS::Serverless::Api"
            | "AWS::Serverless::HttpApi"
            | "AWS::Serverless::StateMachine"
                if props.contains_key("DefinitionUri") =>
            {
                update_to_s3_uri("DefinitionUri", props)
            }
            _ => {}
        }
    }
}

fn package_type_of(props: &Map<String, Value>) -> &str {
    props
        .get("PackageType")
        .and_then(Value::as_str)
        .unwrap_or("Zip")
}

/// `_replace_local_image`.
fn replace_local_image(doc: &mut Value) {
    let Some(resources) = doc.get_mut("Resources").and_then(Value::as_object_mut) else {
        return;
    };
    for (key, resource) in resources.iter_mut() {
        if is_foreach_key(key) {
            continue;
        }
        let Some(r) = resource.as_object_mut() else {
            continue;
        };
        let is_fn = r.get("Type").and_then(Value::as_str) == Some("AWS::Serverless::Function");
        let local = r
            .get("Metadata")
            .and_then(|m| m.get("Dockerfile"))
            .is_some_and(|d| !d.is_null() && d.as_str() != Some(""));
        let Some(props) = r.get_mut("Properties").and_then(Value::as_object_mut) else {
            continue;
        };
        if is_fn && package_type_of(props) == "Image" && local && !props.contains_key("ImageUri") {
            props.insert(
                "ImageUri".into(),
                Value::String("111111111111.dkr.ecr.region.amazonaws.com/repository".into()),
            );
        }
    }
}

/// `is_foreach_key`: `Fn::ForEach::<name>`.
fn is_foreach_key(k: &str) -> bool {
    k.starts_with("Fn::ForEach::")
}

/// The text `sam validate` raises: `str(InvalidDocumentException)` (the repr of its causes
/// list) followed by `" " + str(cause)` for each cause, as
/// `functools.reduce(lambda m, e: m + " " + str(e), e.causes, str(e))`.
pub fn sam_cli_message(d: &InvalidDocument) -> String {
    let causes = d.causes();
    let mut out = format!(
        "[{}]",
        causes.iter().map(cause_repr).collect::<Vec<_>>().join(", ")
    );
    for c in causes {
        out.push(' ');
        out.push_str(&cause_str(c));
    }
    out
}

/// Upstream exception class and constructor args recovered from a cause's message.
///
/// shortcut: the exception class is inferred from the message prefix. The
/// `InvalidResourceAttributeTypeException` repr (whose args include an enum) is rendered as
/// its message; fix by carrying the class and args on `Cause` if a template needs it.
enum Exc<'a> {
    /// `(class, args)`.
    Args(&'static str, Vec<&'a str>),
    /// `__str__`/`__repr__` return the message (`InvalidResourcePropertyTypeException`).
    Message(&'a str),
}

fn classify(c: &Cause) -> Exc<'_> {
    let m = c.message.as_str();
    if let Some(rest) = m.strip_prefix("Resource with id [") {
        if let Some((id, msg)) = rest.split_once("] is invalid. ") {
            let property = msg.starts_with("Property '")
                && msg.ends_with(".")
                && (msg.contains("' should be a ") || msg.starts_with("Type of property '"));
            if property {
                return Exc::Message(m);
            }
            return Exc::Args("InvalidResourceException", vec![id, msg]);
        }
    }
    if let Some(rest) = m.strip_prefix("Event with id [") {
        if let Some((id, msg)) = rest.split_once("] is invalid. ") {
            return Exc::Args("InvalidEventException", vec![id, msg]);
        }
    }
    if let Some(msg) = m.strip_prefix("Structure of the SAM template is invalid. ") {
        return Exc::Args("InvalidTemplateException", vec![msg]);
    }
    if let Some(msg) = m.strip_prefix("'Globals' section is invalid. ") {
        return Exc::Args("InvalidGlobalsSectionException", vec!["Globals", msg]);
    }
    // `DuplicateLogicalIdException(logical_id, duplicate_id, type)`: its args are the three
    // ids, so `str()` is the args tuple.
    if let Some(rest) = m.strip_prefix("Transforming resource with id [") {
        let parsed = rest
            .split_once("] attempts to create a new resource with id [")
            .and_then(|(id, rest)| {
                let (dup, rest) = rest.split_once("] and type \"")?;
                let (ty, _) = rest.split_once("\". A resource with that id already exists")?;
                Some(vec![id, dup, ty])
            });
        if let Some(args) = parsed {
            return Exc::Args("DuplicateLogicalIdException", args);
        }
    }
    Exc::Message(m)
}

fn args_repr(args: &[&str]) -> String {
    let parts: Vec<String> = args.iter().map(|a| repr_str(a)).collect();
    if parts.len() == 1 {
        format!("({},)", parts[0])
    } else {
        format!("({})", parts.join(", "))
    }
}

fn cause_repr(c: &Cause) -> String {
    match classify(c) {
        Exc::Args(class, args) => {
            let a: Vec<String> = args.iter().map(|a| repr_str(a)).collect();
            format!("{class}({})", a.join(", "))
        }
        Exc::Message(m) => m.to_owned(),
    }
}

/// `str(exception)`: the single arg, or the args tuple's repr.
fn cause_str(c: &Cause) -> String {
    match classify(c) {
        Exc::Args(_, args) if args.len() == 1 => args[0].to_owned(),
        Exc::Args(_, args) => args_repr(&args),
        Exc::Message(m) => m.to_owned(),
    }
}

/// `sam validate --lint`: upstream runs cfn-lint's Python API in-process. sam-rs shells out to
/// an installed `cfn-lint --format json` and prints the matches as upstream's
/// `click.secho(matches)`: the list repr of cfn-lint `Match`es,
/// `[[<id>: <shortdesc>] (<message>) matched <line>, ...]` (no filename: upstream lints the
/// template text).
///
/// shortcut: match order is the CLI's (sorted by location); the in-process API keeps rule
/// order. They agree for one match per template; port when a Rust linter exists.
fn lint(inv: &Invocation, shown: &str) -> CmdResult {
    let mut cmd = std::process::Command::new("cfn-lint");
    if let Some(r) = inv.str("region") {
        cmd.args(["--regions", r]);
    }
    cmd.args(["--format", "json"]);
    cmd.arg("--").arg(shown);
    let out = match cmd.output() {
        Ok(o) => o,
        Err(e) => {
            return Err(user(format!(
                "sam validate --lint needs the cfn-lint executable on PATH (sam-rs does not embed cfn-lint): {e}"
            )))
        }
    };
    if out.status.success() {
        println!("{shown} is a valid SAM Template");
        return Ok(());
    }
    match serde_json::from_slice::<Value>(&out.stdout) {
        Ok(Value::Array(matches)) => println!("{}", lint_matches_repr(&matches)),
        _ => {
            print!("{}", String::from_utf8_lossy(&out.stdout));
            eprint!("{}", String::from_utf8_lossy(&out.stderr));
        }
    }
    Err(CmdError::Sam(sam_common::Error::User(
        "Linting failed. At least one linting rule was matched to the provided template.".into(),
    )))
}

/// `str(list_of_matches)`: each element's `Match.__repr__`.
fn lint_matches_repr(matches: &[Value]) -> String {
    let items: Vec<String> = matches
        .iter()
        .map(|m| {
            let s = |v: &Value| v.as_str().unwrap_or_default().to_owned();
            format!(
                "[{}: {}] ({}) matched {}",
                s(&m["Rule"]["Id"]),
                s(&m["Rule"]["ShortDescription"]),
                s(&m["Message"]),
                m["Location"]["Start"]["LineNumber"]
            )
        })
        .collect();
    format!("[{}]", items.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `expand_before_transform` then the SAM transform, as `sam validate
    /// --language-extensions` runs them (moved from sam-translator with the function).
    fn langext_template() -> Value {
        json!({
            "Transform": ["AWS::LanguageExtensions", "AWS::Serverless-2016-10-31"],
            "Resources": {"Fn::ForEach::Fns": ["Name", ["Alpha", "Beta"], {
                "${Name}Function": {"Type": "AWS::Serverless::Function", "Properties": {
                    "Handler": "app.handler", "Runtime": "python3.12", "CodeUri": "s3://b/${Name}.zip",
                    "MemorySize": {"Fn::Length": [1, 2, 3]}
                }}
            }]}
        })
    }

    #[test]
    fn language_extensions_expand_then_transform() {
        let doc = cfn_language_extensions::sam_integration::expand_before_transform(
            langext_template(),
            &Map::new(),
            true,
        )
        .unwrap();
        let aws = sam_common::aws::StaticAwsContext::new("us-east-1");
        let policies = sam_common::aws::iam::FixtureManagedPolicies::for_partition("aws");
        let sar = sam_common::aws::sar::FixtureServerlessRepo::new();
        let ctx = sam_translator::TransformContext {
            aws: &aws,
            managed_policies: &policies,
            sar: &sar,
            feature_toggle: &sam_translator::AllFeaturesOff,
            passthrough_metadata: false,
            non_string_keys: None,
        };
        let out = sam_translator::transform(doc, &Map::new(), &ctx).unwrap();
        let f = &out["Resources"]["AlphaFunction"];
        assert_eq!(f["Type"], "AWS::Lambda::Function");
        assert_eq!(f["Properties"]["MemorySize"], 3);
        assert_eq!(f["Properties"]["Code"]["S3Key"], "Alpha.zip");
        assert!(out["Resources"].get("BetaFunctionRole").is_some());
    }

    #[test]
    fn invalid_resource_message_matches_sam_cli_repr() {
        let d = InvalidDocument::new(vec![Cause::invalid_resource(
            "F",
            "Event with id [E] is invalid. Property 'Method' is required.",
        )]);
        assert_eq!(
            sam_cli_message(&d),
            r#"[InvalidResourceException('F', "Event with id [E] is invalid. Property 'Method' is required.")] ('F', "Event with id [E] is invalid. Property 'Method' is required.")"#
        );
        let t = InvalidDocument::new(vec![Cause::invalid_template("x")]);
        assert_eq!(sam_cli_message(&t), "[InvalidTemplateException('x')] x");
    }

    #[test]
    fn local_code_uris_become_s3() {
        let mut doc = json!({"Globals": {"Function": {"CodeUri": "src"}},
            "Resources": {"F": {"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": "."}},
                "G": {"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": "s3://b/k"}},
                "L": {"Type": "AWS::Serverless::LayerVersion", "Properties": {}}}});
        replace_local_codeuri(&mut doc);
        assert_eq!(doc["Globals"]["Function"]["CodeUri"], "s3://bucket/value");
        assert_eq!(
            doc["Resources"]["F"]["Properties"]["CodeUri"],
            "s3://bucket/value"
        );
        assert_eq!(doc["Resources"]["G"]["Properties"]["CodeUri"], "s3://b/k");
        assert_eq!(
            doc["Resources"]["L"]["Properties"]["ContentUri"],
            "s3://bucket/value"
        );
    }
}
