//! `DeploymentPreference` / CodeDeploy (upstream `model/preferences/*`,
//! `model/update_policy.py`, `model/codedeploy.py`).

use indexmap::IndexMap;
use sam_template::intrinsics::{is_intrinsic, is_intrinsic_if, is_intrinsic_no_value};
use serde_json::{json, Map, Value};

use crate::error::{Cause, TResult};
use crate::model::{tag_list, CfnResource};

const SERVICE_ROLE_ID: &str = "CodeDeployServiceRole";
const APPLICATION_ID: &str = "ServerlessDeploymentApplication";
const CONDITION_NAME: &str = "ServerlessCodeDeployCondition";
const PREDEFINED: &[&str] = &[
    "Canary10Percent5Minutes",
    "Canary10Percent10Minutes",
    "Canary10Percent15Minutes",
    "Canary10Percent30Minutes",
    "Linear10PercentEvery1Minute",
    "Linear10PercentEvery2Minutes",
    "Linear10PercentEvery3Minutes",
    "Linear10PercentEvery10Minutes",
    "AllAtOnce",
];

/// `DeploymentPreference` tuple.
#[derive(Debug, Clone, Default)]
pub struct DeploymentPreference {
    pub deployment_type: Option<Value>,
    pub pre_traffic_hook: Option<Value>,
    pub post_traffic_hook: Option<Value>,
    pub alarms: Option<Value>,
    pub enabled: bool,
    pub role: Option<Value>,
    pub trigger_configurations: Option<Value>,
    pub condition: Option<String>,
    pub tags: Option<Map<String, Value>>,
    pub propagate_tags: bool,
}

fn truthy(v: Option<&Value>) -> bool {
    crate::util::truthy_opt(v)
}

impl DeploymentPreference {
    /// `DeploymentPreference.from_dict`.
    fn from_dict(
        logical_id: &str,
        d: &Map<String, Value>,
        condition: Option<&Value>,
        tags: Option<&Value>,
        propagate_tags: bool,
    ) -> TResult<Self> {
        let enabled = d.get("Enabled").cloned().unwrap_or(Value::Bool(true));
        let enabled =
            !matches!(enabled.as_str(), Some("false" | "False")) && crate::util::truthy(&enabled);
        if !enabled {
            return Ok(DeploymentPreference::default());
        }
        let Some(t) = d.get("Type") else {
            return Err(Cause::invalid_resource(
                logical_id,
                "'DeploymentPreference' is missing required Property 'Type'",
            )
            .into());
        };
        let hooks = d.get("Hooks").cloned().unwrap_or_else(|| json!({}));
        let Some(hooks) = hooks.as_object() else {
            return Err(Cause::invalid_resource(
                logical_id,
                "'Hooks' property of 'DeploymentPreference' must be a dictionary",
            )
            .into());
        };
        let passthrough = truthy(d.get("PassthroughCondition"));
        Ok(DeploymentPreference {
            deployment_type: Some(t.clone()),
            pre_traffic_hook: hooks.get("PreTraffic").cloned(),
            post_traffic_hook: hooks.get("PostTraffic").cloned(),
            alarms: d.get("Alarms").cloned(),
            enabled: true,
            role: d.get("Role").cloned(),
            trigger_configurations: d.get("TriggerConfigurations").cloned(),
            condition: if passthrough {
                condition.map(crate::pyrepr::str_)
            } else {
                None
            },
            tags: match (propagate_tags, tags) {
                (true, Some(Value::Object(t))) if !t.is_empty() => Some(t.clone()),
                _ => None,
            },
            propagate_tags,
        })
    }
}

/// `DeploymentPreferenceCollection`.
#[derive(Debug, Default)]
pub struct DeploymentPreferenceCollection {
    prefs: IndexMap<String, DeploymentPreference>,
}

impl DeploymentPreferenceCollection {
    pub fn add(
        &mut self,
        logical_id: &str,
        d: &Map<String, Value>,
        condition: Option<&Value>,
        tags: Option<&Value>,
        propagate_tags: bool,
    ) -> TResult<()> {
        let p = DeploymentPreference::from_dict(logical_id, d, condition, tags, propagate_tags)?;
        self.prefs.insert(logical_id.to_owned(), p);
        Ok(())
    }

    pub fn get(&self, logical_id: &str) -> Option<&DeploymentPreference> {
        self.prefs.get(logical_id)
    }

    pub fn any_enabled(&self) -> bool {
        self.prefs.values().any(|p| p.enabled)
    }

