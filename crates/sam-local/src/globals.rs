//! `Globals` merge for `AWS::Serverless::Function`, as the SAM translator's `GlobalsPlugin`
//! does when `SamTranslatorWrapper.run_plugins` runs it for the CLI providers.
//!
//! shortcut: only the Function section is merged (the providers here only read functions and
//! layers; layers have no Globals). Api/HttpApi/SimpleTable/StateMachine globals are left to
//! the translator. Upgrade when `start-api` needs Api globals.

use serde_json::{Map, Value};

/// Properties `Globals.Function` may set (samtranslator `Globals.supported_properties`).
const FUNCTION_PROPERTIES: &[&str] = &[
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
];

fn is_intrinsic(v: &Value) -> bool {
    sam_template::intrinsics::is_intrinsic(v)
}

#[derive(PartialEq)]
enum Token {
    Primitive,
    Dict,
    List,
}

fn token(v: &Value) -> Token {
    match v {
        Value::Object(_) if is_intrinsic(v) => Token::Primitive,
        Value::Object(_) => Token::Dict,
        Value::Array(_) => Token::List,
        _ => Token::Primitive,
    }
}

/// `GlobalProperties._do_merge`: different kinds or primitives -> local; dicts merge
/// recursively; lists concatenate global + local, except `Architectures` which is replaced.
pub(crate) fn merge(global: &Value, local: &Value, path: &str) -> Value {
    let (tg, tl) = (token(global), token(local));
    if tg != tl || tg == Token::Primitive {
        return local.clone();
    }
    match (global, local) {
        (Value::Object(g), Value::Object(l)) => {
            let mut out = g.clone();
            for (k, lv) in l {
                let child = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                let v = match out.get(k) {
                    Some(gv) => merge(gv, lv, &child),
                    None => lv.clone(),
                };
                out.insert(k.clone(), v);
            }
            Value::Object(out)
        }
        (Value::Array(g), Value::Array(l)) => {
            if path == "Architectures" {
                return local.clone();
            }
            Value::Array(g.iter().chain(l.iter()).cloned().collect())
        }
        _ => local.clone(),
    }
}

/// Merge `Globals.Function` into every `AWS::Serverless::Function` (honouring
/// `IgnoreGlobals`) and drop the `Globals` section. Unknown global keys are ignored here
/// (the translator reports them); invalid shapes are left for the translator too.
pub fn apply(template: &mut Value) {
    let Some(obj) = template.as_object_mut() else {
        return;
    };
    let globals = obj.remove("Globals");
    let Some(Value::Object(fg)) = globals.as_ref().and_then(|g| g.get("Function")) else {
        return;
    };
    let fg: Map<String, Value> = fg
        .iter()
        .filter(|(k, _)| FUNCTION_PROPERTIES.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let Some(Value::Object(resources)) = obj.get_mut("Resources") else {
        return;
    };
    for res in resources.values_mut() {
        let Some(r) = res.as_object_mut() else {
            continue;
        };
        if r.get("Type").and_then(Value::as_str) != Some("AWS::Serverless::Function") {
            continue;
        }
        let mut g = fg.clone();
        match r.get("IgnoreGlobals") {
            Some(Value::String(s)) if s == "*" => continue,
            Some(Value::Array(keys)) => {
                for k in keys.iter().filter_map(Value::as_str) {
                    g.remove(k);
                }
            }
            _ => {}
        }
        let local = r
            .get("Properties")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        r.insert("Properties".into(), merge(&Value::Object(g), &local, ""));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merges_like_globals_plugin() {
        let mut t = json!({
            "Globals": {"Function": {"Runtime": "python3.13", "Timeout": 5, "Layers": ["a"],
                "Environment": {"Variables": {"A": "1", "B": "2"}}, "Architectures": ["x86_64"],
                "Handler": {"Ref": "H"}}},
            "Resources": {
                "F": {"Type": "AWS::Serverless::Function", "Properties": {
                    "Timeout": 10, "Layers": ["b"], "Environment": {"Variables": {"B": "3"}},
                    "Architectures": ["arm64"], "Handler": {"Fn::Sub": "x"}}},
                "G": {"Type": "AWS::Serverless::Function", "IgnoreGlobals": ["Timeout"]},
                "H": {"Type": "AWS::Serverless::Function", "IgnoreGlobals": "*", "Properties": {}},
                "Q": {"Type": "AWS::SQS::Queue"}
            }
        });
        apply(&mut t);
        assert!(t.get("Globals").is_none());
        let f = &t["Resources"]["F"]["Properties"];
        assert_eq!(f["Runtime"], "python3.13");
        assert_eq!(f["Timeout"], 10);
        assert_eq!(f["Layers"], json!(["a", "b"]));
        assert_eq!(f["Environment"]["Variables"], json!({"A": "1", "B": "3"}));
        assert_eq!(f["Architectures"], json!(["arm64"]));
        assert_eq!(f["Handler"], json!({"Fn::Sub": "x"}));
        let g = &t["Resources"]["G"]["Properties"];
        assert!(g.get("Timeout").is_none());
        assert_eq!(g["Runtime"], "python3.13");
        assert_eq!(t["Resources"]["H"]["Properties"], json!({}));
        assert!(t["Resources"]["Q"].get("Properties").is_none());
    }
}
