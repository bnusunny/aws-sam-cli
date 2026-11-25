//! `AWS::Serverless::WebSocketApi` (upstream `model/sam_resources.py::SamWebSocketApi`,
//! `model/api/websocket_api_generator.py`, and the domain / Route53 half of
//! `model/api/apiv2_generator.py::ApiV2Generator`).

use std::sync::LazyLock;

use regex::Regex;
use sam_template::intrinsics::is_intrinsic;
use sam_template::logical_id::LogicalIdGenerator;
use serde_json::{json, Map, Value};

use crate::error::{Cause, TResult};
use crate::model::{expect, prop, At, CfnResource, Expected, Parsed, PropSpec, V};
use crate::resources::ResourceKind;
use crate::translator::Ctx;
use crate::util::{truthy, truthy_opt};

static STR_OR_DICT: [V; 2] = [V::Str, V::Dict];

const PROPS: &[PropSpec] = &[
    prop("ApiKeySelectionExpression", false, V::Str),
    prop("AccessLogSettings", false, V::Dict),
    prop("Auth", false, V::Dict),
    prop("DefaultRouteSettings", false, V::Dict),
    prop("Description", false, V::Str),
    prop("DisableExecuteApiEndpoint", false, V::Bool),
    prop("Domain", false, V::Dict),
    prop("DisableSchemaValidation", false, V::Bool),
    prop("FailOnWarnings", false, V::Bool),
    prop("IpAddressType", false, V::Str),
    prop("Name", false, V::Str),
    prop("PropagateTags", false, V::Bool),
    prop("Routes", true, V::Dict),
    prop("RouteSettings", false, V::Dict),
    prop("RouteSelectionExpression", true, V::Str),
    prop("StageName", false, V::OneOf(&STR_OR_DICT)),
    prop("StageVariables", false, V::Dict),
    prop("Tags", false, V::Dict),
];

pub static KIND: ResourceKind = ResourceKind {
    resource_type: "AWS::Serverless::WebSocketApi",
    properties: PROPS,
    translate,
    referable: &[
        ("Stage", "AWS::ApiGatewayV2::Stage"),
        ("DomainName", "AWS::ApiGatewayV2::DomainName"),
    ],
};

/// `DefaultStageName`.
const DEFAULT_STAGE_NAME: &str = "default";
/// `WebSocketApiTagName`.
const TAG_NAME: &str = "websocketapi:createdBy";
const CUSTOM: &str = "CUSTOM";
const AWS_IAM: &str = "AWS_IAM";
const NONE: &str = "NONE";

fn err<T>(id: &str, msg: impl AsRef<str>) -> TResult<T> {
    Err(Cause::invalid_resource(id, msg.as_ref()).into())
}

/// `WebSocketApiGenerator` state. Upstream's `SamWebSocketApi` passes neither
/// `resource_attributes` nor `passthrough_resource_attributes`, so every generated
/// resource has no attributes.
struct Gen<'a> {
    id: &'a str,
    p: &'a Parsed,
    name: Value,
    stage_name: Value,
    routes: Map<String, Value>,
    auth: Option<Map<String, Value>>,
    domain: Option<Value>,
    tags: Map<String, Value>,
}

