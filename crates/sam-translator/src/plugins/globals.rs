//! `GlobalsPlugin` (upstream `plugins/globals/{globals,globals_plugin,merge_strategy}.py`).

use serde_json::{Map, Value};

use crate::error::{Cause, Error, TResult};
use crate::pyrepr::repr_list;
use crate::resources::sam_resource_types;

const PREFIX: &str = "AWS::Serverless::";

/// `Globals.supported_properties`, keyed by section name.
const SUPPORTED: &[(&str, &[&str])] = &[
    (
        "Function",
        &[
            "Handler",
            "Runtime",
            "CodeUri",
            "DeadLetterQueue",
            "Description",
            "MemorySize",
            "Timeout",
            "VpcConfig",
            "Environment",
            "Tags",
            "PropagateTags",
            "Tracing",
            "KmsKeyArn",
            "AutoPublishAlias",
            "AutoPublishAliasAllProperties",
            "Layers",
            "DeploymentPreference",
            "RolePath",
            "PermissionsBoundary",
            "ReservedConcurrentExecutions",
            "ProvisionedConcurrencyConfig",
            "AssumeRolePolicyDocument",
            "EventInvokeConfig",
            "FileSystemConfigs",
            "CodeSigningConfigArn",
            "Architectures",
            "SnapStart",
            "EphemeralStorage",
            "FunctionUrlConfig",
            "RuntimeManagementConfig",
            "RuntimeConfig",
            "LoggingConfig",
            "RecursiveLoop",
            "SourceKMSKeyArn",
            "TenancyConfig",
            "DurableConfig",
            "AcceleratorConfig",
            "CapacityProviderConfig",
            "FunctionScalingConfig",
            "PublishToLatestPublished",
            "VersionDeletionPolicy",
        ],
    ),
    (
        "Api",
        &[
            "Auth",
            "Name",
            "DefinitionUri",
            "CacheClusterEnabled",
            "CacheClusterSize",
            "MergeDefinitions",
            "Variables",
            "EndpointConfiguration",
            "MethodSettings",
            "BinaryMediaTypes",
            "MinimumCompressionSize",
            "Cors",
            "GatewayResponses",
            "AccessLogSetting",
            "CanarySetting",
            "TracingEnabled",
            "OpenApiVersion",
            "Domain",
            "AlwaysDeploy",
            "PropagateTags",
            "SecurityPolicy",
            "EndpointAccessMode",
        ],
    ),
    (
        "HttpApi",
        &[
            "Auth",
            "AccessLogSettings",
            "StageVariables",
            "Tags",
            "CorsConfiguration",
            "DefaultRouteSettings",
            "Domain",
            "RouteSettings",
            "FailOnWarnings",
            "PropagateTags",
        ],
    ),
    ("SimpleTable", &["SSESpecification"]),
    ("StateMachine", &["PropagateTags"]),
    ("LayerVersion", &["PublishLambdaVersion"]),
    (
        "CapacityProvider",
        &[
            "VpcConfig",
            "OperatorRole",
            "Tags",
            "InstanceRequirements",
            "ScalingConfig",
            "KmsKeyArn",
            "PropagateTags",
            "LoggingConfig",
            "ManagedResourceTags",
        ],
    ),
    (
        "MicrovmImage",
        &[
            "BuildRoleArn",
            "BaseImageArn",
            "BaseImageVersion",
            "Logging",
            "EgressNetworkConnectors",
            "CpuConfigurations",
            "Resources",
            "AdditionalOsCapabilities",
            "Hooks",
            "EnvironmentVariables",
            "Tags",
            "PropagateTags",
        ],
    ),
    (
        "NetworkConnector",
        &["OperatorRole", "Tags", "PropagateTags"],
    ),
    (
        "WebSocketApi",
        &[
            "AccessLogSettings",
            "ApiKeySelectionExpression",
            "DefaultRouteSettings",
            "DisableExecuteApiEndpoint",
            "DisableSchemaValidation",
            "Domain",
            "FailOnWarnings",
            "IpAddressType",
            "PropagateTags",
            "RouteSelectionExpression",
            "RouteSettings",
            "StageVariables",
            "Tags",
        ],
    ),
    (
        "WebFunction",
        &[
            "Runtime",
            "Timeout",
            "EnvironmentVariables",
            "ExecutionRoleArn",
            "AuthType",
            "KmsKeyArn",
            "LoggingConfig",
            "ScalingConfig",
            "ThrottleConfig",
            "MaxConcurrencyPerEnvironment",
            "EgressNetworkConnectorArn",
            "EndpointType",
            "AutoDeploymentMode",
            "ReplicaRegions",
            "Tags",
        ],
    ),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum MergeOp {
    Replace,
    PruneAndMerge,
}

/// `CUSTOM_STRATEGIES`.
const CUSTOM_STRATEGIES: &[(&str, MergeOp)] = &[
    ("Function.Architectures", MergeOp::Replace),
    (
        "CapacityProvider.InstanceRequirements.Architectures",
        MergeOp::Replace,
    ),
    (
        "CapacityProvider.ManagedResourceTags",
        MergeOp::PruneAndMerge,
    ),
];

struct GlobalProperties {
    props: Map<String, Value>,
    schema: Vec<(String, MergeOp)>,
}

fn section_names() -> Vec<&'static str> {
    let mut v: Vec<&str> = SUPPORTED.iter().map(|(s, _)| *s).collect();
    v.sort_unstable();
    v
}

