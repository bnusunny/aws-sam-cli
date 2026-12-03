//! `samcli/lib/cfn_language_extensions/sam_integration.py`: the entry points SAM CLI
//! commands call before the SAM transform (`expand_language_extensions`), the
//! `--language-extensions` / `SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS` switch, and detection
//! of artifact properties that depend on a loop variable.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::api::create_default_pipeline;
use crate::error::{Error, Result};
use crate::models::{
    artifact_properties, DynamicArtifactProperty, OuterLoop, PseudoParameterValues, ResolutionMode,
    TemplateProcessingContext,
};
use crate::pyval::{py_str, split_commas, strip};
use crate::utils::{is_foreach_key, FOREACH_PREFIX, FOREACH_REQUIRED_ELEMENTS};

/// `AWS_LANGUAGE_EXTENSIONS_TRANSFORM`.
pub const AWS_LANGUAGE_EXTENSIONS_TRANSFORM: &str = "AWS::LanguageExtensions";
/// `ENABLE_ENV_VAR`.
pub const ENABLE_ENV_VAR: &str = "SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS";

/// `resolve_language_extensions_enabled`: the flag when given, else the env var
/// (`1`, `true`, `yes`, case-insensitive, surrounding whitespace ignored).
pub fn resolve_language_extensions_enabled(flag: Option<bool>) -> bool {
    flag.unwrap_or_else(|| env_enabled(std::env::var(ENABLE_ENV_VAR).ok().as_deref()))
}

/// The env-var half of [`resolve_language_extensions_enabled`], for a given value.
pub fn env_enabled(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(strip(v).to_lowercase().as_str(), "1" | "true" | "yes"))
}

/// `LanguageExtensionResult`.
#[derive(Debug, Clone, PartialEq)]
pub struct LanguageExtensionResult {
    pub expanded_template: Map<String, Value>,
    pub original_template: Map<String, Value>,
    pub dynamic_artifact_properties: Vec<DynamicArtifactProperty>,
    pub had_language_extensions: bool,
}

impl LanguageExtensionResult {
    fn unchanged(template: &Map<String, Value>) -> Self {
        LanguageExtensionResult {
            expanded_template: template.clone(),
            original_template: template.clone(),
            dynamic_artifact_properties: Vec::new(),
            had_language_extensions: false,
        }
    }
}

/// `check_using_language_extension`: `Transform` is, or lists, `AWS::LanguageExtensions`.
pub fn check_using_language_extension(template: &Map<String, Value>) -> bool {
    match template.get("Transform") {
        Some(Value::String(t)) => t == AWS_LANGUAGE_EXTENSIONS_TRANSFORM,
        Some(Value::Array(a)) => a
            .iter()
            .any(|t| t.as_str() == Some(AWS_LANGUAGE_EXTENSIONS_TRANSFORM)),
        _ => false,
    }
}

/// `_build_pseudo_parameters`: pseudo-parameter values taken from `parameter_values`
/// (`AWS::Region` etc.), `None` when none is set.
pub fn build_pseudo_parameters(
    parameter_values: &Map<String, Value>,
) -> Option<PseudoParameterValues> {
    let get = |k: &str| {
        parameter_values
            .get(k)
            .filter(|v| crate::pyval::truthy(v))
            .map(py_str)
    };
    let region = get("AWS::Region");
    let account_id = get("AWS::AccountId");
    let stack_name = get("AWS::StackName");
    let stack_id = get("AWS::StackId");
    let partition = get("AWS::Partition");
    let url_suffix = get("AWS::URLSuffix");
    if [
        &region,
        &account_id,
        &stack_name,
        &stack_id,
        &partition,
        &url_suffix,
    ]
    .iter()
    .all(|v| v.is_none())
    {
        return None;
    }
    Some(PseudoParameterValues {
        region: region.unwrap_or_default(),
        account_id: account_id.unwrap_or_default(),
        stack_id,
        stack_name,
        notification_arns: None,
        partition,
        url_suffix,
    })
}