fn translate(p: &mut Parsed, ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    for name in ["Auth", "Domain", "Routes"] {
        if let Some(v) = p.props.get_mut(name).filter(|v| !v.is_null()) {
            *v = ctx.intrinsics.resolve_parameter_refs(v)?;
        }
    }
    let p = &*p;
    let id = p.logical_id.as_str();

    // WebSocketApiGenerator.__init__
    let routes = p.get("Routes").and_then(Value::as_object).cloned();
    let Some(routes) = routes.filter(|r| !r.is_empty()) else {
        return err(id, "WebSocket API must have at least one route.");
    };
    if let Some(ip) = p.get("IpAddressType") {
        if !is_intrinsic(ip) && !matches!(ip.as_str(), Some("ipv4" | "dualstack")) {
            return err(id, "IpAddressType must be 'ipv4' or 'dualstack'.");
        }
    }
    let domain = p.get("Domain").cloned();
    if domain
        .as_ref()
        .and_then(|d| d.get("MutualTlsAuthentication"))
        .is_some_and(truthy)
    {
        return err(
            id,
            "Mutual TLS domain name association is not supported for Websocket APIs.",
        );
    }
    let mut g = Gen {
        id,
        p,
        name: p.get("Name").cloned().unwrap_or_else(|| Value::from(id)),
        stage_name: p
            .get("StageName")
            .cloned()
            .unwrap_or_else(|| Value::from(DEFAULT_STAGE_NAME)),
        routes,
        // shortcut: a non-map Auth that passed validation (an intrinsic) is treated as
        // absent; upstream would crash on it.
        auth: p
            .get("Auth")
            .and_then(Value::as_object)
            .filter(|a| !a.is_empty())
            .cloned(),
        domain,
        tags: Map::new(),
    };

    let mut resources = g.generate()?;

    // propagate_tags(resources, self.Tags, self.PropagateTags): `self.Tags` is the
    // generator's tag dict when the user supplied a non-empty one.
    if truthy_opt(p.get("PropagateTags")) && p.get("Tags").is_some_and(truthy) {
        for r in &mut resources {
            match r.resource_type.as_str() {
                // These override assign_tags to take the tag map as is.
                "AWS::ApiGatewayV2::Api"
                | "AWS::ApiGatewayV2::Stage"
                | "AWS::ApiGatewayV2::DomainName" => {
                    r.set("Tags", Value::Object(g.tags.clone()));
                }
                _ => r.assign_tags(&g.tags),
            }
        }
    }
    Ok(resources)
}

