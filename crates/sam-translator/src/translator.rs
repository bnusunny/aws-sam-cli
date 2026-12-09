//! The translate pipeline (upstream `translator/translator.py::Translator.translate`,
//! `parser/parser.py`, `sdk/parameter.py`, `translator/verify_logical_id.py`,
//! `utils/actions.py::ResolveDependsOn`).

use std::collections::BTreeMap;

use indexmap::IndexMap;
use serde_json::{Map, Value};

use crate::deployment_preference::DeploymentPreferenceCollection;
use crate::error::{Cause, Error, InvalidDocument, TResult};
use crate::intrinsics::{IntrinsicsResolver, SupportedResourceReferences};
use crate::model::CfnResource;
use crate::plugins;
use crate::resources::{self, ResourceKind};
use crate::{FeatureToggle, TransformContext};

/// Everything a resource translator can read or change while the template is being
/// translated (upstream passes these as `to_cloudformation(**kwargs)`).
pub struct Ctx<'a> {
    pub tctx: &'a TransformContext<'a>,
    /// `ArnGenerator.get_partition_name()` for the transform's region.
    pub partition: &'static str,
    pub region: String,
    /// The input template after the before-transform plugins (`sam_template`). Event
    /// sources read and mutate linked resources here (S3 buckets, Cognito pools, ...).
    /// Private: every write names the resource it changes ([`Ctx::sam_resource_mut`]).
    sam_template: Value,
    /// The template being produced (`template`): translated resources replace SAM ones
    /// in its `Resources`; `Conditions` gains generated conditions.
    pub template: Value,
    pub intrinsics: IntrinsicsResolver,
    pub mappings: IntrinsicsResolver,
    pub deployment_preferences: DeploymentPreferenceCollection,
    pub serverless_app: resources::application::ServerlessAppPlugin,
    /// Per-transform API state: Py mirrors of `AWS::Serverless::Api` properties,
    /// `shared_api_usage_plan` and `route53_record_set_groups`.
    pub api: resources::api_state::State,
    managed_policies: Option<BTreeMap<String, String>>,
}

impl<'a> Ctx<'a> {
    pub fn feature_toggle(&self) -> &dyn FeatureToggle {
        self.tctx.feature_toggle
    }

    /// The caller's managed-policy map, loaded once (`@cache get_managed_policy_map`).
    pub fn loaded_managed_policies(&mut self) -> &BTreeMap<String, String> {
        if self.managed_policies.is_none() {
            self.managed_policies = Some(self.tctx.managed_policies.load().unwrap_or_default());
        }
        self.managed_policies.as_ref().unwrap()
    }

    /// `kwargs["conditions"]`: the output template's `Conditions` (created on first write).
    /// A non-map `Conditions` is a template error (upstream crashes with a `TypeError`).
    pub fn conditions_mut(&mut self) -> TResult<&mut Map<String, Value>> {
        let t = self.template.as_object_mut().expect("template is a map");
        t.entry("Conditions")
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .ok_or_else(|| template_error("'Conditions' section must be a map."))
    }

    /// `ResourceResolver.get_resource_by_logical_id` over the output template.
    pub fn output_resource(&self, logical_id: &str) -> Option<&Value> {
        self.template.get("Resources")?.get(logical_id)
    }

    /// `sam_template["Resources"]`.
    pub fn sam_resources(&self) -> &Map<String, Value> {
        self.sam_template["Resources"]
            .as_object()
            .expect("validated")
    }

    /// `AWS::Serverless::Api` Properties with provenance ([`resources::api_state::State::load`]).
    pub fn load_api(&self, id: &str) -> resources::pyval::Py {
        self.api.load(self.sam_resources(), id)
    }

    /// Write an API's Properties back to the SAM template and its mirror.
    pub fn store_api(&mut self, id: &str, props: resources::pyval::Py) {
        let resources = self.sam_template["Resources"]
            .as_object_mut()
            .expect("validated");
        self.api.store(resources, id, props);
    }

    /// `sam_template`, read-only.
    pub fn sam_template(&self) -> &Value {
        &self.sam_template
    }

    /// `sam_template["Resources"][id]`, to change it (an API's mirror is then no longer
    /// known to match it: [`resources::api_state::State::written`]).
    pub fn sam_resource_mut(&mut self, id: &str) -> Option<&mut Value> {
        self.api.written(id);
        self.sam_template["Resources"]
            .as_object_mut()
            .expect("validated")
            .get_mut(id)
    }
}

fn template_error(msg: &str) -> Error {
    Error::document(Cause::invalid_template(msg))
}