fn parse(globals: &Value) -> Result<Vec<(String, GlobalProperties)>, Cause> {
    let Some(g) = globals.as_object() else {
        return Err(Cause::invalid_globals("It must be a non-empty dictionary"));
    };
    let mut out = Vec::new();
    for (section, properties) in g {
        let Some((_, supported)) = SUPPORTED.iter().find(|(s, _)| s == section) else {
            return Err(Cause::invalid_globals(&format!(
                "'{section}' is not supported. Must be one of the following values - {}",
                repr_list(&section_names())
            )));
        };
        let Some(props) = properties.as_object() else {
            return Err(Cause::invalid_globals(
                "Value of ${section} must be a dictionary",
            ));
        };
        for key in props.keys() {
            if !supported.contains(&key.as_str()) {
                return Err(Cause::invalid_globals(&format!(
                    "'{key}' is not a supported property of '{section}'. Must be one of the following values - {}",
                    repr_list(supported)
                )));
            }
        }
        let prefix = format!("{section}.");
        let schema = CUSTOM_STRATEGIES
            .iter()
            .filter_map(|(k, op)| k.strip_prefix(&prefix).map(|p| (p.to_owned(), *op)))
            .collect();
        out.push((
            format!("{PREFIX}{section}"),
            GlobalProperties {
                props: props.clone(),
                schema,
            },
        ));
    }
    Ok(out)
}

#[derive(PartialEq, Eq)]
enum Token {
    Primitive,
    Dict,
    List,
}

fn token(v: &Value) -> Token {
    match v {
        Value::Object(_) if sam_template::intrinsics::is_intrinsic(v) => Token::Primitive,
        Value::Object(_) => Token::Dict,
        Value::Array(_) => Token::List,
        _ => Token::Primitive,
    }
}

impl GlobalProperties {
    fn rule(&self, path: &str) -> Option<MergeOp> {
        self.schema
            .iter()
            .find(|(p, _)| p == path)
            .map(|(_, op)| *op)
    }

    fn do_merge(&self, global: &Value, local: &Value, path: &str, cx: &mut MergeCx) -> Value {
        let (tg, tl) = (token(global), token(local));
        if tg != tl || tg == Token::Primitive {
            return local.clone();
        }
        match (global, local) {
            (Value::Object(g), Value::Object(l)) => match self.rule(path) {
                Some(MergeOp::Replace) => local.clone(),
                Some(MergeOp::PruneAndMerge) if !l.is_empty() => {
                    let mut out = Map::new();
                    for k in cx.local_keys(l) {
                        let v = self.merge_key(g, l, &k, path, cx);
                        out.insert(k, v);
                    }
                    cx.plain.merged.push(cx.keys.clone());
                    Value::Object(out)
                }
                _ => {
                    let mut out = g.clone();
                    for k in g.keys().filter(|k| !l.contains_key(*k)) {
                        cx.keys.push(k.clone());
                        cx.plain.global.push(cx.keys.clone());
                        cx.keys.pop();
                    }
                    for k in cx.local_keys(l) {
                        let v = self.merge_key(g, l, &k, path, cx);
                        out.insert(k, v);
                    }
                    cx.plain.merged.push(cx.keys.clone());
                    Value::Object(out)
                }
            },
            (Value::Array(g), Value::Array(l)) => {
                if self.rule(path) == Some(MergeOp::Replace) {
                    return local.clone();
                }
                Value::Array(g.iter().chain(l).cloned().collect())
            }
            _ => local.clone(),
        }
    }