fn loop_var_regex(var: &str) -> Regex {
    Regex::new(&format!(r"\$\{{{}\}}", regex::escape(var))).expect("escaped regex")
}

/// `contains_loop_variable`: `${Var}` in a string, `{"Ref": Var}`, or either inside
/// `Fn::Sub` / any nested value.
pub fn contains_loop_variable(value: &Value, var: &str) -> bool {
    match value {
        Value::String(s) => s.contains(&format!("${{{var}}}")),
        Value::Object(m) => {
            if m.get("Ref").and_then(Value::as_str) == Some(var) {
                return true;
            }
            match m.get("Fn::Sub") {
                Some(Value::String(s)) => {
                    return contains_loop_variable(&Value::String(s.clone()), var)
                }
                Some(Value::Array(a)) if !a.is_empty() => {
                    return contains_loop_variable(&a[0], var)
                }
                _ => {}
            }
            m.values().any(|v| contains_loop_variable(v, var))
        }
        Value::Array(a) => a.iter().any(|v| contains_loop_variable(v, var)),
        _ => false,
    }
}

/// `substitute_loop_variable`: every `${Var}` -> `value`.
pub fn substitute_loop_variable(template: &str, var: &str, value: &str) -> String {
    // `re.sub` with a replacement string: backslash escapes in `value` are processed.
    let replacement = python_sub_replacement(value);
    loop_var_regex(var)
        .replace_all(template, regex::NoExpand(&replacement))
        .into_owned()
}

/// The literal text `re.sub(pattern, value, s)` inserts for `value`: `\\` -> `\`,
/// `\n` -> newline and the other single-character escapes Python's template parser
/// knows. Group references cannot occur in collection values that pass mapping-key
/// validation; any other backslash sequence is kept (shortcut: Python raises on unknown
/// ASCII-letter escapes such as `\q`).
fn python_sub_replacement(value: &str) -> String {
    if !value.contains('\\') {
        return value.to_string();
    }
    let mut out = String::new();
    let mut it = value.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('f') => out.push('\x0c'),
            Some('v') => out.push('\x0b'),
            Some('a') => out.push('\x07'),
            Some('b') => out.push('\x08'),
            Some(o) => {
                out.push('\\');
                out.push(o);
            }
            None => out.push('\\'),
        }
    }
    out
}

static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{[^}]*\}").expect("regex"));
static NON_ALNUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-zA-Z0-9]").expect("regex"));

/// `sanitize_resource_key_for_mapping`: the resource key without placeholders and
/// non-alphanumerics; empty is an error.
pub fn sanitize_resource_key_for_mapping(resource_key: &str) -> Result<String> {
    let cleaned = PLACEHOLDER.replace_all(resource_key, "");
    let cleaned = NON_ALNUM.replace_all(&cleaned, "").into_owned();
    if cleaned.is_empty() {
        return Err(Error::invalid(format!(
            "Resource key '{resource_key}' produces an empty suffix after sanitization. Multiple resources in the same Fn::ForEach body share the same packageable property name, and each resource logical ID template must contain a static alphanumeric component (beyond loop variable placeholders) to generate unique mapping names."
        )));
    }
    Ok(cleaned)
}

/// `[str(item) for item in values if item is not None]`.
fn str_items(values: &[Value]) -> Vec<String> {
    values.iter().filter(|v| !v.is_null()).map(py_str).collect()
}