/// `Parser.validate_datatypes`.
fn validate_datatypes(t: &Value) -> TResult<()> {
    let resources = t.get("Resources").and_then(Value::as_object);
    let Some(resources) = resources.filter(|r| !r.is_empty() && t.is_object()) else {
        return Err(template_error("'Resources' section is required"));
    };
    if !resources.values().all(Value::is_object) {
        return Err(template_error(
            "All 'Resources' must be Objects. If you're using YAML, this may be an indentation issue.",
        ));
    }
    for id in resources::sam_resource_types(t)? {
        let props = match resources[&id].get("Properties") {
            None => Some(Value::Object(Map::new())),
            Some(p) => Some(p.clone()),
        };
        if !props.as_ref().is_some_and(Value::is_object) {
            return Err(Error::document(Cause::attribute_type(
                &id,
                "Properties",
                Some("map"),
            )));
        }
    }
    Ok(())
}

/// `SamParameterValues`: user values, then `Default`s, then pseudo parameters.
fn parameter_values(
    t: &Value,
    user: &Map<String, Value>,
    region: &str,
    partition: &str,
) -> Map<String, Value> {
    let mut p = user.clone();
    if let Some(defs) = t.get("Parameters").and_then(Value::as_object) {
        for (name, def) in defs {
            if let Some(d) = def.as_object().and_then(|d| d.get("Default")) {
                p.entry(name.clone()).or_insert_with(|| d.clone());
            }
        }
    }
    p.entry("AWS::Region")
        .or_insert_with(|| Value::from(region));
    p.entry("AWS::Partition")
        .or_insert_with(|| Value::from(partition));
    p
}

/// `translate/verify_logical_id.py::do_not_verify`.
fn may_replace(generated_type: &str, existing_type: &str) -> bool {
    let allowed: &[&str] = match generated_type {
        "AWS::Lambda::Function" => &["AWS::Serverless::Function"],
        "AWS::Lambda::WebFunction" => &["AWS::Serverless::WebFunction"],
        "AWS::Lambda::LayerVersion" => &["AWS::Serverless::LayerVersion"],
        "AWS::Lambda::CapacityProvider" => &["AWS::Serverless::CapacityProvider"],
        "AWS::Lambda::MicrovmImage" => &["AWS::Serverless::MicrovmImage"],
        "AWS::Lambda::NetworkConnector" => &["AWS::Serverless::NetworkConnector"],
        "AWS::ApiGateway::RestApi" => &["AWS::Serverless::Api"],
        "AWS::ApiGatewayV2::Api" => &["AWS::Serverless::HttpApi", "AWS::Serverless::WebSocketApi"],
        "AWS::S3::Bucket" => &["AWS::S3::Bucket"],
        "AWS::SNS::Topic" => &["AWS::SNS::Topic"],
        "AWS::DynamoDB::Table" => &["AWS::Serverless::SimpleTable"],
        "AWS::CloudFormation::Stack" => &["AWS::Serverless::Application"],
        "AWS::Cognito::UserPool" => &["AWS::Cognito::UserPool"],
        "AWS::ApiGateway::DomainName" => &["AWS::ApiGateway::DomainName"],
        "AWS::ApiGateway::BasePathMapping" => &["AWS::ApiGateway::BasePathMapping"],
        "AWS::ApiGateway::DomainNameV2" => &["AWS::ApiGateway::DomainNameV2"],
        "AWS::ApiGateway::BasePathMappingV2" => &["AWS::ApiGateway::BasePathMappingV2"],
        "AWS::StepFunctions::StateMachine" => &["AWS::Serverless::StateMachine"],
        "AWS::AppSync::GraphQLApi" => &["AWS::Serverless::GraphQLApi"],
        _ => return false,
    };
    // `in` on a str is a substring test upstream; types never nest, so equality suffices.
    allowed.contains(&existing_type)
}

fn verify_unique_logical_id(r: &CfnResource, existing: &Map<String, Value>) -> bool {
    match existing.get(&r.logical_id) {
        None => true,
        Some(e) => may_replace(
            &r.resource_type,
            e.get("Type").and_then(Value::as_str).unwrap_or(""),
        ),
    }
}

/// `CODEDEPLOY_SERVICE_ROLE_SOURCE`.
const CODEDEPLOY_SERVICE_ROLE_SOURCE: &str = "AWS::CodeDeploy::ServiceRole";

/// `GeneratedLogicalIdTracker` (IAM roles only).
#[derive(Default)]
struct GeneratedIds(IndexMap<String, String>);