impl Gen<'_> {
    /// `_to_cloudformation`.
    fn generate(&mut self) -> TResult<Vec<CfnResource>> {
        let api = self.websocket_api()?;
        let (domain, mappings, route53) = self.api_domain(&api)?;
        let mut stage = self.stage()?;

        let mut out = vec![api];
        let mut auth = None;
        let mut route_ids = Vec::new();
        let routes = self.routes.clone();
        for (key, spec) in &routes {
            let (route, integration, permission, a) = self.route_infra(key, spec)?;
            route_ids.push(Value::from(route.logical_id.clone()));
            out.extend([route, integration, permission]);
            if a.is_some() {
                auth = a;
            }
        }
        out.extend(domain);
        out.extend(mappings.into_iter().flatten());
        out.extend(route53);
        if self.p.truthy("RouteSettings") && !route_ids.is_empty() {
            stage.depends_on = Some(Value::Array(route_ids));
        }
        out.push(stage);
        if let Some(a) = auth {
            out.push(a);
            if let Some(perm) = self.authorizer_permission() {
                out.push(perm);
            }
        }
        Ok(out)
    }

    /// `_construct_websocket_api`.
    fn websocket_api(&mut self) -> TResult<CfnResource> {
        let mut api = CfnResource::new(self.id, "AWS::ApiGatewayV2::Api");
        api.depends_on = self.p.depends_on.clone();
        for prop in [
            "ApiKeySelectionExpression",
            "Description",
            "DisableExecuteApiEndpoint",
            "DisableSchemaValidation",
            "IpAddressType",
        ] {
            api.set(prop, self.p.get(prop).cloned());
        }
        if self.auth.is_some() && !self.routes.contains_key("$connect") {
            return err(
                self.id,
                "Authorization is only available if there is a $connect route.",
            );
        }
        api.set("Name", self.name.clone());
        api.set(
            "RouteSelectionExpression",
            self.p.get("RouteSelectionExpression").cloned(),
        );
        if let Some(t) = self
            .p
            .get("Tags")
            .and_then(Value::as_object)
            .filter(|t| !t.is_empty())
        {
            self.tags = t.clone();
        }
        self.tags.insert(TAG_NAME.into(), Value::from("SAM"));
        api.set("Tags", Value::Object(self.tags.clone()));
        api.set("ProtocolType", Value::from("WEBSOCKET"));
        Ok(api)
    }

    /// `_construct_authorizer`.
    fn authorizer(&self, auth: &Map<String, Value>) -> CfnResource {
        let auth_name = format!("{}ConnectAuthorizer", self.id);
        let mut a = CfnResource::new(auth_name.clone(), "AWS::ApiGatewayV2::Authorizer");
        a.set("ApiId", json!({ "Ref": self.id }));
        if let Some(role) = auth.get("InvokeRole") {
            a.set("AuthorizerCredentialsArn", role.clone());
        }
        a.set("AuthorizerType", Value::from("REQUEST"));
        if let Some(arn) = auth.get("AuthArn") {
            a.set(
                "AuthorizerUri",
                json!({"Fn::Sub": [
                    "arn:${AWS::Partition}:apigateway:${AWS::Region}:lambda:path/2015-03-31/functions/${AuthArn}/invocations",
                    {"AuthArn": arn}
                ]}),
            );
        }
        a.set("IdentitySource", auth.get("IdentitySource").cloned());
        match auth.get("Name").filter(|n| truthy(n)) {
            Some(n) => a.set("Name", n.clone()),
            None => a.set("Name", Value::from(auth_name)),
        };
        a
    }

    /// `_construct_authorizer_permission`.
    fn authorizer_permission(&self) -> Option<CfnResource> {
        let auth = self.auth.as_ref()?;
        if auth.get("AuthType").and_then(Value::as_str) != Some(CUSTOM)
            || auth.get("InvokeRole").is_some_and(truthy)
        {
            return None;
        }
        let arn = auth.get("AuthArn").filter(|a| truthy(a))?;
        // ApiV2Generator._get_authorizer_permission
        let mut perm = CfnResource::new(
            format!("{}AuthorizerPermission", self.id),
            "AWS::Lambda::Permission",
        );
        perm.set("Action", Value::from("lambda:InvokeFunction"));
        perm.set("FunctionName", arn.clone());
        perm.set("Principal", Value::from("apigateway.amazonaws.com"));
        perm.set(
            "SourceArn",
            json!({"Fn::Sub": [
                "arn:${AWS::Partition}:execute-api:${AWS::Region}:${AWS::AccountId}:${__ApiId__}/authorizers/*",
                {"__ApiId__": {"Ref": self.id}}
            ]}),
        );
        Some(perm)
    }

    /// `_sanitize_route_key`.
    fn sanitize_route_key(&self, key: &str) -> TResult<String> {
        if matches!(key, "$connect" | "$disconnect" | "$default") {
            return Ok(capitalize(&key.replace('$', "")));
        }
        if !key.is_empty() && key.chars().all(char::is_alphanumeric) {
            return Ok(capitalize(key));
        }
        err(
            self.id,
            format!(
                "Route key '{key}' must be alphanumeric. Only $connect, $disconnect, and $default special routes are supported."
            ),
        )
    }

    /// `_validate_auth`.
    fn validate_auth(&self, auth: &Map<String, Value>) -> TResult<()> {
        let Some(t) = auth.get("AuthType").filter(|t| truthy(t)) else {
            return err(
                self.id,
                "AuthType must be specified for additional auth configurations.",
            );
        };
        let t = t.as_str().unwrap_or("");
        if ![NONE, AWS_IAM, CUSTOM].contains(&t) {
            return err(
                self.id,
                format!(
                    "AuthType '{}' is not one of AWS_IAM, CUSTOM or NONE.",
                    crate::pyrepr::str_(&auth["AuthType"])
                ),
            );
        }
        if t == CUSTOM && !auth.get("AuthArn").is_some_and(truthy) {
            return err(self.id, "AuthArn must be specified if AuthType is CUSTOM.");
        }
        if t == AWS_IAM && auth.len() > 1 {
            return err(
                self.id,
                "No additional configurations supported for AuthType AWS_IAM.",
            );
        }
        if t == NONE && auth.len() > 1 {
            return err(
                self.id,
                "No additional configurations supported for AuthType NONE.",
            );
        }
        Ok(())
    }

    /// `_construct_route_infr`.
    fn route_infra(
        &self,
        key: &str,
        spec: &Value,
    ) -> TResult<(CfnResource, CfnResource, CfnResource, Option<CfnResource>)> {
        let base = format!("{}{}", self.id, self.sanitize_route_key(key)?);
        let (route_id, integration_id, perm_id) = (
            format!("{base}Route"),
            format!("{base}Integration"),
            format!("{base}Permission"),
        );
        let empty = Map::new();
        // shortcut: a non-map route spec (upstream AttributeError) is read as `{}`.
        let spec = spec.as_object().unwrap_or(&empty);

        // _construct_route
        let mut route = CfnResource::new(route_id, "AWS::ApiGatewayV2::Route");
        route.set("RouteKey", Value::from(key));
        route.set("ApiId", json!({ "Ref": self.id }));
        for prop in [
            "ApiKeyRequired",
            "ModelSelectionExpression",
            "OperationName",
            "RequestModels",
        ] {
            route.set(prop, spec.get(prop).cloned());
        }
        if spec.get("RequestParameters").is_some_and(truthy) {
            if key != "$connect" {
                return err(
                    self.id,
                    "Request parameters are only supported for the $connect route in WebSocket APIs.",
                );
            }
            route.set("RequestParameters", spec["RequestParameters"].clone());
        }
        route.set(
            "RouteResponseSelectionExpression",
            spec.get("RouteResponseSelectionExpression").cloned(),
        );
        route.set(
            "Target",
            json!({"Fn::Join": ["/", ["integrations", {"Ref": integration_id}]]}),
        );

        // _set_auth_type_and_return_custom_authorizer
        let mut authorizer = None;
        if let Some(auth) = &self.auth {
            self.validate_auth(auth)?;
            if key == "$connect" {
                match auth["AuthType"].as_str() {
                    Some(CUSTOM) => {
                        if auth.get("AuthArn").is_some_and(truthy) {
                            let a = self.authorizer(auth);
                            route.set("AuthorizationType", Value::from(CUSTOM));
                            route.set("AuthorizerId", a.ref_());
                            authorizer = Some(a);
                        }
                    }
                    Some(AWS_IAM) => {
                        route.set("AuthorizationType", Value::from(AWS_IAM));
                    }
                    _ => {
                        route.set("AuthorizationType", Value::from(NONE));
                    }
                }
            }
        }

        // _construct_integration
        let Some(function_arn) = spec.get("FunctionArn") else {
            return err(self.id, "Route must have associated function.");
        };
        let mut integration = CfnResource::new(integration_id, "AWS::ApiGatewayV2::Integration");
        integration.set("ApiId", json!({ "Ref": self.id }));
        integration.set("IntegrationType", Value::from("AWS_PROXY"));
        integration.set(
            "IntegrationUri",
            json!({"Fn::Sub": [
                "arn:${AWS::Partition}:apigateway:${AWS::Region}:lambda:path/2015-03-31/functions/${FunctionArn}/invocations",
                {"FunctionArn": function_arn}
            ]}),
        );
        integration.set("TimeoutInMillis", spec.get("IntegrationTimeout").cloned());

        // _construct_permission
        let mut perm = CfnResource::new(perm_id, "AWS::Lambda::Permission");
        perm.set("Action", Value::from("lambda:InvokeFunction"));
        perm.set("FunctionName", function_arn.clone());
        perm.set("Principal", Value::from("apigateway.amazonaws.com"));
        let prefix = format!(
            "arn:${{AWS::Partition}}:execute-api:${{AWS::Region}}:${{AWS::AccountId}}:${{{}.ApiId}}/",
            self.id
        );
        let source_arn = match self.stage_name.as_str() {
            Some(s) => json!({ "Fn::Sub": format!("{prefix}{s}/{key}") }),
            None => json!({"Fn::Sub": [
                format!("{prefix}${{__StageName__}}/{key}"),
                {"__StageName__": self.stage_name}
            ]}),
        };
        perm.set("SourceArn", source_arn);

        Ok((route, integration, perm, authorizer))
    }

    /// `_construct_stage`.
    fn stage(&self) -> TResult<CfnResource> {
        if self.stage_name.as_str() == Some("$default") {
            return err(
                self.id,
                "Stages cannot be named $default for WebSocket APIs.",
            );
        }
        let prefix = self.stage_name.as_str().unwrap_or("");
        let stage_id = if prefix != DEFAULT_STAGE_NAME {
            format!("{}{prefix}Stage", self.id)
        } else {
            format!("{}DefaultStage", self.id)
        };
        let mut stage = CfnResource::new(stage_id, "AWS::ApiGatewayV2::Stage");
        stage.set("ApiId", json!({ "Ref": self.id }));
        stage.set("StageName", self.stage_name.clone());
        stage.set("StageVariables", self.p.get("StageVariables").cloned());
        stage.set(
            "AccessLogSettings",
            self.p.get("AccessLogSettings").cloned(),
        );
        stage.set(
            "DefaultRouteSettings",
            self.p.get("DefaultRouteSettings").cloned(),
        );
        stage.set("Tags", json!({ TAG_NAME: "SAM" }));
        stage.set("AutoDeploy", Value::Bool(true));
        stage.set("RouteSettings", self.p.get("RouteSettings").cloned());
        Ok(stage)
    }

    /// `ApiV2Generator._construct_api_domain` (the MutualTlsAuthentication branch is
    /// unreachable: `__init__` rejects a truthy one for WebSocket APIs).
    #[allow(clippy::type_complexity)]
    fn api_domain(
        &self,
        api: &CfnResource,
    ) -> TResult<(
        Option<CfnResource>,
        Option<Vec<CfnResource>>,
        Option<CfnResource>,
    )> {
        let Some(domain_value) = &self.domain else {
            return Ok((None, None, None));
        };
        let mut config = domain_value.as_object().cloned().unwrap_or_default();
        let domain_name = config.get("DomainName").filter(|v| !v.is_null()).cloned();
        let certificate_arn = config
            .get("CertificateArn")
            .filter(|v| !v.is_null())
            .cloned();
        let (Some(domain_name), Some(certificate_arn)) = (domain_name, certificate_arn) else {
            return err(
                self.id,
                "Custom Domains only works if both DomainName and CertificateArn are provided.",
            );
        };
        let mut name_config = Map::new();
        name_config.insert("CertificateArn".into(), certificate_arn);

        let api_domain_name = format!(
            "ApiGatewayDomainNameV2{}",
            LogicalIdGenerator::new("", Some(&domain_name), None).gen()
        );
        let mut domain = CfnResource::new(api_domain_name.clone(), "AWS::ApiGatewayV2::DomainName");
        domain.set("DomainName", domain_name);
        domain.set("Tags", json!({ TAG_NAME: "SAM" }));

        match config.get("EndpointConfiguration").filter(|v| !v.is_null()) {
            None => {
                config.insert("EndpointConfiguration".into(), Value::from("REGIONAL"));
            }
            Some(e) if e.as_str() == Some("REGIONAL") => {}
            Some(_) => {
                return err(
                    self.id,
                    "EndpointConfiguration for Custom Domains must be one of ['REGIONAL'].",
                )
            }
        }
        name_config.insert(
            "EndpointType".into(),
            config["EndpointConfiguration"].clone(),
        );
        for key in ["OwnershipVerificationCertificateArn", "SecurityPolicy"] {
            if let Some(v) = config.get(key).filter(|v| truthy(v)) {
                name_config.insert(key.into(), v.clone());
            }
        }
        domain.set("DomainNameConfigurations", json!([name_config]));

        let basepaths = match config.get("BasePath") {
            Some(Value::String(s)) if !s.is_empty() => Some(vec![Value::from(s.clone())]),
            Some(Value::Array(a)) if !a.is_empty() => Some(a.clone()),
            _ => None,
        };
        let mappings = self.basepath_mappings(basepaths, api, &api_domain_name)?;
        let record_set_group = self.route53_record_set_group(&config, &api_domain_name)?;
        Ok((Some(domain), Some(mappings), record_set_group))
    }

    /// `_construct_basepath_mappings`.
    fn basepath_mappings(
        &self,
        basepaths: Option<Vec<Value>>,
        api: &CfnResource,
        api_domain_name: &str,
    ) -> TResult<Vec<CfnResource>> {
        static INVALID: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"[^0-9a-zA-Z/\-_]+").unwrap());
        static STRIP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\-_/]+").unwrap());
        let mapping = |id: String| {
            let mut m = CfnResource::new(id, "AWS::ApiGatewayV2::ApiMapping");
            m.set("DomainName", json!({ "Ref": api_domain_name }));
            m.set("ApiId", json!({ "Ref": api.logical_id }));
            m.set(
                "Stage",
                json!({ "Ref": format!("{}.Stage", api.logical_id) }),
            );
            m
        };
        let Some(paths) = basepaths else {
            return Ok(vec![mapping(format!("{}ApiMapping", self.id))]);
        };
        let mut out = Vec::new();
        for path in &paths {
            let Some(path) = path.as_str() else {
                return err(self.id, "Basepath must be a string.");
            };
            if INVALID.is_match(path) {
                return err(self.id, "Invalid Basepath name provided.");
            }
            let mut m = mapping(format!(
                "{}{}ApiMapping",
                self.id,
                STRIP.replace_all(path, "")
            ));
            m.set("ApiMappingKey", Value::from(path.trim_matches('/')));
            out.push(m);
        }
        Ok(out)
    }

    /// `_construct_route53_recordsetgroup`. `SamWebSocketApi` reads
    /// `kwargs.get("route53setrecordgroups", {})`, a key the translator never passes, so
    /// every API starts from an empty dict: APIs sharing a hosted zone do not merge their
    /// record sets, and the last one's group wins.
    fn route53_record_set_group(
        &self,
        config: &Map<String, Value>,
        api_domain_name: &str,
    ) -> TResult<Option<CfnResource>> {
        let Some(route53) = config.get("Route53").filter(|v| !v.is_null()) else {
            return Ok(None);
        };
        let route53 = expect(
            Some(route53),
            At::Resource(self.id),
            "Domain.Route53",
            Expected::Map,
            None,
        )?
        .as_object()
        .unwrap();
        let zone_id = route53.get("HostedZoneId").filter(|v| !v.is_null());
        let zone_name = route53.get("HostedZoneName").filter(|v| !v.is_null());
        if zone_id.is_none() && zone_name.is_none() {
            return err(
                self.id,
                "HostedZoneId or HostedZoneName is required to enable Route53 support on Custom Domains.",
            );
        }
        let zone = zone_id.filter(|z| truthy(z)).or(zone_name);
        let logical_id = format!(
            "RecordSetGroup{}",
            LogicalIdGenerator::new("", zone, None).gen()
        );

        let mut group = CfnResource::new(logical_id, "AWS::Route53::RecordSetGroup");
        if route53.contains_key("HostedZoneId") {
            group.set("HostedZoneId", route53.get("HostedZoneId").cloned());
        } else if route53.contains_key("HostedZoneName") {
            group.set("HostedZoneName", route53.get("HostedZoneName").cloned());
        }
        group.set(
            "RecordSets",
            Value::Array(self.record_sets(config, route53, api_domain_name)?),
        );
        Ok(Some(group))
    }

    /// `_construct_record_sets_for_domain`.
    fn record_sets(
        &self,
        config: &Map<String, Value>,
        route53: &Map<String, Value>,
        api_domain_name: &str,
    ) -> TResult<Vec<Value>> {
        let record = |ty: &str| -> TResult<Value> {
            let mut r = Map::new();
            r.insert(
                "Name".into(),
                config.get("DomainName").cloned().unwrap_or(Value::Null),
            );
            r.insert("Type".into(), Value::from(ty));
            r.insert(
                "AliasTarget".into(),
                self.alias_target(config, route53, api_domain_name)?,
            );
            for key in ["Region", "SetIdentifier"] {
                if let Some(v) = route53.get(key).filter(|v| !v.is_null()) {
                    r.insert(key.into(), v.clone());
                }
            }
            Ok(Value::Object(r))
        };
        let mut out = vec![record("A")?];
        if route53.get("IpV6") == Some(&Value::Bool(true)) {
            out.push(record("AAAA")?);
        }
        Ok(out)
    }

    /// `_construct_alias_target`.
    fn alias_target(
        &self,
        config: &Map<String, Value>,
        route53: &Map<String, Value>,
        api_domain_name: &str,
    ) -> TResult<Value> {
        let mut t = Map::new();
        if let Some(h) = route53.get("EvaluateTargetHealth").filter(|v| !v.is_null()) {
            t.insert("EvaluateTargetHealth".into(), h.clone());
        }
        if config.get("EndpointConfiguration").and_then(Value::as_str) != Some("REGIONAL") {
            return err(self.id, "Only REGIONAL endpoint is supported on HTTP APIs.");
        }
        t.insert(
            "HostedZoneId".into(),
            json!({"Fn::GetAtt": [api_domain_name, "RegionalHostedZoneId"]}),
        );
        t.insert(
            "DNSName".into(),
            json!({"Fn::GetAtt": [api_domain_name, "RegionalDomainName"]}),
        );
        Ok(Value::Object(t))
    }
}

/// Python `str.capitalize()`.
fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f
            .to_uppercase()
            .chain(c.flat_map(char::to_lowercase))
            .collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::capitalize;

    #[test]
    fn capitalize_matches_python() {
        assert_eq!(capitalize("connect"), "Connect");
        assert_eq!(capitalize("sendMessage"), "Sendmessage");
        assert_eq!(capitalize(""), "");
    }
}