/// `resolve_collection`: a literal list, or a `Ref` to a parameter.
pub fn resolve_collection(
    collection: &Value,
    template: &Map<String, Value>,
    parameter_values: Option<&Map<String, Value>>,
) -> Vec<String> {
    match collection {
        Value::Array(a) => str_items(a),
        Value::Object(o) => match o.get("Ref") {
            Some(Value::String(p)) => resolve_parameter_collection(p, template, parameter_values),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn strs(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::Array(a) => Some(a.iter().map(py_str).collect()),
        Value::String(s) => Some(split_commas(s).iter().map(py_str).collect()),
        _ => None,
    }
}

/// `resolve_parameter_collection`: the override, else the declared `Default`, as a list.
pub fn resolve_parameter_collection(
    name: &str,
    template: &Map<String, Value>,
    parameter_values: Option<&Map<String, Value>>,
) -> Vec<String> {
    if let Some(v) = parameter_values.and_then(|p| p.get(name)) {
        if let Some(out) = strs(v) {
            return out;
        }
    }
    template
        .get("Parameters")
        .and_then(|p| p.get(name))
        .and_then(Value::as_object)
        .and_then(|d| d.get("Default"))
        .and_then(strs)
        .unwrap_or_default()
}

/// `detect_foreach_dynamic_properties`.
pub fn detect_foreach_dynamic_properties(
    foreach_key: &str,
    foreach_value: &Value,
    template: &Map<String, Value>,
    parameter_values: Option<&Map<String, Value>>,
    outer_loops: &[OuterLoop],
) -> Vec<DynamicArtifactProperty> {
    let mut out = Vec::new();
    let Some([Value::String(var), collection_value, Value::Object(body)]) = foreach_value
        .as_array()
        .filter(|a| a.len() == FOREACH_REQUIRED_ELEMENTS)
        .map(Vec::as_slice)
    else {
        return out;
    };
    let loop_name = foreach_key.replace(FOREACH_PREFIX, "");
    let mut collection_parameter_name = None;
    if let Some(Value::String(p)) = collection_value.get("Ref") {
        if template
            .get("Parameters")
            .and_then(|ps| ps.get(p))
            .is_some()
        {
            collection_parameter_name = Some(p.clone());
        }
    }
    let collection = resolve_collection(collection_value, template, parameter_values);
    if collection.is_empty() {
        return out;
    }
    let mut current: Vec<OuterLoop> = outer_loops.to_vec();
    current.push((foreach_key.to_string(), var.clone(), collection.clone()));
    for (resource_key, def) in body {
        if is_foreach_key(resource_key) {
            out.extend(detect_foreach_dynamic_properties(
                resource_key,
                def,
                template,
                parameter_values,
                &current,
            ));
            continue;
        }
        let Some(def) = def.as_object() else { continue };
        let Some(Value::String(rtype)) = def.get("Type") else {
            continue;
        };
        let Some(props_names) = artifact_properties(rtype) else {
            continue;
        };
        let props = match def.get("Properties") {
            None => continue,
            Some(Value::Object(p)) => p,
            Some(_) => continue,
        };
        for prop in resolve_property_paths(props_names, props) {
            let Some(value) = get_prop_value(props, prop) else {
                continue;
            };
            if contains_loop_variable(value, var) {
                out.push(DynamicArtifactProperty {
                    foreach_key: foreach_key.to_string(),
                    loop_name: loop_name.clone(),
                    loop_variable: var.clone(),
                    collection: collection.clone(),
                    resource_key: resource_key.clone(),
                    resource_type: rtype.clone(),
                    property_name: prop.to_string(),
                    property_value: value.clone(),
                    collection_is_parameter_ref: collection_parameter_name.is_some(),
                    collection_parameter_name: collection_parameter_name.clone(),
                    outer_loops: outer_loops.to_vec(),
                });
            }
        }
    }
    out
}

/// `detect_dynamic_artifact_properties`: over every top-level `Fn::ForEach` resource.
pub fn detect_dynamic_artifact_properties(
    template: &Map<String, Value>,
    parameter_values: Option<&Map<String, Value>>,
) -> Vec<DynamicArtifactProperty> {
    let Some(Value::Object(resources)) = template.get("Resources") else {
        return Vec::new();
    };
    resources
        .iter()
        .filter(|(k, _)| is_foreach_key(k))
        .flat_map(|(k, v)| detect_foreach_dynamic_properties(k, v, template, parameter_values, &[]))
        .collect()
}

/// `jmespath.search(path, props)` for a dotted path of plain identifiers.
pub fn get_prop_value<'a>(props: &'a Map<String, Value>, path: &str) -> Option<&'a Value> {
    let mut parts = path.split('.');
    let mut cur = props.get(parts.next()?)?;
    for p in parts {
        cur = cur.as_object()?.get(p)?;
    }
    (!cur.is_null()).then_some(cur)
}