    pub fn can_skip_service_role(&self) -> bool {
        self.prefs
            .values()
            .all(|p| truthy(p.role.as_ref()) || !p.enabled)
    }

    pub fn needs_resource_condition(&self) -> bool {
        !self.prefs.is_empty()
            && !self
                .prefs
                .values()
                .any(|p| p.condition.is_none() && p.enabled)
    }

    fn all_conditions(&self) -> Vec<String> {
        let mut v: Vec<String> = Vec::new();
        for c in self.prefs.values().filter_map(|p| p.condition.clone()) {
            if !v.contains(&c) {
                v.push(c);
            }
        }
        v
    }

    /// `create_aggregate_deployment_condition` (`make_combined_condition`).
    pub fn aggregate_deployment_condition(&self) -> Option<Map<String, Value>> {
        make_combined_condition(self.all_conditions(), CONDITION_NAME)
    }

    pub fn enabled_logical_ids(&self) -> Vec<String> {
        self.prefs
            .iter()
            .filter(|(_, p)| p.enabled)
            .map(|(k, _)| k.clone())
            .collect()
    }

    fn merged_tags(&self) -> Map<String, Value> {
        let mut m = Map::new();
        for p in self.prefs.values() {
            if let (true, true, Some(t)) = (p.enabled, p.propagate_tags, &p.tags) {
                m.extend(t.clone());
            }
        }
        m
    }

    fn shared_condition(&self) -> Option<String> {
        if !self.needs_resource_condition() {
            return None;
        }
        let c = self.all_conditions();
        Some(if c.len() <= 1 {
            c.into_iter().next().unwrap_or_default()
        } else {
            CONDITION_NAME.into()
        })
    }

    pub fn codedeploy_application(&self) -> CfnResource {
        let mut r = CfnResource::new(APPLICATION_ID, "AWS::CodeDeploy::Application");
        r.set("ComputePlatform", Value::from("Lambda"));
        let tags = self.merged_tags();
        if !tags.is_empty() {
            r.set("Tags", Value::Array(tag_list(Some(&tags))));
        }
        if let Some(c) = self.shared_condition() {
            r.set_attribute("Condition", Value::from(c));
        }
        r
    }

    pub fn codedeploy_iam_role(&self, partition: &str) -> CfnResource {
        let mut r = CfnResource::new(SERVICE_ROLE_ID, "AWS::IAM::Role");
        r.set(
            "AssumeRolePolicyDocument",
            crate::policies::docs::assume_role_for("codedeploy.amazonaws.com"),
        );
        let policy = if matches!(partition, "aws-iso" | "aws-iso-b") {
            "service-role/AWSCodeDeployRoleForLambdaLimited"
        } else {
            "service-role/AWSCodeDeployRoleForLambda"
        };
        r.set(
            "ManagedPolicyArns",
            json!([format!("arn:{partition}:iam::aws:policy/{policy}")]),
        );
        if let Some(c) = self.shared_condition() {
            r.set_attribute("Condition", Value::from(c));
        }
        let tags = self.merged_tags();
        if !tags.is_empty() {
            r.set("Tags", Value::Array(tag_list(Some(&tags))));
        }
        r
    }

    pub fn deployment_group(&self, function_logical_id: &str) -> TResult<CfnResource> {
        let p = &self.prefs[function_logical_id];
        let mut g = CfnResource::new(
            format!("{function_logical_id}DeploymentGroup"),
            "AWS::CodeDeploy::DeploymentGroup",
        );
        let alarms = convert_alarms(p.alarms.as_ref())
            .map_err(|m| Cause::invalid_resource(function_logical_id, m))?;
        g.set("AlarmConfiguration", alarms);
        g.set("ApplicationName", json!({"Ref": APPLICATION_ID}));
        g.set(
            "AutoRollbackConfiguration",
            json!({"Enabled": true, "Events": ["DEPLOYMENT_FAILURE", "DEPLOYMENT_STOP_ON_ALARM", "DEPLOYMENT_STOP_ON_REQUEST"]}),
        );
        g.set(
            "DeploymentConfigName",
            p.deployment_type
                .clone()
                .map(|t| replace_deployment_types(t, None)),
        );
        g.set(
            "DeploymentStyle",
            json!({"DeploymentType": "BLUE_GREEN", "DeploymentOption": "WITH_TRAFFIC_CONTROL"}),
        );
        g.set(
            "ServiceRoleArn",
            json!({"Fn::GetAtt": [SERVICE_ROLE_ID, "Arn"]}),
        );
        if truthy(p.role.as_ref()) {
            g.set("ServiceRoleArn", p.role.clone());
        }
        if truthy(p.trigger_configurations.as_ref()) {
            g.set("TriggerConfigurations", p.trigger_configurations.clone());
        }
        if let Some(t) = &p.tags {
            g.set("Tags", Value::Array(tag_list(Some(t))));
        }
        if let Some(c) = &p.condition {
            g.set_attribute("Condition", Value::from(c.clone()));
        }
        Ok(g)
    }

