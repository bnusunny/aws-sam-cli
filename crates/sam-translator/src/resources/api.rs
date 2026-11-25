//! `AWS::Serverless::Api` (upstream `SamApi`, `model/api/api_generator.py`,
//! `model/apigateway.py`).

use regex::Regex;
use sam_template::logical_id::LogicalIdGenerator;
use serde_json::{json, Map, Value};

use crate::error::{Cause, Error, TResult};
use crate::model::{self, prop, prop_strict, At, CfnResource, Expected, Parsed, V};
use crate::resources::pyval::{fn_sub, is_intrinsic, py27, Py, PyDict};
use crate::resources::swagger::{
    dict_deep_get, doc_err, py_str, regex_matches, validate_is_dict, AuthorizerScopes,
    SwaggerEditor, OPENAPI_VERSIONS_SUPPORTED_REGEX, OPENAPI_VERSION_3_REGEX,
};
use crate::resources::{api_state, ResourceKind};
use crate::translator::Ctx;

const STR_OR_DICT: V = V::OneOf(&[V::Str, V::Dict]);

pub static KIND: ResourceKind = ResourceKind {
    resource_type: "AWS::Serverless::Api",
    properties: &[
        prop("__MANAGE_SWAGGER", false, V::Bool),
        prop("Name", false, STR_OR_DICT),
        prop("StageName", true, STR_OR_DICT),
        prop("Tags", false, V::Dict),
        prop("PropagateTags", false, V::Bool),
        prop("DefinitionBody", false, V::Dict),
        prop("DefinitionUri", false, STR_OR_DICT),
        prop_strict("MergeDefinitions", false, V::Bool),
        prop("CacheClusterEnabled", false, V::Bool),
        prop("CacheClusterSize", false, V::Str),
        prop("Variables", false, V::Dict),
        prop("EndpointConfiguration", false, STR_OR_DICT),
        prop("MethodSettings", false, V::List),
        prop("BinaryMediaTypes", false, V::List),
        prop("MinimumCompressionSize", false, V::Int),
        prop("Cors", false, STR_OR_DICT),
        prop("Auth", false, V::Dict),
        prop("GatewayResponses", false, V::Dict),
        prop("AccessLogSetting", false, V::Dict),
        prop("CanarySetting", false, V::Dict),
        prop("TracingEnabled", false, V::Bool),
        prop("OpenApiVersion", false, V::Str),
        prop("Models", false, V::Dict),
        prop("Domain", false, V::Dict),
        prop("FailOnWarnings", false, V::Bool),
        prop("Description", false, V::Str),
        prop("Mode", false, V::Str),
        prop("DisableExecuteApiEndpoint", false, V::Bool),
        prop("ApiKeySourceType", false, V::Str),
        prop_strict("AlwaysDeploy", false, V::Bool),
        prop("Policy", false, STR_OR_DICT),
        prop("SecurityPolicy", false, V::Str),
        prop("EndpointAccessMode", false, V::Str),
    ],
    translate,
    referable: &[
        ("Stage", "AWS::ApiGateway::Stage"),
        ("Deployment", "AWS::ApiGateway::Deployment"),
        ("DomainName", "AWS::ApiGateway::DomainName"),
        ("DomainNameV2", "AWS::ApiGateway::DomainNameV2"),
        ("UsagePlan", "AWS::ApiGateway::UsagePlan"),
        ("UsagePlanKey", "AWS::ApiGateway::UsagePlanKey"),
        ("ApiKey", "AWS::ApiGateway::ApiKey"),
    ],
};

fn res_err(id: &str, msg: impl AsRef<str>) -> Error {
    Cause::invalid_resource(id, msg.as_ref()).into()
}

const AUTH_FIELDS: &[&str] = &[
    "Authorizers",
    "DefaultAuthorizer",
    "InvokeRole",
    "AddDefaultAuthorizerToCorsPreflight",
    "AddApiKeyRequiredToCorsPreflight",
    "ApiKeyRequired",
    "ResourcePolicy",
    "UsagePlan",
];
const CORS_FIELDS: &[&str] = &[
    "AllowMethods",
    "AllowHeaders",
    "AllowOrigin",
    "MaxAge",
    "AllowCredentials",
];
const CORS_WILDCARD: &str = "'*'";
const FEATURE_NORMALIZED_OPENAPI_VERSION: &str = "normalized_open_api_version";

/// `ApiGenerator` state.
struct Gen {
    id: String,
    p: Py,
    definition_body: Option<Py>,
    domain: Option<Py>,
    attributes: Map<String, Value>,
    passthrough: Map<String, Value>,
    depends_on: Option<Value>,
    partition: &'static str,
    normalized_openapi: bool,
}

fn translate(parsed: &mut Parsed, ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    let id = parsed.logical_id.clone();
    let mut p = api_state::load(ctx.sam_resources(), &id);
    for k in ["BinaryMediaTypes", "Domain", "Auth"] {
        if let Some(old) = p.get(k).cloned() {
            let mut v = old.to_value();
            let r = ctx.intrinsics.resolve_parameter_refs(&mut v)?;
            p.as_dict_mut().unwrap().set(k, old.reconcile(&r));
        }
    }
    let mut g = Gen {
        definition_body: p.get("DefinitionBody").filter(|b| **b != Py::None).cloned(),
        domain: p.get("Domain").filter(|b| **b != Py::None).cloned(),
        id,
        p,
        attributes: parsed.attributes.clone(),
        passthrough: parsed.passthrough_attributes(),
        depends_on: parsed.depends_on.clone(),
        partition: ctx.partition,
        normalized_openapi: ctx
            .feature_toggle()
            .is_enabled(FEATURE_NORMALIZED_OPENAPI_VERSION),
    };
    let mut resources = g.generate(ctx)?;
    model::propagate_tags(
        &mut resources,
        parsed.get("Tags"),
        parsed.get("PropagateTags"),
    );
    Ok(resources)
}

/// An `ApiGatewayAuthorizer`.
struct Authorizer {
    name: Py,
    user_pool_arn: Py,
    function_arn: Py,
    identity: Py,
    function_payload_type: Py,
    function_invoke_role: Py,
    is_iam: bool,
    authorization_scopes: Py,
    disable_default_permissions: Py,
}

impl Authorizer {
    fn iam(api_id: &str) -> TResult<Self> {
        Self::new(api_id, Py::s("AWS_IAM"), &Py::Dict(PyDict::plain()), true)
    }

    fn new(api_id: &str, name: Py, cfg: &Py, is_iam: bool) -> TResult<Self> {
        let g = |k: &str| cfg.get(k).cloned().unwrap_or(Py::None);
        let scopes = match g("AuthorizationScopes") {
            Py::None => Py::List(vec![]),
            s => s,
        };
        let a = Authorizer {
            user_pool_arn: g("UserPoolArn"),
            function_arn: g("FunctionArn"),
            identity: g("Identity"),
            function_payload_type: g("FunctionPayloadType"),
            function_invoke_role: g("FunctionInvokeRole"),
            disable_default_permissions: if is_iam {
                Py::Bool(false)
            } else {
                g("DisableFunctionDefaultPermissions")
            },
            authorization_scopes: scopes,
            name,
            is_iam,
        };
        let n = py_str(&a.name);
        let pt = &a.function_payload_type;
        if !matches!(pt.as_str(), None | Some("TOKEN" | "REQUEST"))
            || (pt.as_str().is_none() && *pt != Py::None)
        {
            return Err(res_err(
                api_id,
                format!(
                    "{n} Authorizer has invalid 'FunctionPayloadType': {}.",
                    py_str(pt)
                ),
            ));
        }
        if pt.as_str() == Some("REQUEST") && a.missing_identity_source(api_id)? {
            return Err(res_err(api_id, format!("{n} Authorizer must specify Identity with at least one of Headers, QueryStrings, StageVariables, or Context.")));
        }
        model::expect(
            Some(&a.authorization_scopes.to_value()),
            At::Resource(api_id),
            &format!("Authorizers.{n}.AuthorizationScopes"),
            Expected::List,
            None,
        )?;
        if a.disable_default_permissions != Py::None {
            model::expect(
                Some(&a.disable_default_permissions.to_value()),
                At::Resource(api_id),
                &format!("Authorizers.{n}.DisableFunctionDefaultPermissions"),
                Expected::Boolean,
                None,
            )?;
        }
        Ok(a)
    }

    fn missing_identity_source(&self, api_id: &str) -> TResult<bool> {
        if !self.identity.truthy() {
            return Ok(true);
        }
        model::expect(
            Some(&self.identity.to_value()),
            At::Resource(api_id),
            &format!("Authorizer.{}.Identity", py_str(&self.name)),
            Expected::Map,
            None,
        )?;
        let t = |k: &str| self.identity.get(k).is_some_and(Py::truthy);
        let missing = !t("Headers") && !t("QueryStrings") && !t("StageVariables") && !t("Context");
        let ttl = match self.identity.get("ReauthorizeEvery") {
            None | Some(Py::None) => return Ok(missing),
            Some(v) => v,
        };
        let n = match ttl {
            Py::Num(n) => n.as_f64().map(|f| f.trunc() as i64),
            Py::Bool(b) => Some(*b as i64),
            Py::Str { s, .. } => s.trim().parse::<i64>().ok(),
            _ => None,
        };
        Ok(match n {
            Some(n) => n > 0 && missing,
            None => missing,
        })
    }

