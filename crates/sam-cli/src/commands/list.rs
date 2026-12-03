//! `sam list endpoints|resources|stack-outputs` (upstream `samcli/commands/list/**`,
//! `samcli/lib/list/**`). The AWS reads are in `sam_deploy::list`; the local template work
//! (the SAM translation `sam validate` runs) and the table / JSON output are here.

use sam_common::console::Console;
use sam_deploy::list::{ListClients, ListError};
use sam_deploy::table::{Layout, WrapOptions};
use sam_template::yaml::{self, LoadMode};
use sam_translator::pyrepr::repr_str;
use serde_json::{json, Map, Value};

use super::validate::{sam_cli_message, translate_for_validate, ValidateError};
use super::{common, user, CmdError, CmdResult};
use crate::params::Invocation;

const AWS_LAMBDA_FUNCTION: &str = "AWS::Lambda::Function";
const AWS_APIGATEWAY_RESTAPI: &str = "AWS::ApiGateway::RestApi";
const AWS_APIGATEWAY_V2_API: &str = "AWS::ApiGatewayV2::Api";
const AWS_APIGATEWAY_BASE_PATH_MAPPING: &str = "AWS::ApiGateway::BasePathMapping";
const AWS_APIGATEWAY_V2_BASE_PATH_MAPPING: &str = "AWS::ApiGatewayV2::ApiMapping";
const AWS_APIGATEWAY_DOMAIN_NAME: &str = "AWS::ApiGateway::DomainName";
const AWS_APIGATEWAY_V2_DOMAIN_NAME: &str = "AWS::ApiGatewayV2::DomainName";

/// `STACK_NAME_WARNING_MESSAGE`.
const STACK_NAME_WARNING: &str = "The --stack-name options was not provided, displaying only local template data. To see data about deployed resources, provide the corresponding stack name.";

pub async fn run(inv: &Invocation) -> CmdResult {
    match inv.spec.path {
        [_, "stack-outputs"] => stack_outputs(inv).await,
        [_, "resources"] => resources(inv).await,
        [_, "endpoints"] => endpoints(inv).await,
        path => Err(CmdError::Sam(sam_common::Error::NotImplemented(format!(
            "sam {}",
            path.join(" ")
        )))),
    }
}

fn json_output(inv: &Invocation) -> bool {
    inv.str("output")
        .is_some_and(|o| o.eq_ignore_ascii_case("json"))
}

