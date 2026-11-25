//! `AWS::Serverless::Application` (upstream `model/sam_resources.py::SamApplication`) and
//! its plugin, `plugins/application/serverless_app_plugin.py::ServerlessAppPlugin`.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use sam_common::aws::sar::{SarError, ServerlessRepo};
use serde_json::{Map, Value};

use crate::error::{Cause, Error, TResult};
use crate::intrinsics::IntrinsicsResolver;
use crate::model::{expect, expect_some, prop, At, CfnResource, Expected, Parsed, PropSpec, V};
use crate::pyrepr;
use crate::resources::common::{construct_tag_list, SAR_APP_KEY, SAR_SEMVER_KEY};
use crate::resources::ResourceKind;
use crate::translator::Ctx;
use crate::util::truthy;

const RESOURCE_TYPE: &str = "AWS::Serverless::Application";
const LOCATION: &str = "Location";
const APPLICATION_ID: &str = "ApplicationId";
const SEMANTIC_VERSION: &str = "SemanticVersion";
const TEMPLATE_URL: &str = "TemplateUrl";

static STR_OR_DICT: [V; 2] = [V::Str, V::Dict];
static STR_OR_DICT_V: V = V::OneOf(&STR_OR_DICT);

const PROPS: &[PropSpec] = &[
    prop(LOCATION, true, V::OneOf(&STR_OR_DICT)),
    prop(TEMPLATE_URL, false, V::Str),
    prop("Parameters", false, V::Dict),
    prop("NotificationARNs", false, V::ListOf(&STR_OR_DICT_V)),
    prop("Tags", false, V::Dict),
    prop("TimeoutInMinutes", false, V::Int),
];

pub static KIND: ResourceKind = ResourceKind {
    resource_type: RESOURCE_TYPE,
    validate_setattr: true,
    properties: PROPS,
    translate,
    referable: &[],
};

fn translate(p: &mut Parsed, _ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    let id = p.logical_id.clone();
    let mut s = CfnResource::with_attributes(
        &id,
        "AWS::CloudFormation::Stack",
        &p.passthrough_attributes(),
    );
    s.depends_on = p.depends_on.clone();
    s.set("Parameters", p.get("Parameters").cloned());
    s.set("NotificationARNs", p.get("NotificationARNs").cloned());
    // `_get_application_tags`
    let mut app_tags = Map::new();
    if let Some(Value::Object(loc)) = p.get(LOCATION) {
        if let Some(v) = loc.get(APPLICATION_ID).filter(|v| !v.is_null()) {
            app_tags.insert(SAR_APP_KEY.into(), v.clone());
        }
        if let Some(v) = loc.get(SEMANTIC_VERSION).filter(|v| !v.is_null()) {
            app_tags.insert(SAR_SEMVER_KEY.into(), v.clone());
        }
    }
    s.set(
        "Tags",
        construct_tag_list(&id, p.get("Tags"), Some(&app_tags))?,
    );
    s.set("TimeoutInMinutes", p.get("TimeoutInMinutes").cloned());
    let url = p
        .get(TEMPLATE_URL)
        .filter(|v| truthy(v))
        .cloned()
        .unwrap_or_else(|| Value::from(""));
    s.set("TemplateURL", url);
    Ok(vec![s])
}

// ---------------------------------------------------------------------------------------
// ServerlessAppPlugin

/// `RegionConfiguration.is_service_supported("serverlessrepo")`: botocore's endpoint data.
const SAR_REGIONS: &[&str] = &[
    "ap-east-1",
    "ap-northeast-1",
    "ap-northeast-2",
    "ap-south-1",
    "ap-southeast-1",
    "ap-southeast-2",
    "ca-central-1",
    "eu-central-1",
    "eu-north-1",
    "eu-west-1",
    "eu-west-2",
    "eu-west-3",
    "me-south-1",
    "sa-east-1",
    "us-east-1",
    "us-east-2",
    "us-west-1",
    "us-west-2",
    "cn-north-1",
    "cn-northwest-1",
    "us-gov-east-1",
    "us-gov-west-1",
];

static SSM_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{\{resolve:ssm:[a-zA-Z0-9_.\-/]+(:\d+)?\}\}").unwrap());

/// What `_applications[key]` holds.
#[derive(Debug, Clone)]
enum App {
    /// An intrinsic ApplicationId / SemanticVersion (`False`).
    Unresolved,
    TemplateUrl(Value),
    Failed(Cause),
}

/// Plugin state shared by its three hooks.
#[derive(Default)]
pub struct ServerlessAppPlugin {
    applications: HashMap<(String, String), App>,
    in_progress: Vec<(Value, Value)>,
    total_wait: u64,
}

/// `_make_app_key`: `json.dumps(value, default=str)` of both halves.
fn app_key(app_id: &Value, semver: &Value) -> (String, String) {
    (app_id.to_string(), semver.to_string())
}