    fn kind(&self) -> &'static str {
        if self.is_iam {
            "AWS_IAM"
        } else if self.user_pool_arn.truthy() {
            "COGNITO_USER_POOLS"
        } else {
            "LAMBDA"
        }
    }

    fn payload_type(&self) -> String {
        if self.function_payload_type.truthy() {
            py_str(&self.function_payload_type)
        } else {
            "TOKEN".into()
        }
    }

    fn header_name(&self, api_id: &str) -> TResult<Py> {
        if self.kind() == "LAMBDA" && self.payload_type() == "REQUEST" {
            return Ok(Py::s("Unused"));
        }
        if self.identity.truthy() && !self.identity.is_dict() {
            return Err(res_err(api_id, "Auth.Authorizers.<Authorizer>.Identity must be a dict (LambdaTokenAuthorizationIdentity, LambdaRequestAuthorizationIdentity or CognitoAuthorizationIdentity)."));
        }
        match self.identity.get("Header").filter(|h| h.truthy()) {
            Some(h) if self.identity.truthy() => Ok(h.clone()),
            _ => Ok(Py::s("Authorization")),
        }
    }

    fn swagger_authorizer_type(&self) -> Py {
        if self.kind() == "COGNITO_USER_POOLS" {
            return Py::s("cognito_user_pools");
        }
        match self.payload_type().as_str() {
            "REQUEST" => Py::s("request"),
            "TOKEN" => Py::s("token"),
            _ => Py::None,
        }
    }

    fn identity_source(&self, api_id: &str) -> TResult<Py> {
        let pairs = [
            ("Headers", "method.request.header."),
            ("QueryStrings", "method.request.querystring."),
            ("StageVariables", "stageVariables."),
            ("Context", "context."),
        ];
        let mut items: Vec<Py> = Vec::new();
        for (k, prefix) in pairs {
            let Some(list) = self.identity.get(k).filter(|l| l.truthy()) else {
                continue;
            };
            let path = format!("Auth.Authorizers.{}.Identity.{k}", py_str(&self.name));
            model::expect(
                Some(&list.to_value()),
                At::Resource(api_id),
                &path,
                Expected::List,
                None,
            )?;
            for (i, v) in list.as_list().unwrap().iter().enumerate() {
                model::expect(
                    Some(&v.to_value()),
                    At::Resource(api_id),
                    &format!("{path}[{i}]"),
                    Expected::String,
                    None,
                )?;
                items.push(Py::Str {
                    s: format!("{prefix}{}", v.as_str().unwrap()),
                    uni: v.is_uni(),
                });
            }
        }
        let joined: Vec<&str> = items.iter().map(|i| i.as_str().unwrap()).collect();
        Ok(Py::Str {
            s: joined.join(", "),
            uni: items.iter().any(Py::is_uni),
        })
    }

    /// `generate_swagger`.
    fn generate_swagger(&self, api_id: &str, partition: &str) -> TResult<Py> {
        let kind = self.kind();
        let mut s = PyDict::py27();
        s.set("type", Py::s("apiKey"));
        s.set("name", self.header_name(api_id)?);
        s.set("in", Py::s("header"));
        s.set(
            "x-amazon-apigateway-authtype",
            Py::s(match kind {
                "AWS_IAM" => "awsSigv4",
                "COGNITO_USER_POOLS" => "cognito_user_pools",
                _ => "custom",
            }),
        );
        const KEY: &str = "x-amazon-apigateway-authorizer";
        if kind == "COGNITO_USER_POOLS" {
            let arns = match &self.user_pool_arn {
                Py::List(_) => self.user_pool_arn.clone(),
                other => Py::List(vec![other.clone()]),
            };
            s.set(
                KEY,
                py27(vec![
                    ("type", self.swagger_authorizer_type()),
                    ("providerARNs", arns),
                ]),
            );
        } else if kind == "LAMBDA" {
            let mut a = PyDict::py27();
            a.set("type", self.swagger_authorizer_type());
            let uri = format!(
                "arn:{partition}:apigateway:${{AWS::Region}}:lambda:path/2015-03-31/functions/${{__FunctionArn__}}/invocations"
            );
            a.set(
                "authorizerUri",
                fn_sub(
                    Py::s(uri),
                    Some(crate::resources::pyval::plain(vec![(
                        "__FunctionArn__",
                        self.function_arn.clone(),
                    )])),
                ),
            );
            if self.identity.truthy() {
                if let Some(r) = self
                    .identity
                    .get("ReauthorizeEvery")
                    .filter(|r| **r != Py::None)
                {
                    a.set("authorizerResultTtlInSeconds", r.clone());
                }
            }
            if self.function_invoke_role.truthy()
                && self.function_invoke_role.as_str() != Some("NONE")
            {
                a.set("authorizerCredentials", self.function_invoke_role.clone());
            }
            if self.payload_type() == "REQUEST" {
                let src = self.identity_source(api_id)?;
                if src.truthy() {
                    a.set("identitySource", self.identity_source(api_id)?);
                }
            }
            s.set(KEY, Py::Dict(a));
        }
        let token_lambda = kind == "LAMBDA" && self.payload_type() == "TOKEN";
        if kind == "COGNITO_USER_POOLS" || token_lambda {
            if let Some(v) = self
                .identity
                .get("ValidationExpression")
                .filter(|v| v.truthy() && self.identity.truthy())
            {
                if let Some(a) = s.get_mut(KEY).and_then(Py::as_dict_mut) {
                    a.set("identityValidationExpression", v.clone());
                }
            }
        }
        Ok(Py::Dict(s))
    }
}

/// `CorsProperties`.
struct Cors {
    allow_methods: Py,
    allow_headers: Py,
    allow_origin: Py,
    max_age: Py,
    allow_credentials: Py,
}

impl Gen {
    fn get(&self, k: &str) -> Option<&Py> {
        self.p.get(k).filter(|v| **v != Py::None)
    }
    fn val(&self, k: &str) -> Option<Value> {
        self.get(k).map(Py::to_value)
    }
    fn truthy(&self, k: &str) -> bool {
        self.get(k).is_some_and(Py::truthy)
    }
    fn body_truthy(&self) -> bool {
        self.definition_body.as_ref().is_some_and(Py::truthy)
    }
    fn auth(&self) -> Option<&Py> {
        self.get("Auth").filter(|a| a.truthy())
    }
    fn auth_field(&self, k: &str) -> Option<Py> {
        self.auth()
            .and_then(|a| a.get(k))
            .filter(|v| **v != Py::None)
            .cloned()
    }

    fn generate(&mut self, ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
        let rest_api = self.construct_rest_api()?;
        let private = self.domain.as_ref().is_some_and(Py::is_dict)
            && self
                .domain
                .as_ref()
                .and_then(|d| d.get("EndpointConfiguration"))
                .and_then(Py::as_str)
                == Some("PRIVATE");
        let domain = if private {
            self.construct_api_domain_v2(&rest_api)?
        } else {
            self.construct_api_domain(&rest_api)?
        };
        let mut deployment = CfnResource::with_attributes(
            format!("{}Deployment", self.id),
            "AWS::ApiGateway::Deployment",
            &self.passthrough,
        );
        deployment.set("RestApiId", json!({"Ref": self.id}));
        if !self.truthy("OpenApiVersion") {
            deployment.set("StageName", Value::from("Stage"));
        }
        let swagger = if rest_api.get("Body").is_some() {
            self.definition_body.clone()
        } else if rest_api.get("BodyS3Location").is_some() {
            Some(self.construct_body_s3()?)
        } else {
            None
        };
        let stage = self.construct_stage(&mut deployment, swagger, ctx)?;
        let permissions = self.authorizer_permissions()?;
        let usage = self.construct_usage_plan(&stage, ctx)?;
        let mut out = vec![rest_api, deployment, stage];
        out.extend(permissions);
        out.extend(domain.resources);
        out.extend(domain.record_set_group);
        out.extend(usage);
        out.extend(domain.access_association);
        Ok(out)
    }