fn stack_name(inv: &Invocation) -> Option<String> {
    inv.str("stack_name")
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// `ListContext.init_clients`: `--region`, else the boto session region.
async fn clients(inv: &Invocation) -> CmdResult<(Option<String>, ListClients)> {
    let region = common::require_region(inv, common::NO_REGION)?;
    let c = ListClients::new(Some(region.clone()), common::profile(inv)).await;
    Ok((Some(region), c))
}

fn list_error(e: ListError, stack: &str, region: Option<&str>) -> CmdError {
    match e {
        ListError::StackMissing => user(format!(
            "The input stack {stack} does not exist on Cloudformation in the region {}",
            region.unwrap_or("None")
        )),
        ListError::Client(m) => user(m),
    }
}

// ---------------------------------------------------------------------------------------
// stack-outputs

async fn stack_outputs(inv: &Invocation) -> CmdResult {
    let stack = stack_name(inv).unwrap_or_default();
    let (region, aws) = clients(inv).await?;
    let outputs = aws
        .stack_outputs(&stack)
        .await
        .map_err(|e| list_error(e, &stack, region.as_deref()))?;
    let Some(outputs) = outputs else {
        return Err(user(format!(
            "Outputs do not exist for the input stack {stack} on Cloudformation in the region {}",
            region.as_deref().unwrap_or("None")
        )));
    };
    if json_output(inv) {
        let rows: Vec<Value> = outputs
            .iter()
            .map(|o| json!({"OutputKey": o.key, "OutputValue": o.value, "Description": o.description}))
            .collect();
        print_json(&Value::Array(rows));
        return Ok(());
    }
    let rows: Vec<Vec<String>> = outputs
        .into_iter()
        .map(|o| vec![o.key, o.value, o.description])
        .collect();
    print_table(
        "Stack Outputs",
        &["OutputKey", "OutputValue", "Description"],
        &rows,
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------
// the local template (resources, endpoints)

/// `get_template_data` + `ResourceMappingProducer.get_translated_dict` +
/// `SamLocalStackProvider.get_stacks(...)[0].resources`.
///
/// `--parameter-overrides` are the translator's parameter values
/// (`SamTemplateValidator(parameter_overrides=...)` -> `Translator.translate(parameter_values=...)`),
/// so e.g. an `AutoPublishAlias: !Ref Param` names its alias from the override.
/// The `SamLocalStackProvider` intrinsic resolution of the translated template is not run:
/// only resource logical ids and the API `Body.paths` keys are read from it.
fn local_resources(inv: &Invocation) -> CmdResult<Map<String, Value>> {
    let path = common::template_file(inv, false);
    if !path.exists() {
        return Err(user(format!(
            "Template file not found at {}",
            path.display()
        )));
    }
    let text = std::fs::read_to_string(&path)?;
    let doc = yaml::load_template(&text, LoadMode::Cli)
        .map_err(|e| user(format!("Failed to parse template: {e}")))?;
    // LANGEXT: expand_language_extensions(doc, parameter_values) before translating
    let region = common::region(inv);
    let overrides = common::overrides_map(&common::parameter_overrides(inv)?);
    // shortcut: `sam list` does not apply --language-extensions / SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS
    // here (it never did on r7/cli-cloud); wire `language_extensions_enabled` in if upstream's
    // list commands expand Fn::ForEach.
    let translated = match translate_for_validate(doc, region.as_deref(), false, &overrides) {
        Ok(v) => v,
        Err(ValidateError::Invalid(d)) => return Err(user(sam_cli_message(&d))),
        Err(ValidateError::NoRegion) => {
            return Err(user(
                "AWS Region was not found. Please configure your region through a profile or --region option",
            ))
        }
        // Only raised with language extensions on, which `sam list` never asks for (above).
        Err(ValidateError::Other(m) | ValidateError::LanguageExtensions(m)) => return Err(user(m)),
    };
    let resources = translated
        .get("Resources")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if resources.is_empty() {
        return Err(user("No local resources found."));
    }
    Ok(resources)
}

/// The steps both `resources` and `endpoints` take before producing: the
/// `--parameter-overrides` callback, the clients, the missing-stack-name warning.
async fn prepare(inv: &Invocation) -> CmdResult<(Option<String>, Option<String>, ListClients)> {
    common::parameter_overrides(inv)?;
    let (region, aws) = clients(inv).await?;
    let stack = stack_name(inv);
    if stack.is_none() {
        eprintln!("{STACK_NAME_WARNING}");
    }
    Ok((stack, region, aws))
}

// ---------------------------------------------------------------------------------------
// resources

async fn resources(inv: &Invocation) -> CmdResult {
    let (stack, region, aws) = prepare(inv).await?;
    let local = local_resources(inv)?;
    // A deployed resource without a physical id is `None` (JSON `null`) upstream.
    let mut rows: Vec<(String, Option<String>)> = Vec::new();
    if let Some(stack) = &stack {
        let deployed = aws
            .stack_resources(stack)
            .await
            .map_err(|e| list_error(e, stack, region.as_deref()))?;
        for r in &deployed {
            rows.push((r.logical_id.clone(), r.physical_id.clone()));
        }
        for lid in local.keys() {
            if !deployed.iter().any(|r| &r.logical_id == lid) {
                rows.push((lid.clone(), Some("-".into())));
            }
        }
    } else {
        rows.extend(local.keys().map(|k| (k.clone(), Some("-".to_owned()))));
    }
    if json_output(inv) {
        let v: Vec<Value> = rows
            .iter()
            .map(|(l, p)| json!({"LogicalResourceId": l, "PhysicalResourceId": p}))
            .collect();
        print_json(&Value::Array(v));
        return Ok(());
    }
    let rows: Vec<Vec<String>> = rows
        .into_iter()
        .map(|(l, p)| vec![l, p.unwrap_or_else(|| "None".into())])
        .collect();
    print_table("Resources", &["Logical ID", "Physical ID"], &rows);
    Ok(())
}

// ---------------------------------------------------------------------------------------
// endpoints

/// `EndpointsDef`: `CloudEndpoint` / `Methods` are `"-"` or a list.
struct Endpoint {
    logical_id: String,
    physical_id: String,
    cloud: Value,
    methods: Value,
}

fn is_endpoint_type(t: &str) -> bool {
    matches!(
        t,
        AWS_LAMBDA_FUNCTION | AWS_APIGATEWAY_RESTAPI | AWS_APIGATEWAY_V2_API
    )
}

fn is_api_type(t: &str) -> bool {
    matches!(t, AWS_APIGATEWAY_RESTAPI | AWS_APIGATEWAY_V2_API)
}

fn resource_type<'a>(local: &'a Map<String, Value>, lid: &str) -> &'a str {
    local
        .get(lid)
        .and_then(|r| r.get("Type"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// `get_methods_and_paths`: `<path>['get', 'post']` per `Body.paths` entry.
fn methods_and_paths(local: &Map<String, Value>, lid: &str) -> Value {
    let paths = local
        .get(lid)
        .and_then(|r| r.get("Properties"))
        .and_then(|p| p.get("Body"))
        .and_then(|b| b.get("paths"))
        .and_then(Value::as_object);
    let Some(paths) = paths else {
        return json!([]);
    };
    Value::Array(
        paths
            .iter()
            .map(|(path, item)| {
                let methods: Vec<String> = item
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(m, _)| repr_str(m))
                    .collect();
                Value::String(format!("{path}[{}]", methods.join(", ")))
            })
            .collect(),
    )
}

/// A `Ref` the provider's intrinsic resolver turns into the logical id, or a plain string.
fn ref_or_str(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => Some(s.clone()),
        other => other.get("Ref").and_then(Value::as_str).map(str::to_owned),
    }
}

/// `get_response_domain_dict` + `get_custom_domain_substitute_list`: custom domain URLs per
/// API logical id, from the deployed domain names and the local base path mappings.
fn custom_domains(
    deployed: &[sam_deploy::list::StackResource],
    local: &Map<String, Value>,
) -> Vec<(String, Vec<String>)> {
    let domains: Vec<(String, String)> = deployed
        .iter()
        .filter(|r| {
            matches!(
                r.resource_type.as_str(),
                AWS_APIGATEWAY_DOMAIN_NAME | AWS_APIGATEWAY_V2_DOMAIN_NAME
            )
        })
        .map(|r| {
            (
                r.logical_id.clone(),
                format!("https://{}", physical_or_empty(r)),
            )
        })
        .collect();
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for r in deployed {
        let api_key = match r.resource_type.as_str() {
            AWS_APIGATEWAY_BASE_PATH_MAPPING => "RestApiId",
            AWS_APIGATEWAY_V2_BASE_PATH_MAPPING => "ApiId",
            _ => continue,
        };
        let props = local.get(&r.logical_id).and_then(|m| m.get("Properties"));
        let api = ref_or_str(props.and_then(|p| p.get(api_key))).unwrap_or_default();
        let Some(domain) = ref_or_str(props.and_then(|p| p.get("DomainName"))) else {
            continue;
        };
        let Some((_, url)) = domains.iter().rev().find(|(d, _)| *d == domain) else {
            continue;
        };
        match out.iter_mut().find(|(a, _)| *a == api) {
            Some((_, urls)) => urls.push(url.clone()),
            None => out.push((api, vec![url.clone()])),
        }
    }
    out
}

/// The endpoints producer reads a missing physical id as `""`.
fn physical_or_empty(r: &sam_deploy::list::StackResource) -> &str {
    r.physical_id.as_deref().unwrap_or_default()
}

async fn endpoints(inv: &Invocation) -> CmdResult {
    let (stack, region, aws) = prepare(inv).await?;
    let local = local_resources(inv)?;
    let mut list: Vec<Endpoint> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    if let Some(stack) = &stack {
        let err = |e| list_error(e, stack, region.as_deref());
        let deployed = aws.stack_resources(stack).await.map_err(err)?;
        let domains = custom_domains(&deployed, &local);
        let region_s = region.as_deref().unwrap_or("None");
        for r in &deployed {
            if !is_endpoint_type(&r.resource_type) {
                continue;
            }
            let mut cloud = json!("-");
            let mut methods = json!("-");
            if r.resource_type == AWS_LAMBDA_FUNCTION {
                // Cloud Control `GetResource(Identifier="")`: botocore refuses it before
                // sending (`SDKError`).
                if physical_or_empty(r).is_empty() {
                    return Err(user(
                        "Parameter validation failed:\nInvalid length for parameter Identifier, value: 0, valid min length: 1",
                    ));
                }
                cloud = Value::String(aws.function_url(physical_or_empty(r)).await.map_err(err)?);
            } else {
                let v2 = r.resource_type == AWS_APIGATEWAY_V2_API;
                let stages = aws.stages(physical_or_empty(r), v2).await.map_err(err)?;
                cloud = match domains.iter().find(|(a, _)| *a == r.logical_id) {
                    Some((_, urls)) => json!(urls),
                    None => json!(stages
                        .iter()
                        .map(|s| format!(
                            "https://{}.execute-api.{region_s}.amazonaws.com/{s}",
                            physical_or_empty(r)
                        ))
                        .collect::<Vec<_>>()),
                };
                methods = methods_and_paths(&local, &r.logical_id);
            }
            list.push(Endpoint {
                logical_id: r.logical_id.clone(),
                physical_id: physical_or_empty(r).to_owned(),
                cloud,
                methods,
            });
            seen.push(r.logical_id.clone());
        }
    }
    for lid in local.keys() {
        let ty = resource_type(&local, lid);
        if !is_endpoint_type(ty) || seen.contains(lid) {
            continue;
        }
        let methods = if is_api_type(ty) {
            methods_and_paths(&local, lid)
        } else {
            json!("-")
        };
        list.push(Endpoint {
            logical_id: lid.clone(),
            physical_id: "-".into(),
            cloud: json!("-"),
            methods,
        });
    }

    if json_output(inv) {
        let v: Vec<Value> = list
            .iter()
            .map(|e| {
                json!({
                    "LogicalResourceId": e.logical_id,
                    "PhysicalResourceId": e.physical_id,
                    "CloudEndpoint": e.cloud,
                    "Methods": e.methods,
                })
            })
            .collect();
        print_json(&Value::Array(v));
        return Ok(());
    }
    // `EndpointsToTableMapper.map`.
    let mut rows: Vec<Vec<String>> = Vec::new();
    for e in &list {
        let mut extra: Vec<String> = Vec::new();
        let cloud = match &e.cloud {
            Value::Array(a) if !a.is_empty() => {
                extra = a[1..].iter().map(py_str).collect();
                py_str(&a[0])
            }
            other => py_str(other),
        };
        let methods = match &e.methods {
            Value::Array(a) if !a.is_empty() => a.iter().map(py_str).collect::<Vec<_>>().join("; "),
            _ => "-".into(),
        };
        rows.push(vec![
            e.logical_id.clone(),
            e.physical_id.clone(),
            cloud,
            methods,
        ]);
        for url in extra {
            rows.push(vec![String::new(), String::new(), url, String::new()]);
        }
    }
    print_table(
        "Endpoints",
        &["Resource ID", "Physical ID", "Cloud Endpoints", "Methods"],
        &rows,
    );
    Ok(())
}

/// `str(value)` for the strings and the empty list a cell can hold.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => sam_translator::pyrepr::repr(other),
    }
}