impl GeneratedIds {
    fn record(&mut self, r: &CfnResource, source: &str) -> Option<String> {
        if r.resource_type != "AWS::IAM::Role" {
            return None;
        }
        let existing = self
            .0
            .entry(r.logical_id.clone())
            .or_insert_with(|| source.to_owned());
        (existing != source).then(|| existing.clone())
    }
}

/// `_get_resources_to_iterate`.
fn resources_to_iterate(t: &Value) -> Vec<(String, &'static ResourceKind)> {
    let mut buckets: [Vec<(String, &'static ResourceKind)>; 6] = Default::default();
    for (id, r) in t["Resources"].as_object().unwrap() {
        let Some(ty) = r.get("Type").and_then(Value::as_str) else {
            continue;
        };
        let Some(kind) = resources::lookup(ty) else {
            continue;
        };
        let b = match ty {
            "AWS::Serverless::Function" => 0,
            "AWS::Serverless::WebFunction" => 1,
            "AWS::Serverless::StateMachine" => 2,
            "AWS::Serverless::Api"
            | "AWS::Serverless::HttpApi"
            | "AWS::Serverless::WebSocketApi" => 3,
            "AWS::Serverless::Connector" => 5,
            _ => 4,
        };
        buckets[b].push((id.clone(), kind));
    }
    buckets.into_iter().flatten().collect()
}

/// `ResolveDependsOn` over the whole template.
fn resolve_depends_on(v: &mut Value, changed: &IndexMap<String, String>) {
    match v {
        Value::Object(m) => {
            if let Some(d) = m.get_mut("DependsOn") {
                for (old, new) in changed {
                    match d {
                        Value::Array(items) => {
                            for i in items.iter_mut() {
                                if i.as_str() == Some(old) {
                                    *i = Value::from(new.clone());
                                }
                            }
                        }
                        Value::String(s) if s == old => *s = new.clone(),
                        _ => {}
                    }
                }
            }
            for (_, c) in m.iter_mut() {
                resolve_depends_on(c, changed);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|c| resolve_depends_on(c, changed)),
        _ => {}
    }
}

/// `Translator.translate`.
pub fn translate(
    mut sam_template: Value,
    user_parameters: &Map<String, Value>,
    tctx: &TransformContext<'_>,
) -> TResult<Value> {
    let region = tctx.aws.region().unwrap_or_default().to_owned();
    if region.is_empty() {
        return Err(Error::NotImplemented("AWS Region cannot be found".into()));
    }
    let partition = sam_common::aws::partition::region_to_partition(&region);
    let params = parameter_values(&sam_template, user_parameters, &region, partition);

    // `transform()`: `to_py27_compatible_template` (which validates first), before the
    // translator. Every plugin, ServerlessAppPlugin included, then iterates the Resources
    // `Py27Dict` in Python 2.7 order.
    validate_datatypes(&sam_template)?;
    let mut api = resources::api_state::State::default();
    resources::api_plugins::to_py27_compatible_template(&mut sam_template, &mut api);
    // Parser.parse: validation (done above), then the before-transform-template plugins.
    let serverless_app = resources::application::ServerlessAppPlugin::before_transform_template(
        &mut sam_template,
        &params,
        &region,
        tctx.sar,
    )?;
    plugins::before_transform_template(&mut sam_template, &params, &mut api)?;
    let embedded_connector_errors =
        resources::connector::expand_embedded_connectors(&mut sam_template, &mut api)?;

    let mut template = sam_template.clone();
    let mappings = template
        .get("Mappings")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let Value::Object(mappings) = mappings else {
        return Err(template_error(
            "'Mappings' or 'Parameters' is either null or not a valid dictionary.",
        ));
    };
    if let Some(t) = template.as_object_mut() {
        t.remove("Transform");
    }
    let order = resources_to_iterate(&sam_template);
    // From here on `Ctx` owns the SAM template, and its only writers are `store_api` and
    // `sam_resource_mut`, which reports the id.
    api.track_writes(true);
    let mut ctx = Ctx {
        tctx,
        partition,
        region,
        sam_template,
        template: std::mem::take(&mut template),
        intrinsics: IntrinsicsResolver::new(params),
        mappings: IntrinsicsResolver::mappings(mappings),
        deployment_preferences: DeploymentPreferenceCollection::default(),
        serverless_app,
        api,
        managed_policies: None,
    };

    let mut errors: Vec<Cause> = embedded_connector_errors;
    let mut refs = SupportedResourceReferences::default();
    let mut changed_ids: IndexMap<String, String> = IndexMap::new();
    let mut generated = GeneratedIds::default();
    for (logical_id, kind) in order {
        let resource_dict = ctx.sam_resources()[&logical_id].clone();
        let result = (|| -> TResult<(String, Vec<CfnResource>)> {
            let mut parsed = resources::from_dict(&logical_id, kind, &mut ctx)?;
            let translated = (kind.translate)(&mut parsed, &mut ctx)?;
            Ok((parsed.logical_id, translated))
        })();
        match result {
            Ok((new_id, translated)) => {
                for (prop, cfn_type) in kind.referable {
                    // `{resource_type: logical_id}`: the last resource of a type wins.
                    if let Some(r) = translated
                        .iter()
                        .rev()
                        .find(|r| r.resource_type == *cfn_type)
                    {
                        refs.add(&logical_id, prop, &r.logical_id);
                    }
                }
                if new_id != logical_id {
                    changed_ids.insert(logical_id.clone(), new_id);
                }
                let out = ctx.template["Resources"].as_object_mut().unwrap();
                out.shift_remove(&logical_id);
                for r in translated {
                    if let Some(conflict) = generated.record(&r, &logical_id) {
                        errors.push(Cause::duplicate_logical_id(
                            &logical_id,
                            &r.logical_id,
                            &r.resource_type,
                            Some(&conflict),
                        ));
                    } else if verify_unique_logical_id(&r, ctx.sam_resources()) {
                        let mut v = r.to_value();
                        let out = ctx.template["Resources"].as_object_mut().unwrap();
                        if tctx.passthrough_metadata && !out.contains_key(&r.logical_id) {
                            if let Some(md) = resource_dict
                                .get("Metadata")
                                .filter(|m| crate::util::truthy(m))
                            {
                                v["Metadata"] = md.clone();
                            }
                        }
                        out.insert(r.logical_id.clone(), v);
                    } else {
                        errors.push(Cause::duplicate_logical_id(
                            &logical_id,
                            &r.logical_id,
                            &r.resource_type,
                            None,
                        ));
                    }
                }
            }
            Err(Error::Cause(c)) => errors.push(c),
            Err(e) => return Err(e),
        }
    }

    if ctx.deployment_preferences.any_enabled() {
        let app = ctx.deployment_preferences.codedeploy_application();
        let out = ctx.template["Resources"].as_object_mut().unwrap();
        out.insert(app.logical_id.clone(), app.to_value());
        if ctx.deployment_preferences.needs_resource_condition() {
            if let Some(conds) = ctx.deployment_preferences.aggregate_deployment_condition() {
                if let Some(Value::Object(c)) = ctx.template.get_mut("Conditions") {
                    c.extend(conds);
                }
            }
        }
        if !ctx.deployment_preferences.can_skip_service_role() {
            let role = ctx
                .deployment_preferences
                .codedeploy_iam_role(ctx.partition);
            if let Some(conflict) = generated.record(&role, CODEDEPLOY_SERVICE_ROLE_SOURCE) {
                errors.push(Cause::invalid_resource(
                    &conflict,
                    &format!(
                        "It generates an IAM role with id [{}], which is reserved for the CodeDeploy service role generated for DeploymentPreference. Please use a different id for this resource.",
                        role.logical_id
                    ),
                ));
            } else {
                let out = ctx.template["Resources"].as_object_mut().unwrap();
                out.insert(role.logical_id.clone(), role.to_value());
            }
        }
        for id in ctx.deployment_preferences.enabled_logical_ids() {
            match ctx.deployment_preferences.deployment_group(&id) {
                Ok(g) => {
                    let out = ctx.template["Resources"].as_object_mut().unwrap();
                    out.insert(g.logical_id.clone(), g.to_value());
                }
                Err(Error::Cause(c)) => errors.push(c),
                Err(e) => return Err(e),
            }
        }
    }

    plugins::after_transform_template(&mut ctx.template)?;
    match ctx.serverless_app.after_transform_template(tctx.sar) {
        Err(Error::Cause(c)) => errors.push(c),
        r => r?,
    }

    if !errors.is_empty() {
        return Err(Error::Document(InvalidDocument::new(errors)));
    }
    let mut template = ctx.template;
    resolve_depends_on(&mut template, &changed_ids);
    IntrinsicsResolver::resolve_sam_resource_id_refs(&mut template, &changed_ids)?;
    IntrinsicsResolver::resolve_sam_resource_refs(&mut template, &refs)?;
    Ok(template)
}