fn resource_err(id: &str, msg: &str) -> Error {
    Cause::invalid_resource(id, msg).into()
}

/// `_sar_service_call`: AccessDenied / NotFound become resource errors.
fn sar_call(
    id: &str,
    r: Result<Map<String, Value>, SarError>,
) -> Result<Map<String, Value>, Result<Error, SarError>> {
    match r {
        Ok(m) => Ok(m),
        Err(SarError::Client { code, message })
            if code == "AccessDeniedException" || code == "NotFoundException" =>
        {
            Err(Ok(resource_err(id, &message)))
        }
        Err(e) => Err(Err(e)),
    }
}

/// A SAR error upstream lets escape (a botocore `ClientError`).
// shortcut: upstream crashes with the raw ClientError; sam-rs reports it as a resource
// error on the application. Upgrade if callers need to tell the two apart.
fn client_error(id: &str, e: &SarError) -> Error {
    resource_err(id, &e.to_string())
}

impl ServerlessAppPlugin {
    /// `on_before_transform_template`.
    pub fn before_transform_template(
        template: &mut Value,
        parameters: &Map<String, Value>,
        region: &str,
        sar: &dyn ServerlessRepo,
    ) -> TResult<Self> {
        let mut me = Self::default();
        let mappings = match template.get("Mappings") {
            Some(Value::Object(m)) => m.clone(),
            _ => Map::new(),
        };
        let resolvers = [
            IntrinsicsResolver::new(parameters.clone()),
            IntrinsicsResolver::mappings(mappings),
        ];
        let ids = crate::resources::sam_resource_types(template)?;
        let Some(resources) = template.get_mut("Resources").and_then(Value::as_object_mut) else {
            return Ok(me);
        };
        for logical_id in ids {
            let r = &mut resources[&logical_id];
            if r.get("Type").and_then(Value::as_str) != Some(RESOURCE_TYPE) {
                continue;
            }
            // `_can_process_application`
            let Some(Value::Object(loc)) =
                r.get_mut("Properties").and_then(|p| p.get_mut(LOCATION))
            else {
                continue;
            };
            if loc.get(APPLICATION_ID).is_none_or(Value::is_null)
                || loc.get(SEMANTIC_VERSION).is_none_or(Value::is_null)
            {
                continue;
            }
            let mut resolve = |key: &str| -> TResult<Value> {
                let mut v = loc[key].clone();
                for r in &resolvers {
                    v = r.resolved(&v)?;
                }
                loc.insert(key.to_owned(), v.clone());
                Ok(v)
            };
            let app_id = resolve(APPLICATION_ID)?;
            let semver = resolve(SEMANTIC_VERSION)?;
            let key = app_key(&app_id, &semver);
            if app_id.is_object() || semver.is_object() {
                me.applications.insert(key, App::Unresolved);
                continue;
            }
            if me.applications.contains_key(&key) {
                continue;
            }
            match me.request_template(&logical_id, &app_id, &semver, region, sar) {
                Ok(app) => {
                    me.applications.insert(key, app);
                }
                Err(Error::Cause(c)) => {
                    me.applications.insert(key, App::Failed(c));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(me)
    }

    /// The checks plus `_make_service_call_with_retry(_handle_create_cfn_template_request)`.
    fn request_template(
        &mut self,
        id: &str,
        app_id: &Value,
        semver: &Value,
        region: &str,
        sar: &dyn ServerlessRepo,
    ) -> TResult<App> {
        expect(
            Some(app_id),
            At::Resource(id),
            "Location.ApplicationId",
            Expected::String,
            None,
        )?;
        expect(
            Some(semver),
            At::Resource(id),
            "Location.SemanticVersion",
            Expected::String,
            None,
        )?;
        if !SAR_REGIONS.contains(&region) {
            return Err(resource_err(
                id,
                "Serverless Application Repository is not available in this region.",
            ));
        }
        if SSM_PATTERN.is_match(app_id.as_str().unwrap_or_default()) {
            return Err(resource_err(
                id,
                "Serverless Application Repostiory does not support dynamic reference in 'ApplicationId' property.",
            ));
        }
        loop {
            let budget = sar.poll_budget();
            if self.total_wait >= budget.timeout_seconds {
                return Err(resource_err(
                    id,
                    "Failed to call SAR, timeout limit exceeded.",
                ));
            }
            match sar_call(id, sar.create_cloud_formation_template(app_id, semver)) {
                Ok(resp) => {
                    if resp.get("Status").and_then(Value::as_str) != Some("ACTIVE") {
                        self.in_progress.push((
                            resp.get(APPLICATION_ID).cloned().unwrap_or(Value::Null),
                            resp.get("TemplateId").cloned().unwrap_or(Value::Null),
                        ));
                    }
                    return Ok(App::TemplateUrl(
                        resp.get(TEMPLATE_URL).cloned().unwrap_or(Value::Null),
                    ));
                }
                Err(Ok(e)) => return Err(e),
                Err(Err(SarError::Client { code, .. })) if code == "TooManyRequestsException" => {
                    std::thread::sleep(std::time::Duration::from_secs(budget.sleep_seconds));
                    self.total_wait += budget.sleep_seconds;
                }
                Err(Err(e)) => return Err(client_error(id, &e)),
            }
        }
    }

    /// `on_before_transform_resource`.
    pub fn before_transform_resource(
        &self,
        logical_id: &str,
        resource_type: &str,
        props: &mut Map<String, Value>,
    ) -> TResult<()> {
        if resource_type != RESOURCE_TYPE {
            return Ok(());
        }
        let missing = |k: &str| {
            resource_err(
                logical_id,
                &format!("Resource is missing the required [{k}] property."),
            )
        };
        let Some(loc) = props.get(LOCATION) else {
            return Err(missing(LOCATION));
        };
        let Value::Object(loc) = loc else {
            props.insert(TEMPLATE_URL.into(), loc.clone());
            return Ok(());
        };
        for k in [APPLICATION_ID, SEMANTIC_VERSION] {
            if !loc.contains_key(k) {
                return Err(missing(k));
            }
        }
        let app_id = expect_some(
            loc.get(APPLICATION_ID),
            At::Resource(logical_id),
            APPLICATION_ID,
            None,
        )?;
        if app_id.is_object() {
            return Err(resource_err(
                logical_id,
                "Property 'ApplicationId' cannot be resolved. Only FindInMap and Ref intrinsic functions are supported.",
            ));
        }
        let semver = loc.get(SEMANTIC_VERSION).cloned().unwrap_or(Value::Null);
        if !truthy(&semver) {
            return Err(resource_err(
                logical_id,
                "Property 'SemanticVersion' cannot be blank.",
            ));
        }
        if semver.is_object() {
            return Err(resource_err(
                logical_id,
                "Property 'SemanticVersion' cannot be resolved. Only FindInMap and Ref intrinsic functions are supported.",
            ));
        }
        match self.applications.get(&app_key(app_id, &semver)) {
            Some(App::Failed(c)) => Err(c.clone().into()),
            Some(App::TemplateUrl(url)) => {
                props.insert(TEMPLATE_URL.into(), url.clone());
                Ok(())
            }
            Some(App::Unresolved) => {
                props.insert(TEMPLATE_URL.into(), Value::Bool(false));
                Ok(())
            }
            // Upstream raises KeyError; unreachable for templates the before hook saw.
            None => Err(Error::NotImplemented(format!(
                "application {logical_id} was not seen by ServerlessAppPlugin"
            ))),
        }
    }

    /// `on_after_transform_template`: wait for PREPARING templates to become ACTIVE.
    ///
    /// Only when [`ServerlessRepo::wait_for_template_active_status`] (upstream's plugin
    /// flag, off in its translator) is on.
    pub fn after_transform_template(&mut self, sar: &dyn ServerlessRepo) -> TResult<()> {
        if !sar.wait_for_template_active_status() {
            return Ok(());
        }
        loop {
            let budget = sar.poll_budget();
            if self.total_wait >= budget.timeout_seconds {
                break;
            }
            let mut idx = 0;
            while idx < self.in_progress.len() {
                let (app_id, template_id) = self.in_progress[idx].clone();
                let id = pyrepr::str_(&app_id);
                match sar_call(&id, sar.get_cloud_formation_template(&app_id, &template_id)) {
                    Ok(resp) => {
                        let status = resp.get("Status").and_then(Value::as_str).unwrap_or("");
                        if status == "EXPIRED" {
                            return Err(resource_err(
                                &id,
                                &format!(
                                    "Template for {id} with id {} returned status: {status}. Cannot access an expired template.",
                                    pyrepr::str_(&template_id)
                                ),
                            ));
                        }
                        if status == "ACTIVE" {
                            self.in_progress.remove(idx);
                        } else {
                            idx += 1;
                        }
                    }
                    Err(Ok(e)) => return Err(e),
                    Err(Err(SarError::Client { code, .. }))
                        if code == "TooManyRequestsException" =>
                    {
                        break
                    }
                    Err(Err(e)) => return Err(client_error(&id, &e)),
                }
            }
            if self.in_progress.is_empty() {
                break;
            }
            let budget = sar.poll_budget();
            std::thread::sleep(std::time::Duration::from_secs(budget.sleep_seconds));
            self.total_wait += budget.sleep_seconds;
        }
        if !self.in_progress.is_empty() {
            let ids: Vec<Value> = self.in_progress.iter().map(|(a, _)| a.clone()).collect();
            return Err(resource_err(
                &pyrepr::str_(&Value::Array(ids)),
                "Timed out waiting for nested stack templates to reach ACTIVE status.",
            ));
        }
        Ok(())
    }
}