    fn construct_rest_api(&mut self) -> TResult<CfnResource> {
        let id = self.id.clone();
        if self.truthy("DefinitionUri") && self.body_truthy() {
            return Err(res_err(
                &id,
                "Specify either 'DefinitionUri' or 'DefinitionBody' property and not both.",
            ));
        }
        if self.truthy("DefinitionUri") && self.truthy("MergeDefinitions") {
            return Err(res_err(
                &id,
                "Cannot set 'MergeDefinitions' to True when using `DefinitionUri`.",
            ));
        }
        if let Some(v) = self.get("OpenApiVersion").filter(|v| v.truthy()) {
            if !regex_matches(OPENAPI_VERSIONS_SUPPORTED_REGEX, v) {
                return Err(res_err(
                    &id,
                    "The OpenApiVersion value must be of the format '3.0.0'.",
                ));
            }
        }
        let mut r = CfnResource::with_attributes(&id, "AWS::ApiGateway::RestApi", &self.attributes);
        r.depends_on = self.depends_on.clone();
        r.set("BinaryMediaTypes", self.val("BinaryMediaTypes"));
        r.set("MinimumCompressionSize", self.val("MinimumCompressionSize"));
        if let Some(ec) = self
            .get("EndpointConfiguration")
            .filter(|v| v.truthy())
            .cloned()
        {
            set_endpoint_configuration(&mut r, &ec.to_value())?;
        } else {
            let p = self.partition;
            let edge =
                !(p.starts_with("aws-iso") || ["aws-us-gov", "aws-cn", "aws-eusc"].contains(&p));
            if !edge {
                set_endpoint_configuration(&mut r, &Value::from("REGIONAL"))?;
            }
        }
        self.add_cors()?;
        self.add_auth()?;
        self.add_gateway_responses()?;
        self.add_binary_media_types()?;
        self.add_models()?;
        if self.truthy("FailOnWarnings") {
            r.set("FailOnWarnings", self.val("FailOnWarnings"));
        }
        if let Some(d) = self.get("DisableExecuteApiEndpoint").cloned() {
            if !self.body_truthy() {
                return Err(res_err(
                    &id,
                    "DisableExecuteApiEndpoint works only within 'DefinitionBody' property.",
                ));
            }
            let mut ed = SwaggerEditor::new(self.definition_body.as_ref())?;
            ed.add_disable_execute_api_endpoint_extension(&d)?;
            self.definition_body = Some(ed.swagger());
        }
        if self.truthy("DefinitionUri") {
            r.set("BodyS3Location", self.construct_body_s3()?.to_value());
        } else if self.body_truthy() {
            let b = self.openapi_postprocess(self.definition_body.clone().unwrap())?;
            r.set("Body", b.to_value());
            self.definition_body = Some(b);
        }
        for k in [
            "Name",
            "Description",
            "Mode",
            "ApiKeySourceType",
            "Policy",
            "SecurityPolicy",
            "EndpointAccessMode",
        ] {
            if self.truthy(k) {
                r.set(k, self.val(k));
            }
        }
        Ok(r)
    }

    fn construct_body_s3(&self) -> TResult<Py> {
        let uri = self.get("DefinitionUri").cloned().unwrap_or(Py::None);
        let mut out = PyDict::py27();
        if let Some(d) = uri.as_dict() {
            if !d.get("Bucket").is_some_and(Py::truthy) || !d.get("Key").is_some_and(Py::truthy) {
                return Err(res_err(
                    &self.id,
                    "'DefinitionUri' requires Bucket and Key properties to be specified.",
                ));
            }
            out.set("Bucket", d.get("Bucket").cloned().unwrap());
            out.set("Key", d.get("Key").cloned().unwrap());
            if let Some(v) = d.get("Version") {
                out.set("Version", v.clone());
            }
        } else {
            let parsed = uri
                .as_str()
                .and_then(crate::resources::function::parse_s3_uri);
            let Some((b, k, v)) = parsed else {
                return Err(res_err(&self.id, "'DefinitionUri' is not a valid S3 Uri of the form 's3://bucket/key' with optional versionId query parameter."));
            };
            let u = uri.is_uni();
            out.set("Bucket", Py::Str { s: b, uni: u });
            out.set("Key", Py::Str { s: k, uni: u });
            if let Some(v) = v {
                out.set("Version", Py::Str { s: v, uni: u });
            }
        }
        Ok(Py::Dict(out))
    }

    fn add_cors(&mut self) -> TResult<()> {
        let Some(cors) = self.get("Cors").filter(|c| c.truthy()).cloned() else {
            return Ok(());
        };
        let id = self.id.clone();
        if !self.body_truthy() {
            return Err(res_err(
                &id,
                "Cors works only with inline Swagger specified in 'DefinitionBody' property.",
            ));
        }
        let p = if cors.as_str().is_some() || is_intrinsic(&cors) {
            Cors {
                allow_methods: Py::None,
                allow_headers: Py::None,
                allow_origin: cors.clone(),
                max_age: Py::None,
                allow_credentials: Py::Bool(false),
            }
        } else if let Some(d) = cors.as_dict() {
            for k in d.keys() {
                if !CORS_FIELDS.contains(&k.as_str()) {
                    return Err(res_err(
                        &id,
                        format!("Invalid key '{k}' for 'Cors' property."),
                    ));
                }
            }
            let g = |k: &str, dflt: Py| d.get(k).cloned().unwrap_or(dflt);
            Cors {
                allow_methods: g("AllowMethods", Py::None),
                allow_headers: g("AllowHeaders", Py::None),
                allow_origin: g("AllowOrigin", Py::s(CORS_WILDCARD)),
                max_age: g("MaxAge", Py::None),
                allow_credentials: g("AllowCredentials", Py::Bool(false)),
            }
        } else {
            return Err(res_err(&id, "Invalid value for 'Cors' property"));
        };
        if !SwaggerEditor::is_valid(self.definition_body.as_ref()) {
            return Err(res_err(&id, "Unable to add Cors configuration because 'DefinitionBody' does not contain a valid Swagger definition."));
        }
        if p.allow_credentials == Py::Bool(true) && p.allow_origin.as_str() == Some(CORS_WILDCARD) {
            return Err(res_err(&id, "Unable to add Cors configuration because 'AllowCredentials' can not be true when 'AllowOrigin' is \"'*'\" or not set"));
        }
        let mut ed = SwaggerEditor::new(self.definition_body.as_ref())?;
        let mut seen: Vec<String> = Vec::new();
        for path in ed.iter_on_path() {
            let norm = if path != "/" {
                path.trim_end_matches('/').to_owned()
            } else {
                path.clone()
            };
            if seen.contains(&norm) {
                continue;
            }
            seen.push(norm);
            if let Err(e) = ed.add_cors(
                &path,
                &p.allow_origin,
                &p.allow_headers,
                &p.allow_methods,
                &p.max_age,
                &p.allow_credentials,
            )? {
                return Err(res_err(
                    &id,
                    format!("Structure of the SAM template is invalid. {}", e.0),
                ));
            }
        }
        self.definition_body = Some(ed.swagger());
        Ok(())
    }

    fn add_binary_media_types(&mut self) -> TResult<()> {
        let Some(bmt) = self.get("BinaryMediaTypes").filter(|b| b.truthy()).cloned() else {
            return Ok(());
        };
        if !self.body_truthy() {
            return Ok(());
        }
        let mut ed = SwaggerEditor::new(self.definition_body.as_ref())?;
        ed.add_binary_media_types(&bmt);
        self.definition_body = Some(ed.swagger());
        Ok(())
    }

    fn get_authorizers(
        &self,
        config: Option<&Py>,
        default: Option<&Py>,
    ) -> TResult<Option<Vec<(Py, Authorizer)>>> {
        let mut out: Vec<(Py, Authorizer)> = Vec::new();
        if default.and_then(Py::as_str) == Some("AWS_IAM") {
            out.push((default.unwrap().clone(), Authorizer::iam(&self.id)?));
        }
        let Some(config) = config.filter(|c| c.truthy()) else {
            return Ok(if out.is_empty() { None } else { Some(out) });
        };
        model::expect(
            Some(&config.to_value()),
            At::Resource(&self.id),
            "Auth.Authorizers",
            Expected::Map,
            None,
        )?;
        let d = config.as_dict().unwrap();
        for (name, a) in d.iter() {
            model::expect(
                Some(&a.to_value()),
                At::Resource(&self.id),
                &format!("Auth.Authorizers.{name}"),
                Expected::Map,
                None,
            )?;
            let key = d.key_py(&name);
            let auth = Authorizer::new(&self.id, key.clone(), a, false)?;
            match out
                .iter_mut()
                .find(|(k, _)| k.as_str() == Some(name.as_str()))
            {
                Some(slot) => slot.1 = auth,
                None => out.push((key, auth)),
            }
        }
        Ok(Some(py27_ordered(out)))
    }