// ---------------------------------------------------------------------------------------
// output

/// `StringConsumerTableOutput.consume` (`pprint_column_names` + `pprint_columns`).
fn print_table(title: &str, names: &[&str], rows: &[Vec<String>]) {
    let console = Console::live();
    let layout = Layout::new(console.width(), names.len());
    layout.header(&console, Some(title), names);
    for r in rows {
        let cells: Vec<&str> = r.iter().map(String::as_str).collect();
        layout.columns(&console, &cells, WrapOptions::default());
    }
    layout.footer(&console);
}

/// `click.echo(json.dumps(data, indent=2))`.
fn print_json(v: &Value) {
    sam_common::console::stdout_write(&format!("{}\n", json_text(v)));
}

/// `json.dumps(data, indent=2)` (`ensure_ascii`: non-ASCII as `\uXXXX`).
fn json_text(v: &Value) -> String {
    let text = serde_json::to_string_pretty(v).unwrap_or_default();
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            let mut buf = [0u16; 2];
            for u in c.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{u:04x}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use sam_deploy::list::StackResource;

    #[test]
    fn methods_and_paths_use_python_list_repr() {
        let local = json!({
            "Api": {"Type": AWS_APIGATEWAY_RESTAPI, "Properties": {"Body": {"paths": {
                "/a": {"get": {}, "post": {}}, "/b/{id}": {"x-amazon-apigateway-any-method": {}}
            }}}},
            "Empty": {"Type": AWS_APIGATEWAY_RESTAPI, "Properties": {}}
        });
        let local = local.as_object().unwrap();
        assert_eq!(
            methods_and_paths(local, "Api"),
            json!([
                "/a['get', 'post']",
                "/b/{id}['x-amazon-apigateway-any-method']"
            ])
        );
        assert_eq!(methods_and_paths(local, "Empty"), json!([]));
    }

    #[test]
    fn custom_domains_follow_base_path_mappings() {
        let res = |l: &str, p: &str, t: &str| StackResource {
            logical_id: l.into(),
            physical_id: Some(p.into()),
            resource_type: t.into(),
        };
        let deployed = vec![
            res("Api", "abc", AWS_APIGATEWAY_RESTAPI),
            res("Domain", "api.example.com", AWS_APIGATEWAY_DOMAIN_NAME),
            res("Map", "m", AWS_APIGATEWAY_BASE_PATH_MAPPING),
        ];
        let local = json!({"Map": {"Type": AWS_APIGATEWAY_BASE_PATH_MAPPING, "Properties": {
            "DomainName": {"Ref": "Domain"}, "RestApiId": {"Ref": "Api"}}}});
        assert_eq!(
            custom_domains(&deployed, local.as_object().unwrap()),
            vec![("Api".to_owned(), vec!["https://api.example.com".to_owned()])]
        );
    }

    #[test]
    fn json_is_ascii_like_json_dumps() {
        assert_eq!(
            json_text(&json!([{"K": "caf\u{e9} \u{1f600}"}])),
            "[\n  {\n    \"K\": \"caf\\u00e9 \\ud83d\\ude00\"\n  }\n]"
        );
    }
}