    /// One local key of `_merge_dict` / `_prune_and_merge`: merged with the global value
    /// when there is one, else the local value itself.
    fn merge_key(
        &self,
        g: &Map<String, Value>,
        l: &Map<String, Value>,
        k: &str,
        path: &str,
        cx: &mut MergeCx,
    ) -> Value {
        match g.get(k) {
            Some(gv) => {
                cx.keys.push(k.to_owned());
                let v = self.do_merge(gv, &l[k], child(path, k).as_str(), cx);
                cx.keys.pop();
                v
            }
            None => l[k].clone(),
        }
    }
}

/// The merge's view of the local Properties. A converted HttpApi's local dicts are
/// `Py27Dict`s, so `for key in local_dict` runs in Python 2.7 order; the dicts the merge
/// builds are plain, and are recorded for [`crate::resources::api_state::State::http_keys`].
#[derive(Default)]
struct MergeCx {
    py27: bool,
    /// The local dicts are this many `copy.deepcopy`s of the converted ones (each re-adds
    /// a table's keys in its iteration order).
    copies: usize,
    keys: Vec<String>,
    plain: crate::resources::api_state::HttpPlain,
}

impl MergeCx {
    fn local_keys(&self, l: &Map<String, Value>) -> Vec<String> {
        let mut keys: Vec<String> = l.keys().cloned().collect();
        if self.py27 {
            for _ in 0..=self.copies {
                keys = sam_template::py27::py27_order(&keys);
            }
        }
        keys
    }
}

fn child(path: &str, key: &str) -> String {
    format!("{path}.{key}").trim_start_matches('.').to_owned()
}

/// `GlobalsPlugin.on_before_transform_template`.
pub fn on_before_transform_template(
    template: &mut Value,
    api: &mut crate::resources::api_state::State,
) -> TResult<()> {
    let globals = match template.get("Globals") {
        Some(g) => parse(g).map_err(Error::document)?,
        None => Vec::new(),
    };
    let ids: Vec<String> = sam_resource_types(template)?;
    let resources = template
        .get_mut("Resources")
        .and_then(Value::as_object_mut)
        .expect("validated by the parser");
    for id in ids {
        let res = resources
            .get_mut(&id)
            .and_then(Value::as_object_mut)
            .unwrap();
        let rtype = res["Type"].as_str().unwrap_or_default().to_owned();
        let props = res
            .get("Properties")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        let merged = match globals.iter().find(|(t, _)| *t == rtype) {
            None => props,
            Some((_, gp)) => {
                let ignore = res.get("IgnoreGlobals").cloned();
                let mut cx = MergeCx {
                    py27: api.http_is_converted(&id),
                    copies: api.http_deepcopies(&id),
                    ..MergeCx::default()
                };
                let merged = match template_globals(&id, gp, ignore.as_ref())
                    .map_err(Error::document)?
                {
                    Some(gp) => gp.do_merge(&Value::Object(gp.props.clone()), &props, "", &mut cx),
                    None => gp.do_merge(&Value::Object(gp.props.clone()), &props, "", &mut cx),
                };
                api.http_globals_merged(&id, cx.plain);
                merged
            }
        };
        res.insert("Properties".into(), merged);
    }
    if let Some(t) = template.as_object_mut() {
        t.remove("Globals");
    }
    // shortcut: `Globals.fix_openapi_definitions` only touches AWS::Serverless::Api with
    // `__MANAGE_SWAGGER`; it is ported with the REST API item.
    Ok(())
}

/// `Globals.get_template_globals`: `Ok(None)` means "use them all".
fn template_globals(
    logical_id: &str,
    gp: &GlobalProperties,
    ignore: Option<&Value>,
) -> Result<Option<GlobalProperties>, Cause> {
    let Some(ignore) = ignore.filter(|v| crate::util::truthy(v)) else {
        return Ok(None);
    };
    match ignore {
        Value::String(s) if s == "*" => Ok(Some(GlobalProperties {
            props: Map::new(),
            schema: gp.schema.clone(),
        })),
        Value::Array(keys) => {
            let mut props = gp.props.clone();
            for key in keys {
                let k = key.as_str().unwrap_or_default();
                if key.as_str().is_none() || !props.contains_key(k) {
                    return Err(Cause::invalid_resource(
                        logical_id,
                        &format!(
                            "Resource {logical_id} has invalid resource attribute 'IgnoreGlobals' on item '{}'.",
                            crate::pyrepr::str_(key)
                        ),
                    ));
                }
                props.remove(k);
            }
            Ok(Some(GlobalProperties {
                props,
                schema: gp.schema.clone(),
            }))
        }
        _ => Err(Cause::invalid_resource(
            logical_id,
            &format!("Resource {logical_id} has invalid resource attribute 'IgnoreGlobals'."),
        )),
    }
}