/// `botocore.utils.set_value_from_jmespath`: creates missing intermediate mappings.
/// An intermediate that exists but is not a mapping is replaced (shortcut: botocore
/// raises a TypeError there; artifact paths never cross a scalar in practice).
pub fn set_prop_value(props: &mut Map<String, Value>, path: &str, value: Value) {
    match path.split_once('.') {
        None => {
            props.insert(path.to_string(), value);
        }
        Some((head, rest)) => {
            let entry = props
                .entry(head.to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !entry.is_object() {
                *entry = Value::Object(Map::new());
            }
            if let Value::Object(m) = entry {
                set_prop_value(m, rest, value);
            }
        }
    }
}

/// `_resolve_property_paths`: the artifact paths present in `props`, dropping a path
/// when a deeper path under it is also present (`Code.ImageUri` wins over `Code`), in
/// declaration order.
pub fn resolve_property_paths<'a>(names: &[&'a str], props: &Map<String, Value>) -> Vec<&'a str> {
    let mut sorted: Vec<&'a str> = names.to_vec();
    sorted.sort_by_key(|p| std::cmp::Reverse(p.matches('.').count()));
    let mut consumed: Vec<&str> = Vec::new();
    let mut selected: Vec<&'a str> = Vec::new();
    for path in sorted {
        if get_prop_value(props, path).is_none() {
            continue;
        }
        let prefix = format!("{path}.");
        if consumed.iter().any(|o| o.starts_with(&prefix)) {
            continue;
        }
        selected.push(path);
        consumed.push(path);
    }
    selected.sort_by_key(|p| names.iter().position(|n| n == p).unwrap_or(0));
    selected
}

/// `process_template_for_sam_cli`: the default pipeline in PARTIAL mode.
pub fn process_template_for_sam_cli(
    template: &Map<String, Value>,
    parameter_values: Option<&Map<String, Value>>,
    pseudo_parameters: Option<PseudoParameterValues>,
) -> Result<Map<String, Value>> {
    let mut ctx = TemplateProcessingContext::new(template.clone())
        .with_parameters(parameter_values.cloned().unwrap_or_default())
        .with_pseudo(pseudo_parameters)
        .with_mode(ResolutionMode::Partial);
    create_default_pipeline().process_template(&mut ctx)
}

/// `expand_language_extensions`: Phase 1 expansion SAM CLI runs before the SAM
/// transform. A no-op (`had_language_extensions == false`) when disabled or when the
/// template does not declare the transform. Upstream turns an `InvalidTemplateException`
/// into `InvalidSamDocumentException(str(e))`; callers wrap the returned error the same
/// way (its `Display` is that text).
pub fn expand_language_extensions(
    template: &Map<String, Value>,
    parameter_values: Option<&Map<String, Value>>,
    enabled: bool,
) -> Result<LanguageExtensionResult> {
    if !enabled || !check_using_language_extension(template) {
        return Ok(LanguageExtensionResult::unchanged(template));
    }
    let dynamic = detect_dynamic_artifact_properties(template, parameter_values);
    let pseudo = parameter_values.and_then(build_pseudo_parameters);
    let expanded =
        process_template_for_sam_cli(template, parameter_values, pseudo).inspect_err(|e| {
            tracing::error!("Failed to expand CloudFormation Language Extensions: {e}")
        })?;
    Ok(LanguageExtensionResult {
        expanded_template: expanded,
        original_template: template.clone(),
        dynamic_artifact_properties: dynamic,
        had_language_extensions: true,
    })
}