    /// `update_policy(function_logical_id).to_dict()`.
    pub fn update_policy(&self, function_logical_id: &str) -> Value {
        let p = &self.prefs[function_logical_id];
        let mut m = Map::new();
        m.insert("ApplicationName".into(), json!({"Ref": APPLICATION_ID}));
        m.insert(
            "DeploymentGroupName".into(),
            json!({"Ref": format!("{function_logical_id}DeploymentGroup")}),
        );
        let none = json!({"Ref": null});
        for (k, v) in [
            ("BeforeAllowTrafficHook", &p.pre_traffic_hook),
            ("AfterAllowTrafficHook", &p.post_traffic_hook),
        ] {
            if let Some(v) = v.as_ref().filter(|v| !v.is_null() && **v != none) {
                m.insert(k.into(), v.clone());
            }
        }
        json!({ "CodeDeployLambdaAliasUpdate": m })
    }
}

fn convert_alarms(alarms: Option<&Value>) -> Result<Option<Value>, &'static str> {
    let Some(a) = alarms.filter(|a| crate::util::truthy(a)) else {
        return Ok(None);
    };
    if is_intrinsic_no_value(a) {
        return Ok(None);
    }
    if is_intrinsic_if(a) {
        let mut a = a.clone();
        let items = a["Fn::If"]
            .as_array_mut()
            .filter(|i| i.len() == 3)
            .ok_or("Fn::If requires 3 arguments")?;
        items[1] = build_alarms(&items[1])?;
        items[2] = build_alarms(&items[2])?;
        return Ok(Some(a));
    }
    build_alarms(a).map(Some)
}

fn build_alarms(alarms: &Value) -> Result<Value, &'static str> {
    let Some(list) = alarms.as_array() else {
        return Err("Alarms must be a list");
    };
    if list.is_empty() || is_intrinsic_no_value(&list[0]) {
        return Ok(json!({}));
    }
    Ok(
        json!({"Enabled": true, "Alarms": list.iter().map(|a| json!({"Name": a})).collect::<Vec<_>>()}),
    )
}

fn replace_deployment_types(v: Value, key: Option<&str>) -> Value {
    match v {
        Value::Array(a) => Value::Array(
            a.into_iter()
                .map(|x| replace_deployment_types(x, None))
                .collect(),
        ),
        v if is_intrinsic(&v) => {
            let Value::Object(m) = v else { unreachable!() };
            Value::Object(
                m.into_iter()
                    .map(|(k, x)| {
                        let r = replace_deployment_types(x, Some(&k));
                        (k, r)
                    })
                    .collect(),
            )
        }
        Value::String(s) if PREDEFINED.contains(&s.as_str()) => {
            if key == Some("Fn::Sub") {
                json!(["CodeDeployDefault.Lambda${ConfigName}", {"ConfigName": s}])
            } else {
                json!({"Fn::Sub": ["CodeDeployDefault.Lambda${ConfigName}", {"ConfigName": s}]})
            }
        }
        other => other,
    }
}

/// `make_combined_condition`.
pub fn make_combined_condition(mut list: Vec<String>, name: &str) -> Option<Map<String, Value>> {
    if list.len() < 2 {
        return None;
    }
    let max = 10;
    let mut out = Map::new();
    let mut n = 1 + (list.len() - 2) / (max - 1) - 1;
    while list.len() > 1 {
        let mut new_name = name.to_owned();
        if n > 0 {
            new_name = format!("{name}{n}");
            n -= 1;
        }
        let take: Vec<String> = list.iter().take(max).cloned().collect();
        list = list.into_iter().skip(max).collect();
        list.push(new_name.clone());
        out.insert(
            new_name,
            json!({"Fn::Or": take.iter().map(|c| json!({"Condition": c})).collect::<Vec<_>>()}),
        );
    }
    Some(out)
}