    fn add_auth(&mut self) -> TResult<()> {
        let Some(auth) = self.auth().cloned() else {
            return Ok(());
        };
        let id = self.id.clone();
        if !self.body_truthy() {
            return Err(res_err(
                &id,
                "Auth works only with inline Swagger specified in 'DefinitionBody' property.",
            ));
        }
        if !auth
            .as_dict()
            .is_some_and(|d| d.keys().iter().all(|k| AUTH_FIELDS.contains(&k.as_str())))
        {
            return Err(res_err(&id, "Invalid value for 'Auth' property"));
        }
        if !SwaggerEditor::is_valid(self.definition_body.as_ref()) {
            return Err(res_err(&id, "Unable to add Auth configuration because 'DefinitionBody' does not contain a valid Swagger definition."));
        }
        let mut ed = SwaggerEditor::new(self.definition_body.as_ref())?;
        let default = auth
            .get("DefaultAuthorizer")
            .filter(|v| **v != Py::None)
            .cloned();
        let authorizers = self.get_authorizers(auth.get("Authorizers"), default.as_ref())?;
        if let Some(auths) = authorizers.filter(|a| !a.is_empty()) {
            let mut defs = Vec::new();
            for (n, a) in &auths {
                defs.push((n.clone(), a.generate_swagger(&id, self.partition)?));
            }
            ed.add_authorizers_security_definitions(defs)?;
            let preflight = auth
                .get("AddDefaultAuthorizerToCorsPreflight")
                .cloned()
                .unwrap_or(Py::Bool(true));
            if let Some(d) = default.as_ref().filter(|d| d.truthy()) {
                if d.as_str().is_none() {
                    return Err(res_err(&id, "DefaultAuthorizer is not a string."));
                }
                let ds = d.as_str().unwrap();
                if !auths.iter().any(|(k, _)| k.as_str() == Some(ds)) && ds != "AWS_IAM" {
                    return Err(res_err(&id, format!("Unable to set DefaultAuthorizer because '{ds}' was not defined in 'Authorizers'.")));
                }
                let scopes: Vec<AuthorizerScopes> = auths
                    .iter()
                    .map(|(k, a)| AuthorizerScopes {
                        name: k.clone(),
                        authorization_scopes: a.authorization_scopes.clone(),
                    })
                    .collect();
                for path in ed.iter_on_path() {
                    ed.set_path_default_authorizer(&path, d, &scopes, preflight.truthy())?;
                }
            }
        }
        if auth.get("ApiKeyRequired").is_some_and(Py::truthy) {
            ed.add_apikey_security_definition()?;
            let preflight = auth
                .get("AddApiKeyRequiredToCorsPreflight")
                .cloned()
                .unwrap_or(Py::Bool(true));
            for path in ed.iter_on_path() {
                ed.set_path_default_apikey_required(&path, preflight.truthy())?;
            }
        }
        if let Some(rp) = auth.get("ResourcePolicy").filter(|r| r.truthy()) {
            validate_is_dict(
                rp,
                "ResourcePolicy must be a map (ResourcePolicyStatement).",
            )?;
            let stage = self.get("StageName").cloned().unwrap_or(Py::None);
            for path in ed.iter_on_path() {
                let pk = ed.path_key(&path);
                ed.add_resource_policy(rp, &pk, &stage)?;
            }
            if let Some(cs) = rp.get("CustomStatements").filter(|c| c.truthy()) {
                ed.add_custom_statements(cs);
            }
        }
        let b = self.openapi_postprocess(ed.swagger())?;
        self.definition_body = Some(b);
        Ok(())
    }

    fn add_gateway_responses(&mut self) -> TResult<()> {
        let Some(gr) = self.get("GatewayResponses").filter(|g| g.truthy()).cloned() else {
            return Ok(());
        };
        let id = self.id.clone();
        if !self.body_truthy() {
            return Err(res_err(&id, "GatewayResponses works only with inline Swagger specified in 'DefinitionBody' property."));
        }
        let d = gr.as_dict().unwrap();
        for (k, v) in d.iter() {
            if is_intrinsic(v) {
                return Err(res_err(&id, "Unable to set GatewayResponses attribute because intrinsic functions are not supported for this field."));
            }
            let Some(vd) = v.as_dict() else {
                return Err(res_err(&id, format!("Invalid property type '{}' for GatewayResponses. Expected an object of type 'GatewayResponse'.", py_type_name(v))));
            };
            for rk in vd.keys() {
                if !["ResponseParameters", "ResponseTemplates", "StatusCode"].contains(&rk.as_str())
                {
                    return Err(res_err(
                        &id,
                        format!("Invalid property '{rk}' in 'GatewayResponses' property '{k}'."),
                    ));
                }
            }
        }
        if !SwaggerEditor::is_valid(self.definition_body.as_ref()) {
            return Err(res_err(&id, "Unable to add Auth configuration because 'DefinitionBody' does not contain a valid Swagger definition."));
        }
        let mut ed = SwaggerEditor::new(self.definition_body.as_ref())?;
        let mut responses = Vec::new();
        for (k, v) in d.iter() {
            let params = v
                .get("ResponseParameters")
                .cloned()
                .unwrap_or(Py::Dict(PyDict::py27()));
            let templates = v
                .get("ResponseTemplates")
                .cloned()
                .unwrap_or(Py::Dict(PyDict::py27()));
            if params.truthy() {
                model::expect(
                    Some(&params.to_value()),
                    At::Resource(&id),
                    &format!("GatewayResponses.{k}.ResponseParameters"),
                    Expected::Map,
                    None,
                )?;
            }
            let status = v.get("StatusCode").cloned().unwrap_or(Py::None);
            responses.push((
                d.key_py(&k),
                gateway_response(&id, &params, &templates, &status)?,
            ));
        }
        if !responses.is_empty() {
            ed.add_gateway_responses(py27_ordered(responses));
        }
        self.definition_body = Some(ed.swagger());
        Ok(())
    }

    fn add_models(&mut self) -> TResult<()> {
        let Some(models) = self.get("Models").filter(|m| m.truthy()).cloned() else {
            return Ok(());
        };
        let id = self.id.clone();
        if !self.body_truthy() {
            return Err(res_err(
                &id,
                "Models works only with inline Swagger specified in 'DefinitionBody' property.",
            ));
        }
        if !SwaggerEditor::is_valid(self.definition_body.as_ref()) {
            return Err(res_err(&id, "Unable to add Models definitions because 'DefinitionBody' does not contain a valid Swagger definition."));
        }
        let d = models.as_dict().unwrap();
        if !d.values().iter().all(|m| m.is_dict()) {
            return Err(res_err(&id, "Invalid value for 'Models' property"));
        }
        let mut ed = SwaggerEditor::new(self.definition_body.as_ref())?;
        ed.add_models(d)?;
        let b = self.openapi_postprocess(ed.swagger())?;
        self.definition_body = Some(b);
        Ok(())
    }

    /// `_openapi_postprocess`.
    fn openapi_postprocess(&self, mut body: Py) -> TResult<Py> {
        let Some(d) = body.as_dict_mut() else {
            return Ok(body);
        };
        if d.get("swagger").is_some_and(|v| *v != Py::None) {
            return Ok(body);
        }
        let ver = self.get("OpenApiVersion").cloned();
        let doc_ver = d.get("openapi").filter(|v| **v != Py::None).cloned();
        let normalized = if self.normalized_openapi {
            doc_ver.or(ver)
        } else if doc_ver.is_some() && ver.is_none() {
            doc_ver
        } else {
            ver
        };
        let Some(v) = normalized.filter(|v| v.truthy()) else {
            return Ok(body);
        };
        if !regex_matches(OPENAPI_VERSION_3_REGEX, &v) {
            return Ok(body);
        }
        for (src, dst) in [
            ("securityDefinitions", "securitySchemes"),
            ("definitions", "schemas"),
        ] {
            if d.get(src).is_some_and(Py::truthy) {
                let mut comps = match d.get("components").filter(|c| c.truthy()) {
                    Some(c) => c.clone(),
                    None => Py::Dict(PyDict::py27()),
                };
                let val = d.get(src).cloned().unwrap();
                if let Some(c) = comps.as_dict_mut() {
                    c.set(dst, val);
                }
                d.set("components", comps);
                d.remove(src);
            }
        }
        let Some(paths) = d.get_mut("paths").filter(|p| p.truthy()) else {
            return Ok(body);
        };
        validate_is_dict(
            paths,
            "Value of paths must be a dictionary according to Swagger spec.",
        )?;
        let pd = paths.as_dict_mut().unwrap();
        for path in pd.keys() {
            let item = pd.get_mut(&path).unwrap();
            validate_is_dict(
                item,
                &format!("Value of '{path}' path must be a dictionary according to Swagger spec."),
            )?;
            let Some(opts) = item.get("options").filter(|o| o.truthy()).cloned() else {
                continue;
            };
            validate_is_dict(
                &opts,
                &format!("Value of options method for path {path} must be a dictionary according to Swagger spec."),
            )?;
            let od = opts.as_dict().unwrap();
            for (field, fval) in od.iter() {
                let live = item
                    .as_dict_mut()
                    .unwrap()
                    .get_mut("options")
                    .and_then(Py::as_dict_mut)
                    .unwrap();
                if field == "produces" || field == "consumes" {
                    live.remove(&field);
                }
                if field == "responses" {
                    let headers = dict_deep_get(fval, &["200", "headers"]).map_err(|e| {
                        doc_err(format!(
                            "Invalid responses in options method for path {path}: {e}."
                        ))
                    })?;
                    let Some(headers) = headers.filter(|h| h.truthy()).cloned() else {
                        continue;
                    };
                    validate_is_dict(
                        &headers,
                        &format!("Value of response's headers in options method for path {path} must be a dictionary according to Swagger spec."),
                    )?;
                    let target = live
                        .get_mut("responses")
                        .and_then(|r| r.as_dict_mut())
                        .and_then(|r| r.get_mut("200"))
                        .and_then(|r| r.as_dict_mut())
                        .and_then(|r| r.get_mut("headers"))
                        .and_then(Py::as_dict_mut);
                    if let Some(t) = target {
                        let hd = headers.as_dict().unwrap();
                        for (h, hv) in hd.iter() {
                            let mut n = PyDict::py27();
                            n.set("schema", hv.clone());
                            t.insert_key(&h, hd.key_is_uni(&h), Py::Dict(n));
                        }
                    }
                }
            }
        }
        Ok(body)
    }