/// `IntrinsicsSymbolTable.DEFAULT_PSEUDO_PARAM_VALUES` (upstream order): what every SAM
/// CLI caller seeds the expansion's parameter values with.
pub const DEFAULT_PSEUDO_PARAM_VALUES: [(&str, &str); 6] = [
    ("AWS::AccountId", "123456789012"),
    ("AWS::Partition", "aws"),
    ("AWS::Region", "us-east-1"),
    ("AWS::StackName", "local"),
    (
        "AWS::StackId",
        "arn:aws:cloudformation:us-east-1:123456789012:stack/local/51af3dc0-da77-11e4-872e-1234567db123",
    ),
    ("AWS::URLSuffix", "localhost"),
];

/// [`DEFAULT_PSEUDO_PARAM_VALUES`] as a parameter map.
pub fn default_pseudo_parameter_values() -> Map<String, Value> {
    DEFAULT_PSEUDO_PARAM_VALUES
        .iter()
        .map(|(k, v)| ((*k).to_string(), Value::String((*v).to_string())))
        .collect()
}

/// The prelude `SamTemplateValidator` and `SamLocalStackProvider.get_stacks` run before
/// the SAM transform: `{**DEFAULT_PSEUDO_PARAM_VALUES, **parameter_overrides}` then
/// [`expand_language_extensions`].
pub fn expand_for_sam_cli(
    template: &Map<String, Value>,
    parameter_overrides: &Map<String, Value>,
    enabled: bool,
) -> Result<LanguageExtensionResult> {
    let mut pv = default_pseudo_parameter_values();
    pv.extend(
        parameter_overrides
            .iter()
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    expand_language_extensions(template, Some(&pv), enabled)
}

/// `expand_language_extensions(template, {**DEFAULT_PSEUDO_PARAM_VALUES,
/// **parameter_overrides}, enabled=enabled)`: the expanded template when the template
/// declares `AWS::LanguageExtensions` and `enabled`, else `doc` unchanged. The error is
/// upstream's `InvalidSamDocumentException` text (`str(InvalidTemplateException)`).
/// `sam validate --language-extensions` runs this, then `sam_translator::transform` on the
/// result (`SamTemplateValidator.get_translated_template_if_valid`).
pub fn expand_before_transform(
    doc: Value,
    parameter_overrides: &Map<String, Value>,
    enabled: bool,
) -> std::result::Result<Value, String> {
    let Value::Object(template) = doc else {
        return Ok(doc);
    };
    let r =
        expand_for_sam_cli(&template, parameter_overrides, enabled).map_err(|e| e.to_string())?;
    Ok(Value::Object(if r.had_language_extensions {
        r.expanded_template
    } else {
        template
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sam_cli_prelude_expands_with_default_pseudo_parameters() {
        let t = obj(json!({
            "Transform": "AWS::LanguageExtensions",
            "Resources": {"Fn::ForEach::L": ["N", ["a"], {
                "${N}T": {"Type": "AWS::SNS::Topic", "Properties": {"Name": {"Fn::Sub": "${AWS::Region}-${AWS::StackName}"}}}
            }]}
        }));
        let r = expand_for_sam_cli(&t, &obj(json!({"AWS::Region": "eu-west-1"})), true).unwrap();
        assert!(r.had_language_extensions);
        assert_eq!(
            r.expanded_template["Resources"]["aT"]["Properties"]["Name"],
            "eu-west-1-local"
        );
    }

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn env_switch() {
        for v in ["1", "true", " TRUE ", "Yes"] {
            assert!(env_enabled(Some(v)), "{v}");
        }
        for v in ["", "0", "false", "on"] {
            assert!(!env_enabled(Some(v)), "{v}");
        }
        assert!(!env_enabled(None));
        assert!(resolve_language_extensions_enabled(Some(true)));
        assert!(!resolve_language_extensions_enabled(Some(false)));
    }

    #[test]
    fn transform_detection() {
        assert!(check_using_language_extension(&obj(
            json!({"Transform": "AWS::LanguageExtensions"})
        )));
        assert!(check_using_language_extension(&obj(
            json!({"Transform": [{"Name": "x"}, "AWS::LanguageExtensions"]})
        )));
        assert!(!check_using_language_extension(&obj(
            json!({"Transform": "AWS::Serverless-2016-10-31"})
        )));
        assert!(!check_using_language_extension(&obj(json!({}))));
    }

    #[test]
    fn disabled_is_a_no_op() {
        let t = obj(
            json!({"Transform": "AWS::LanguageExtensions", "Resources": {"Fn::ForEach::A": []}}),
        );
        let r = expand_language_extensions(&t, None, false).unwrap();
        assert!(!r.had_language_extensions);
        assert_eq!(r.expanded_template, t);
    }

    #[test]
    fn loop_variables() {
        assert!(contains_loop_variable(&json!("./src/${Name}"), "Name"));
        assert!(!contains_loop_variable(&json!("./src/${Names}"), "Name"));
        assert!(contains_loop_variable(&json!({"Ref": "Name"}), "Name"));
        assert!(contains_loop_variable(
            &json!({"Fn::Sub": ["${Name}", {}]}),
            "Name"
        ));
        assert_eq!(substitute_loop_variable("${N}-${N}x", "N", "a"), "a-ax");
        assert_eq!(
            sanitize_resource_key_for_mapping("${Name}Fn-1").unwrap(),
            "Fn1"
        );
        assert!(sanitize_resource_key_for_mapping("${Name}").is_err());
    }

    #[test]
    fn dynamic_properties() {
        let t = obj(json!({
            "Parameters": {"Names": {"Type": "CommaDelimitedList", "Default": "a, b"}},
            "Resources": {"Fn::ForEach::Fns": ["N", {"Ref": "Names"}, {
                "${N}Fn": {"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": "./${N}"}},
                "Static": {"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": "./s"}}
            }]}
        }));
        let d = detect_dynamic_artifact_properties(&t, None);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].collection, vec!["a", "b"]);
        assert_eq!(d[0].collection_parameter_name.as_deref(), Some("Names"));
        assert_eq!(d[0].loop_name, "Fns");
    }

    #[test]
    fn property_paths_prefer_deeper() {
        let p = obj(json!({"Code": {"ImageUri": "x"}}));
        assert_eq!(
            resolve_property_paths(&["Code", "Code.ImageUri"], &p),
            vec!["Code.ImageUri"]
        );
        let p = obj(json!({"Code": "./src"}));
        assert_eq!(
            resolve_property_paths(&["Code", "Code.ImageUri"], &p),
            vec!["Code"]
        );
        let mut p = Map::new();
        set_prop_value(&mut p, "Command.ScriptLocation", json!("s3://b/k"));
        assert_eq!(
            Value::Object(p),
            json!({"Command": {"ScriptLocation": "s3://b/k"}})
        );
    }
}

#[cfg(test)]
mod expand_before_transform_tests {
    use super::*;
    use serde_json::json;

    fn template() -> Value {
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
    fn disabled_or_undeclared_is_unchanged() {
        assert_eq!(
            expand_before_transform(template(), &Map::new(), false).unwrap(),
            template()
        );
        let plain = json!({"Resources": {"Fn::ForEach::X": []}});
        assert_eq!(
            expand_before_transform(plain.clone(), &Map::new(), true).unwrap(),
            plain
        );
    }

    #[test]
    fn expansion_errors_carry_upstream_text() {
        let bad =
            json!({"Transform": "AWS::LanguageExtensions", "Resources": {"Fn::ForEach::X": ["a"]}});
        assert_eq!(
            expand_before_transform(bad, &Map::new(), true).unwrap_err(),
            "Fn::ForEach::X layout is incorrect"
        );
    }
}