    fn construct_stage(
        &self,
        deployment: &mut CfnResource,
        swagger: Option<Py>,
        ctx: &Ctx<'_>,
    ) -> TResult<CfnResource> {
        let stage_name = self.get("StageName");
        let prefix = stage_name.and_then(Py::as_str).unwrap_or("");
        let stage_id = if !prefix.is_empty() && prefix.chars().all(char::is_alphanumeric) {
            format!("{}{prefix}Stage", self.id)
        } else {
            LogicalIdGenerator::new(
                format!("{}Stage", self.id),
                Some(&Value::from(prefix)),
                None,
            )
            .gen()
        };
        let mut stage =
            CfnResource::with_attributes(stage_id, "AWS::ApiGateway::Stage", &self.passthrough);
        stage.set("RestApiId", json!({"Ref": self.id}));
        stage.set("DeploymentId", json!({"Ref": deployment.logical_id}));
        stage.set("StageName", self.val("StageName"));
        for (k, src) in [
            ("CacheClusterEnabled", "CacheClusterEnabled"),
            ("CacheClusterSize", "CacheClusterSize"),
            ("Variables", "Variables"),
            ("MethodSettings", "MethodSettings"),
            ("AccessLogSetting", "AccessLogSetting"),
            ("CanarySetting", "CanarySetting"),
            ("TracingEnabled", "TracingEnabled"),
        ] {
            stage.set(k, self.val(src));
        }
        if let Some(s) = swagger.filter(Py::truthy) {
            self.make_auto_deployable(deployment, &mut stage, &s, ctx);
        }
        if let Some(Value::Object(t)) = self.val("Tags") {
            stage.set("Tags", Value::Array(model::tag_list(Some(&t))));
        } else if let Some(t) = self.val("Tags") {
            stage.set("Tags", t);
        }
        Ok(stage)
    }

    /// `ApiGatewayDeployment.make_auto_deployable`.
    fn make_auto_deployable(
        &self,
        deployment: &mut CfnResource,
        stage: &mut CfnResource,
        swagger: &Py,
        ctx: &Ctx<'_>,
    ) {
        let mut input = vec![swagger.repr()];
        if let Some(v) = self.get("OpenApiVersion").filter(|v| v.truthy()) {
            input.push(py_str(v));
        }
        if let Some(d) = self.domain.as_ref().filter(|d| d.truthy()) {
            input.push(d.json_dumps());
        }
        if let Some(names) = function_names(ctx).get(&self.id).filter(|n| !n.is_empty()) {
            input.push(names.clone());
        }
        // shortcut: AlwaysDeploy hashes the current time upstream (str(int(time.time()))).
        if self.get("AlwaysDeploy").is_some_and(Py::truthy) {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            input = vec![now.to_string()];
        }
        let data = input.join("||");
        if std::env::var_os("SAM_RS_DEBUG_HASH").is_some() {
            eprintln!("HASHIN {} {data}", deployment.logical_id);
        }
        let generator = LogicalIdGenerator::new(
            deployment.logical_id.clone(),
            Some(&Value::from(data)),
            None,
        );
        deployment.logical_id = generator.gen();
        let digest = generator.get_hash(40);
        deployment.set(
            "Description",
            Value::from(format!("RestApi deployment id: {digest}")),
        );
        stage.set("DeploymentId", json!({"Ref": deployment.logical_id}));
    }

    fn authorizer_permissions(&self) -> TResult<Vec<CfnResource>> {
        if self.auth().is_none() {
            return Ok(vec![]);
        }
        let Some(auths) = self.get_authorizers(self.auth_field("Authorizers").as_ref(), None)?
        else {
            return Ok(vec![]);
        };
        let mut out = Vec::new();
        for (name, a) in auths {
            if !a.function_arn.truthy() || a.disable_default_permissions.truthy() {
                continue;
            }
            let n = py_str(&name);
            let mut p = CfnResource::with_attributes(
                format!("{}{n}AuthorizerPermission", self.id),
                "AWS::Lambda::Permission",
                &self.passthrough,
            );
            p.set("Action", Value::from("lambda:InvokeFunction"));
            p.set("FunctionName", a.function_arn.to_value());
            p.set("Principal", Value::from("apigateway.amazonaws.com"));
            p.set(
                "SourceArn",
                json!({"Fn::Sub": [
                    format!("arn:{}:execute-api:${{AWS::Region}}:${{AWS::AccountId}}:${{__ApiId__}}/authorizers/*", self.partition),
                    {"__ApiId__": {"Ref": self.id}}
                ]}),
            );
            out.push(p);
        }
        Ok(out)
    }

    fn construct_usage_plan(
        &self,
        stage: &CfnResource,
        ctx: &mut Ctx<'_>,
    ) -> TResult<Vec<CfnResource>> {
        let Some(up) = self.auth_field("UsagePlan") else {
            return Ok(vec![]);
        };
        let id = &self.id;
        let Some(upd) = up.as_dict() else {
            return Err(res_err(id, "'UsagePlan' must be a dictionary"));
        };
        let fields = [
            "CreateUsagePlan",
            "Description",
            "Quota",
            "Tags",
            "Throttle",
            "UsagePlanName",
        ];
        if !upd.keys().iter().all(|k| fields.contains(&k.as_str())) {
            return Err(res_err(id, "Invalid property for 'UsagePlan'"));
        }
        let create = upd.get("CreateUsagePlan").filter(|v| **v != Py::None);
        let Some(create) = create else {
            return Err(res_err(
                id,
                "'CreateUsagePlan' is a required field for UsagePlan.",
            ));
        };
        let create = create
            .as_str()
            .filter(|c| ["SHARED", "PER_API", "NONE"].contains(c));
        let Some(create) = create else {
            return Err(res_err(
                id,
                "'CreateUsagePlan' accepts one of ['SHARED', 'PER_API', 'NONE'].",
            ));
        };
        if create == "NONE" {
            return Ok(vec![]);
        }
        let api_stage = json!({"ApiId": {"Ref": id}, "Stage": {"Ref": stage.logical_id}});
        let stage_key = json!({"RestApiId": {"Ref": id}, "StageName": {"Ref": stage.logical_id}});
        let (mut plan, key, plan_key) = if create == "PER_API" {
            let plan_id = format!("{id}UsagePlan");
            let mut plan = CfnResource::with_attributes(
                &plan_id,
                "AWS::ApiGateway::UsagePlan",
                &self.passthrough,
            );
            plan.depends_on = Some(json!([id]));
            plan.set("ApiStages", json!([api_stage]));
            let mut key = CfnResource::with_attributes(
                format!("{id}ApiKey"),
                "AWS::ApiGateway::ApiKey",
                &self.passthrough,
            );
            key.depends_on = Some(json!([plan_id]));
            key.set("Enabled", Value::Bool(true));
            key.set("StageKeys", json!([stage_key]));
            let mut pk = CfnResource::with_attributes(
                format!("{id}UsagePlanKey"),
                "AWS::ApiGateway::UsagePlanKey",
                &self.passthrough,
            );
            pk.depends_on = Some(json!([key.logical_id]));
            pk.set("KeyId", json!({"Ref": key.logical_id}));
            pk.set("KeyType", Value::from("API_KEY"));
            pk.set("UsagePlanId", json!({"Ref": plan_id}));
            (plan, key, pk)
        } else {
            let attrs = |ctx: &mut Ctx<'_>| self.shared_attributes(ctx);
            let plan_id = "ServerlessUsagePlan";
            let deps = api_state::with(|s| {
                if !s.usage_plan.depends_on.contains(id) {
                    s.usage_plan.depends_on.push(id.clone());
                }
                s.usage_plan.depends_on.clone()
            });
            let a = attrs(ctx)?;
            let mut plan = CfnResource::with_attributes(plan_id, "AWS::ApiGateway::UsagePlan", &a);
            plan.depends_on = Some(json!(deps));
            let stages = api_state::with(|s| {
                if !s.usage_plan.api_stages.contains(&api_stage) {
                    s.usage_plan.api_stages.push(api_stage.clone());
                }
                s.usage_plan.api_stages.clone()
            });
            plan.set("ApiStages", Value::Array(stages));
            let a = attrs(ctx)?;
            let mut key =
                CfnResource::with_attributes("ServerlessApiKey", "AWS::ApiGateway::ApiKey", &a);
            key.depends_on = Some(json!([plan_id]));
            key.set("Enabled", Value::Bool(true));
            let keys = api_state::with(|s| {
                if !s.usage_plan.stage_keys.contains(&stage_key) {
                    s.usage_plan.stage_keys.push(stage_key.clone());
                }
                s.usage_plan.stage_keys.clone()
            });
            key.set("StageKeys", Value::Array(keys));
            let a = attrs(ctx)?;
            let mut pk = CfnResource::with_attributes(
                "ServerlessUsagePlanKey",
                "AWS::ApiGateway::UsagePlanKey",
                &a,
            );
            pk.depends_on = Some(json!(["ServerlessApiKey"]));
            pk.set("KeyId", json!({"Ref": "ServerlessApiKey"}));
            pk.set("KeyType", Value::from("API_KEY"));
            pk.set("UsagePlanId", json!({"Ref": plan_id}));
            (plan, key, pk)
        };
        for name in ["UsagePlanName", "Description", "Quota", "Tags", "Throttle"] {
            if let Some(v) = upd.get(name).filter(|v| v.truthy()) {
                plan.set(name, v.to_value());
            }
        }
        Ok(vec![plan, key, plan_key])
    }

    /// `SharedApiUsagePlan.get_combined_resource_attributes`.
    fn shared_attributes(&self, ctx: &mut Ctx<'_>) -> TResult<Map<String, Value>> {
        const NAME: &str = "SharedUsagePlanCondition";
        let a = &self.passthrough;
        let dp = a
            .get("DeletionPolicy")
            .filter(|v| crate::util::truthy(v))
            .cloned();
        let urp = a
            .get("UpdateReplacePolicy")
            .filter(|v| crate::util::truthy(v))
            .cloned();
        let cond = a.get("Condition").cloned();
        let has_conditions = ctx.template.get("Conditions").is_some();
        let result = api_state::with(|s| -> TResult<SharedAttrs> {
            let u = &mut s.usage_plan;
            if let Some(d) = dp {
                if u.deletion_policy.is_none() || d == "Retain" {
                    u.deletion_policy = Some(d);
                }
            }
            if let Some(r) = urp {
                let replace = match &u.update_replace_policy {
                    None => true,
                    Some(cur) => r == "Retain" || (r == "Snapshot" && cur == "Delete"),
                };
                if replace {
                    u.update_replace_policy = Some(r);
                }
            }
            // `Some(Some(v))`: set the template condition; `Some(None)`: delete it.
            let mut cond_edit = None;
            if !u.any_api_without_condition {
                match cond.as_ref().filter(|c| crate::util::truthy(c)) {
                    Some(c) => {
                        let cs = crate::pyrepr::str_(c);
                        if !u.conditions.contains(&cs) {
                            if !has_conditions {
                                return Err(Error::Cause(Cause::invalid_template(
                                    "Can't have condition without having 'Conditions' section in the template",
                                )));
                            }
                            u.conditions.push(cs);
                            let v = if u.conditions.len() > 1 {
                                let mut sorted = u.conditions.clone();
                                sorted.sort();
                                json!({"Fn::Or": sorted.iter().map(|c| json!({"Condition": c})).collect::<Vec<_>>()})
                            } else {
                                c.clone()
                            };
                            cond_edit = Some(Some(v));
                        }
                    }
                    None if cond.is_none() => {
                        u.any_api_without_condition = true;
                        cond_edit = Some(None);
                    }
                    None => {}
                }
            }
            let mut out = Map::new();
            if let Some(d) = &u.deletion_policy {
                out.insert("DeletionPolicy".into(), d.clone());
            }
            if let Some(r) = &u.update_replace_policy {
                out.insert("UpdateReplacePolicy".into(), r.clone());
            }
            if !u.conditions.is_empty() && !u.any_api_without_condition {
                out.insert("Condition".into(), Value::from(NAME));
            }
            Ok((out, cond_edit))
        })?;
        match result.1 {
            Some(Some(v)) => {
                ctx.conditions_mut().insert(NAME.into(), v);
            }
            Some(None) => {
                if let Some(Value::Object(c)) = ctx.template.get_mut("Conditions") {
                    c.shift_remove(NAME);
                }
            }
            None => {}
        }
        Ok(result.0)
    }

    fn construct_api_domain(&mut self, rest_api: &CfnResource) -> TResult<DomainOut> {
        let Some(mut domain) = self.domain.take() else {
            return Ok(DomainOut::default());
        };
        let id = self.id.clone();
        model::expect(
            Some(&domain.to_value()),
            At::Resource(&id),
            "Domain",
            Expected::Map,
            None,
        )?;
        let dn = model::expect_some(
            domain.get("DomainName").map(Py::to_value).as_ref(),
            At::Resource(&id),
            "Domain.DomainName",
            None,
        )?
        .clone();
        let cert = model::expect_some(
            domain.get("CertificateArn").map(Py::to_value).as_ref(),
            At::Resource(&id),
            "Domain.CertificateArn",
            None,
        )?
        .clone();
        let api_domain_name = format!(
            "ApiGatewayDomainName{}",
            LogicalIdGenerator::new("", Some(&dn), None).gen()
        );
        let d = domain.as_dict_mut().unwrap();
        d.set("ApiDomainName", Py::s(api_domain_name.clone()));
        let mut r = CfnResource::with_attributes(
            &api_domain_name,
            "AWS::ApiGateway::DomainName",
            &self.passthrough,
        );
        r.set("DomainName", dn.clone());
        let endpoint = match d.get("EndpointConfiguration").filter(|e| **e != Py::None) {
            None => {
                d.set("EndpointConfiguration", Py::s("REGIONAL"));
                "REGIONAL".to_owned()
            }
            Some(e) if matches!(e.as_str(), Some("EDGE" | "REGIONAL" | "PRIVATE")) => {
                e.as_str().unwrap().to_owned()
            }
            Some(_) => {
                return Err(res_err(&id, "EndpointConfiguration for Custom Domains must be one of ['EDGE', 'REGIONAL', 'PRIVATE']."));
            }
        };
        if endpoint == "REGIONAL" {
            r.set("RegionalCertificateArn", cert);
        } else {
            r.set("CertificateArn", cert);
        }
        let mut ec = json!({"Types": [endpoint]});
        if let Some(ip) = d.get("IpAddressType").filter(|v| v.truthy()) {
            ec["IpAddressType"] = ip.to_value();
        }
        r.set("EndpointConfiguration", ec);
        if let Some(m) = d.get("MutualTlsAuthentication").filter(|v| v.truthy()) {
            model::expect(
                Some(&m.to_value()),
                At::Resource(&id),
                "Domain.MutualTlsAuthentication",
                Expected::Map,
                None,
            )?;
            let md = m.as_dict().unwrap();
            if !md
                .keys()
                .iter()
                .all(|k| k == "TruststoreUri" || k == "TruststoreVersion")
            {
                return Err(res_err(&id, "Available Domain.MutualTlsAuthentication fields are ['TruststoreUri', 'TruststoreVersion']."));
            }
            let mut out = Map::new();
            for k in ["TruststoreUri", "TruststoreVersion"] {
                if let Some(v) = md.get(k).filter(|v| v.truthy()) {
                    out.insert(k.into(), v.to_value());
                }
            }
            r.set("MutualTlsAuthentication", Value::Object(out));
        }
        set_optional_domain_properties(&mut r, d);
        let basepaths = basepaths(d);
        let normalize = d.get("NormalizeBasePath").map(Py::truthy).unwrap_or(true);
        let mut resources = vec![r];
        match basepaths {
            None => resources.push(self.basepath_mapping(&api_domain_name, rest_api, None, None)),
            Some(bps) => {
                model::expect(
                    Some(&bps.to_value()),
                    At::Resource(&id),
                    "Domain.BasePath",
                    Expected::List,
                    None,
                )?;
                for (i, bp) in bps.as_list().unwrap().iter().enumerate() {
                    let Some(b) = bp.as_str() else {
                        return Err(res_err(
                            &id,
                            format!("Property 'Domain.BasePath[{i}]' should be a string."),
                        ));
                    };
                    let path: String = b.chars().filter(|c| c.is_alphanumeric()).collect();
                    let mapping = if normalize {
                        path.clone()
                    } else {
                        b.to_owned()
                    };
                    let lid = format!("{id}{path}BasePathMapping");
                    resources.push(self.basepath_mapping(
                        &api_domain_name,
                        rest_api,
                        Some(lid),
                        Some(mapping),
                    ));
                }
            }
        }
        let route53 = d.get("Route53").filter(|r| **r != Py::None).cloned();
        let domain_snapshot = domain.clone();
        self.domain = Some(domain);
        let rsg = match route53 {
            None => None,
            Some(r53) => self.record_set_group(&domain_snapshot, &api_domain_name, r53, false)?,
        };
        Ok(DomainOut {
            resources,
            record_set_group: rsg,
            access_association: None,
        })
    }

    fn construct_api_domain_v2(&mut self, rest_api: &CfnResource) -> TResult<DomainOut> {
        let Some(mut domain) = self.domain.take() else {
            return Ok(DomainOut::default());
        };
        let id = self.id.clone();
        model::expect(
            Some(&domain.to_value()),
            At::Resource(&id),
            "Domain",
            Expected::Map,
            None,
        )?;
        let dn = model::expect_some(
            domain.get("DomainName").map(Py::to_value).as_ref(),
            At::Resource(&id),
            "Domain.DomainName",
            None,
        )?
        .clone();
        let cert = model::expect_some(
            domain.get("CertificateArn").map(Py::to_value).as_ref(),
            At::Resource(&id),
            "Domain.CertificateArn",
            None,
        )?
        .clone();
        let api_domain_name = format!(
            "ApiGatewayDomainNameV2{}",
            LogicalIdGenerator::new("", Some(&dn), None).gen()
        );
        let arn = json!({"Ref": api_domain_name});
        let d = domain.as_dict_mut().unwrap();
        let mut r = CfnResource::with_attributes(
            &api_domain_name,
            "AWS::ApiGateway::DomainNameV2",
            &self.passthrough,
        );
        r.set("DomainName", dn.clone());
        let endpoint = d
            .get("EndpointConfiguration")
            .and_then(Py::as_str)
            .map(str::to_owned);
        if !matches!(endpoint.as_deref(), Some("EDGE" | "REGIONAL" | "PRIVATE")) {
            return Err(res_err(&id, "EndpointConfiguration for Custom Domains must be one of ['EDGE', 'REGIONAL', 'PRIVATE']."));
        }
        r.set("CertificateArn", cert);
        let mut ec = json!({"Types": [endpoint]});
        if let Some(ip) = d.get("IpAddressType").filter(|v| v.truthy()) {
            ec["IpAddressType"] = ip.to_value();
        }
        r.set("EndpointConfiguration", ec);
        set_optional_domain_properties(&mut r, d);
        let normalize = d.get("NormalizeBasePath").map(Py::truthy).unwrap_or(true);
        let mut resources = vec![r];
        match basepaths(d) {
            None => {
                let mut m = CfnResource::with_attributes(
                    format!("{id}BasePathMapping"),
                    "AWS::ApiGateway::BasePathMappingV2",
                    &self.passthrough,
                );
                m.set("DomainNameArn", arn.clone());
                m.set("RestApiId", json!({"Ref": rest_api.logical_id}));
                m.set(
                    "Stage",
                    json!({"Ref": format!("{}.Stage", rest_api.logical_id)}),
                );
                resources.push(m);
            }
            Some(bps) => {
                model::expect(
                    Some(&bps.to_value()),
                    At::Resource(&id),
                    "Domain.BasePath",
                    Expected::List,
                    None,
                )?;
                for (i, bp) in bps.as_list().unwrap().iter().enumerate() {
                    let Some(b) = bp.as_str() else {
                        return Err(res_err(
                            &id,
                            format!("Property 'Domain.BasePath[{i}]' should be a string."),
                        ));
                    };
                    let path: String = b.chars().filter(|c| c.is_alphanumeric()).collect();
                    let mut m = CfnResource::with_attributes(
                        format!("{id}{path}BasePathMapping"),
                        "AWS::ApiGateway::BasePathMappingV2",
                        &self.passthrough,
                    );
                    m.set("DomainNameArn", arn.clone());
                    m.set("RestApiId", json!({"Ref": rest_api.logical_id}));
                    m.set(
                        "Stage",
                        json!({"Ref": format!("{}.Stage", rest_api.logical_id)}),
                    );
                    m.set(
                        "BasePath",
                        Value::from(if normalize { path } else { b.to_owned() }),
                    );
                    resources.push(m);
                }
            }
        }
        let mut access = None;
        if let Some(aa) = d.get("AccessAssociation").filter(|a| **a != Py::None) {
            model::expect(
                Some(&aa.to_value()),
                At::Resource(&id),
                "Domain.AccessAssociation",
                Expected::Map,
                None,
            )?;
            let vpce = aa
                .get("VpcEndpointId")
                .map(Py::to_value)
                .unwrap_or(Value::Null);
            let lid = LogicalIdGenerator::new(
                "DomainNameAccessAssociation",
                Some(&json!([vpce, api_domain_name])),
                None,
            )
            .gen();
            let mut a = CfnResource::with_attributes(
                lid,
                "AWS::ApiGateway::DomainNameAccessAssociation",
                &self.passthrough,
            );
            a.set("DomainNameArn", arn.clone());
            a.set("AccessAssociationSourceType", Value::from("VPCE"));
            a.set("AccessAssociationSource", vpce);
            access = Some(a);
        }
        let route53 = d.get("Route53").filter(|r| **r != Py::None).cloned();
        let snapshot = domain.clone();
        self.domain = Some(domain);
        let rsg = match route53 {
            None => None,
            Some(r53) => {
                self.record_set_group(&snapshot, &py_str(&Py::from_plain(&dn)), r53, true)?
            }
        };
        Ok(DomainOut {
            resources,
            record_set_group: rsg,
            access_association: access,
        })
    }

    fn basepath_mapping(
        &self,
        domain_id: &str,
        rest_api: &CfnResource,
        lid: Option<String>,
        bp: Option<String>,
    ) -> CfnResource {
        let lid = lid.unwrap_or_else(|| format!("{}BasePathMapping", self.id));
        let mut m = CfnResource::with_attributes(
            lid,
            "AWS::ApiGateway::BasePathMapping",
            &self.passthrough,
        );
        m.set("DomainName", json!({"Ref": domain_id}));
        m.set("RestApiId", json!({"Ref": rest_api.logical_id}));
        m.set(
            "Stage",
            json!({"Ref": format!("{}.Stage", rest_api.logical_id)}),
        );
        if let Some(b) = bp {
            m.set("BasePath", Value::from(b));
        }
        m
    }

    /// The Route53 part of `_construct_api_domain[_v2]`. `v2` targets the domain name
    /// itself (upstream passes `domain_name` there).
    fn record_set_group(
        &mut self,
        domain: &Py,
        target: &str,
        mut r53: Py,
        v2: bool,
    ) -> TResult<Option<CfnResource>> {
        let id = self.id.clone();
        model::expect(
            Some(&r53.to_value()),
            At::Resource(&id),
            "Domain.Route53",
            Expected::Map,
            None,
        )?;
        let zid = r53.get("HostedZoneId").filter(|v| **v != Py::None).cloned();
        let zname = r53
            .get("HostedZoneName")
            .filter(|v| **v != Py::None)
            .cloned();
        if zid.is_none() && zname.is_none() {
            return Err(res_err(&id, "HostedZoneId or HostedZoneName is required to enable Route53 support on Custom Domains."));
        }
        let zone = zid.clone().filter(Py::truthy).or(zname.clone()).unwrap();
        let lid = format!(
            "RecordSetGroup{}",
            LogicalIdGenerator::new("", Some(&zone.to_value()), None).gen()
        );
        let _ = v2;
        if let Some(sep) = r53
            .get("SeparateRecordSetGroup")
            .filter(|v| v.truthy())
            .cloned()
        {
            model::expect(
                Some(&sep.to_value()),
                At::Resource(&id),
                "Domain.Route53.SeparateRecordSetGroup",
                Expected::Boolean,
                None,
            )?;
            let dn = domain
                .get("DomainName")
                .map(Py::to_value)
                .unwrap_or(Value::Null);
            let lid = LogicalIdGenerator::new(
                "RecordSetGroup",
                Some(&json!([zone.to_value(), dn])),
                None,
            )
            .gen();
            let mut g = CfnResource::with_attributes(
                lid,
                "AWS::Route53::RecordSetGroup",
                &self.passthrough,
            );
            if let Some(z) = zid.filter(Py::truthy) {
                g.set("HostedZoneId", z.to_value());
            }
            if let Some(z) = zname.filter(Py::truthy) {
                g.set("HostedZoneName", z.to_value());
            }
            g.set(
                "RecordSets",
                Value::Array(record_sets(domain, target, &mut r53)),
            );
            self.write_back_route53(&r53);
            return Ok(Some(g));
        }
        let sets = record_sets(domain, target, &mut r53);
        self.write_back_route53(&r53);
        let passthrough = self.passthrough.clone();
        let rsg = api_state::with(|s| {
            let g = s.record_set_groups.entry(lid.clone()).or_insert_with(|| {
                let mut g = CfnResource::with_attributes(
                    &lid,
                    "AWS::Route53::RecordSetGroup",
                    &passthrough,
                );
                if r53
                    .as_dict()
                    .is_some_and(|d| d.contains_key("HostedZoneId"))
                {
                    g.set("HostedZoneId", r53.get("HostedZoneId").map(Py::to_value));
                }
                if r53
                    .as_dict()
                    .is_some_and(|d| d.contains_key("HostedZoneName"))
                {
                    g.set(
                        "HostedZoneName",
                        r53.get("HostedZoneName").map(Py::to_value),
                    );
                }
                g.set("RecordSets", Value::Array(vec![]));
                g
            });
            if let Some(Value::Array(rs)) = g.properties.get_mut("RecordSets") {
                rs.extend(sets);
            }
            g.clone()
        });
        Ok(Some(rsg))
    }
}

/// Combined attributes, and the edit to the `SharedUsagePlanCondition` condition
/// (`Some(Some(v))` set, `Some(None)` delete).
type SharedAttrs = (Map<String, Value>, Option<Option<Value>>);

impl Gen {
    /// `_construct_alias_target` edits the `Route53` dict inside `self.domain` (hashed later).
    fn write_back_route53(&mut self, r53: &Py) {
        if let Some(d) = self.domain.as_mut().and_then(Py::as_dict_mut) {
            d.set("Route53", r53.clone());
        }
    }
}

#[derive(Default)]
struct DomainOut {
    resources: Vec<CfnResource>,
    record_set_group: Option<CfnResource>,
    access_association: Option<CfnResource>,
}

fn basepaths(d: &PyDict) -> Option<Py> {
    match d.get("BasePath") {
        Some(b @ Py::Str { .. }) if b.truthy() => Some(Py::List(vec![b.clone()])),
        Some(b @ Py::List(_)) if b.truthy() => Some(b.clone()),
        _ => None,
    }
}

fn set_optional_domain_properties(r: &mut CfnResource, d: &PyDict) {
    for k in [
        "SecurityPolicy",
        "EndpointAccessMode",
        "Policy",
        "OwnershipVerificationCertificateArn",
    ] {
        if let Some(v) = d.get(k).filter(|v| v.truthy()) {
            r.set(k, v.to_value());
        }
    }
}

/// `_construct_record_sets_for_domain`.
fn record_sets(domain: &Py, target: &str, r53: &mut Py) -> Vec<Value> {
    let mut alias = Map::new();
    if let Some(h) = r53.get("EvaluateTargetHealth").filter(|v| **v != Py::None) {
        alias.insert("EvaluateTargetHealth".into(), h.to_value());
    }
    match domain.get("EndpointConfiguration").and_then(Py::as_str) {
        Some("REGIONAL") => {
            alias.insert(
                "HostedZoneId".into(),
                json!({"Fn::GetAtt": [target, "RegionalHostedZoneId"]}),
            );
            alias.insert(
                "DNSName".into(),
                json!({"Fn::GetAtt": [target, "RegionalDomainName"]}),
            );
        }
        Some("EDGE") => {
            if r53
                .get("DistributionDomainName")
                .is_none_or(|v| *v == Py::None)
            {
                let v = Py::from_plain(&json!({"Fn::GetAtt": [target, "DistributionDomainName"]}));
                r53.as_dict_mut().unwrap().set("DistributionDomainName", v);
            }
            alias.insert("HostedZoneId".into(), Value::from("Z2FDTNDATAQYW2"));
            alias.insert(
                "DNSName".into(),
                r53.get("DistributionDomainName").unwrap().to_value(),
            );
        }
        _ => {
            alias.insert(
                "HostedZoneId".into(),
                r53.get("VpcEndpointHostedZoneId")
                    .map(Py::to_value)
                    .unwrap_or(Value::Null),
            );
            alias.insert(
                "DNSName".into(),
                r53.get("VpcEndpointDomainName")
                    .map(Py::to_value)
                    .unwrap_or(Value::Null),
            );
        }
    }
    let name = domain
        .get("DomainName")
        .map(Py::to_value)
        .unwrap_or(Value::Null);
    let mk = |ty: &str| {
        let mut rs = Map::new();
        rs.insert("Name".into(), name.clone());
        rs.insert("Type".into(), Value::from(ty));
        rs.insert("AliasTarget".into(), Value::Object(alias.clone()));
        for k in ["Region", "SetIdentifier"] {
            if let Some(v) = r53.get(k).filter(|v| **v != Py::None) {
                rs.insert(k.into(), v.to_value());
            }
        }
        Value::Object(rs)
    };
    let mut out = vec![mk("A")];
    if r53.get("IpV6") == Some(&Py::Bool(true)) {
        out.push(mk("AAAA"));
    }
    out
}

/// `_set_endpoint_configuration`.
fn set_endpoint_configuration(r: &mut CfnResource, value: &Value) -> TResult<()> {
    match value
        .as_object()
        .filter(|m| m.get("Type").is_some_and(crate::util::truthy))
    {
        Some(m) => {
            let t = m["Type"].clone();
            r.set("Parameters", json!({"endpointConfigurationTypes": t}));
            let mut ec = json!({"Types": [t]});
            if m.contains_key("VPCEndpointIds") && m.contains_key("VpcEndpointIds") {
                return Err(res_err(&r.logical_id, "'VPCEndpointIds' and 'VpcEndpointIds' cannot be used together in EndpointConfiguration."));
            }
            if m.contains_key("VPCEndpointIds") || m.contains_key("VpcEndpointIds") {
                let v = m
                    .get("VPCEndpointIds")
                    .filter(|v| crate::util::truthy(v))
                    .or_else(|| m.get("VpcEndpointIds"))
                    .cloned()
                    .unwrap_or(Value::Null);
                ec["VpcEndpointIds"] = v;
            }
            if let Some(ip) = m.get("IpAddressType") {
                ec["IpAddressType"] = ip.clone();
            }
            r.set("EndpointConfiguration", ec);
        }
        None => {
            r.set("EndpointConfiguration", json!({"Types": [value]}));
            r.set("Parameters", json!({"endpointConfigurationTypes": value}));
        }
    }
    Ok(())
}

/// `ApiGatewayResponse(...).generate_swagger()`.
fn gateway_response(api_id: &str, params: &Py, templates: &Py, status: &Py) -> TResult<Py> {
    if let Some(d) = params.as_dict().filter(|_| params.truthy()) {
        for k in d.keys() {
            if !["Headers", "Paths", "QueryStrings"].contains(&k.as_str()) {
                return Err(res_err(
                    api_id,
                    format!("Invalid gateway response parameter '{k}'"),
                ));
            }
        }
    }
    let status_str = match status {
        Py::None => None,
        // `str(status_code)` is a plain `str` even for a `Py27UniStr`.
        other => Some(Py::s(py_str(other))),
    };
    if status.truthy()
        && !Regex::new(r"^[0-9]{1,3}$")
            .unwrap()
            .is_match(status_str.as_ref().unwrap().as_str().unwrap())
    {
        return Err(res_err(api_id, "Property 'StatusCode' must be numeric"));
    }
    let params = if params.truthy() {
        params.clone()
    } else {
        Py::Dict(PyDict::py27())
    };
    let templates = if templates.truthy() {
        templates.clone()
    } else {
        Py::Dict(PyDict::py27())
    };
    let mut prefixed = PyDict::py27();
    for (prop, prefix) in [
        ("Headers", "header."),
        ("Paths", "path."),
        ("QueryStrings", "querystring."),
    ] {
        let v = params
            .get(prop)
            .cloned()
            .unwrap_or(Py::Dict(PyDict::plain()));
        model::expect(
            Some(&v.to_value()),
            At::Resource(api_id),
            &format!("ResponseParameters.{prop}"),
            Expected::Map,
            None,
        )?;
        let d = v.as_dict().unwrap();
        for (k, val) in d.iter() {
            prefixed.insert_key(
                &format!("gatewayresponse.{prefix}{k}"),
                d.key_is_uni(&k),
                val.clone(),
            );
        }
    }
    let mut s = PyDict::py27();
    s.set("responseParameters", Py::Dict(prefixed));
    s.set("responseTemplates", templates);
    if let Some(sc) = status_str.filter(Py::truthy) {
        s.set("statusCode", sc);
    }
    Ok(Py::Dict(s))
}

/// Entries in the iteration order of a `Py27Dict` built by inserting them in order.
fn py27_ordered<T>(items: Vec<(Py, T)>) -> Vec<(Py, T)> {
    let keys: Vec<String> = items
        .iter()
        .map(|(k, _)| k.as_str().unwrap_or_default().to_owned())
        .collect();
    let order = sam_template::py27::py27_order(&keys);
    let mut items: Vec<Option<(Py, T)>> = items.into_iter().map(Some).collect();
    order
        .iter()
        .filter_map(|k| {
            let i = keys.iter().position(|x| x == k)?;
            items[i].take()
        })
        .collect()
}

fn py_type_name(v: &Py) -> &'static str {
    match v {
        Py::None => "NoneType",
        Py::Bool(_) => "bool",
        Py::Num(n) if n.is_f64() => "float",
        Py::Num(_) => "int",
        Py::Str { .. } => "str",
        Py::List(_) => "list",
        Py::Dict(_) => "dict",
    }
}

/// `Translator._get_function_names`, computed over every Function (they are all
/// translated before any Api): `{api_id: "".join(str(resolved FunctionName))}`.
fn function_names(ctx: &Ctx<'_>) -> std::collections::HashMap<String, String> {
    let mut out: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for r in ctx.sam_resources().values() {
        if r.get("Type").and_then(Value::as_str).map(str::trim) != Some("AWS::Serverless::Function")
        {
            continue;
        }
        let props = r.get("Properties");
        let Some(Value::Object(events)) = props.and_then(|p| p.get("Events")) else {
            continue;
        };
        for e in events.values() {
            let ep = e.get("Properties");
            let Some(rid) = ep
                .and_then(|p| p.get("RestApiId"))
                .filter(|v| crate::util::truthy(v))
            else {
                continue;
            };
            if e.get("Type").and_then(Value::as_str) != Some("Api") {
                continue;
            }
            let Some(Value::String(api)) =
                crate::resources::api_plugins::rest_api_id_string(Some(rid))
            else {
                continue;
            };
            let Some(raw) = props.and_then(|p| p.get("FunctionName")) else {
                continue;
            };
            let Ok(name) = ctx.intrinsics.resolved(raw) else {
                continue;
            };
            if !crate::util::truthy(&name) {
                continue;
            }
            out.entry(api).or_default().push_str(&match &name {
                Value::String(s) => s.clone(),
                other => Py::from_template(other).repr(),
            });
        }
    }
    out
}
