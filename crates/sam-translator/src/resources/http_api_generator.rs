//! `HttpApiGenerator` (upstream `model/api/http_api_generator.py`), the parts of its
//! `ApiV2Generator` base it uses (custom domains, Route53, authorizer permissions), and
//! `ApiGatewayV2Authorizer` (`model/apigatewayv2.py`).

use indexmap::IndexMap;
use sam_template::logical_id::LogicalIdGenerator;
use serde_json::{json, Map, Value};

use crate::error::{resource_err, TResult};
use crate::model::{expect, At, CfnResource, Expected};
use crate::resources::api_state::RecordSetGroups;
use crate::resources::api_v2_domain::{self, DomainOwner};
use crate::resources::open_api::{self, is_intrinsic, is_no_value, OpenApiEditor};
use crate::translator::Ctx;
use crate::util::truthy;

pub const DEFAULT_STAGE_NAME: &str = "$default";
const HTTP_API_TAG_NAME: &str = "httpapi:createdBy";
const X_AUTHORIZER: &str = "x-amazon-apigateway-authorizer";

fn present(m: &Map<String, Value>, k: &str) -> Option<Value> {
    m.get(k).filter(|v| !v.is_null()).cloned()
}

// ---------------------------------------------------------------------------------------
// ApiGatewayV2Authorizer.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthType {
    AwsIam,
    Jwt,
    Request,
}

/// `ApiGatewayV2Authorizer` (HTTP API flavour).
#[derive(Debug, Clone, Default)]
pub struct Authorizer {
    api_logical_id: String,
    name: String,
    authorization_scopes: Option<Value>,
    jwt_configuration: Option<Value>,
    id_source: Option<Value>,
    pub function_arn: Option<Value>,
    function_invoke_role: Option<Value>,
    identity: Option<Value>,
    authorizer_payload_format_version: Option<Value>,
    enable_simple_responses: Option<Value>,
    is_aws_iam_authorizer: bool,
    pub enable_function_default_permissions: Option<Value>,
}

impl open_api::SecurityScheme for Authorizer {
    fn authorization_scopes(&self) -> Option<&Value> {
        self.authorization_scopes.as_ref()
    }
}

/// Maps internal attr name to (display name, hint), upstream `PROPERTY_DISPLAY` order.
const PROPERTY_DISPLAY: &[(&str, &str, &str)] = &[
    (
        "authorization_scopes",
        "AuthorizationScopes",
        "OAuth2 Authorizer",
    ),
    ("jwt_configuration", "JwtConfiguration", "OAuth2 Authorizer"),
    (
        "id_source",
        "IdentitySource",
        "OAuth2 Authorizer. For Lambda Authorizer, use the 'Identity' property instead",
    ),
    ("function_arn", "FunctionArn", "Lambda Authorizer"),
    (
        "function_invoke_role",
        "FunctionInvokeRole",
        "Lambda Authorizer",
    ),
    ("identity", "Identity", "Lambda Authorizer"),
    (
        "authorizer_payload_format_version",
        "AuthorizerPayloadFormatVersion",
        "Lambda Authorizer",
    ),
    (
        "enable_simple_responses",
        "EnableSimpleResponses",
        "Lambda Authorizer",
    ),
    (
        "enable_function_default_permissions",
        "EnableFunctionDefaultPermissions",
        "Lambda Authorizer",
    ),
];

impl Authorizer {
    fn aws_iam() -> Self {
        Authorizer {
            is_aws_iam_authorizer: true,
            ..Default::default()
        }
    }

    /// `ApiGatewayV2Authorizer(api_logical_id=..., name=..., ...)` from an `Authorizers` entry.
    fn from_config(api_logical_id: &str, name: &str, a: &Map<String, Value>) -> TResult<Self> {
        let jwt = match present(a, "JwtConfiguration").filter(truthy) {
            None => None,
            Some(j) => {
                let m = expect(
                    Some(&j),
                    At::Resource(api_logical_id),
                    "JwtConfiguration",
                    Expected::Map,
                    None,
                )?
                .as_object()
                .unwrap();
                Some(Value::Object(
                    m.iter()
                        .map(|(k, v)| (k.to_lowercase(), v.clone()))
                        .collect(),
                ))
            }
        };
        let auth = Authorizer {
            api_logical_id: api_logical_id.to_owned(),
            name: name.to_owned(),
            authorization_scopes: present(a, "AuthorizationScopes"),
            jwt_configuration: jwt,
            id_source: present(a, "IdentitySource"),
            function_arn: present(a, "FunctionArn"),
            function_invoke_role: present(a, "FunctionInvokeRole"),
            identity: present(a, "Identity"),
            authorizer_payload_format_version: present(a, "AuthorizerPayloadFormatVersion"),
            enable_simple_responses: present(a, "EnableSimpleResponses"),
            is_aws_iam_authorizer: false,
            enable_function_default_permissions: present(a, "EnableFunctionDefaultPermissions"),
        };
        auth.validate_input_parameters()?;
        let id = api_logical_id;
        match auth.auth_type() {
            AuthType::Jwt => {
                if !auth.id_source.as_ref().is_some_and(truthy) {
                    return resource_err(
                        id,
                        format!("{name} OAuth2 Authorizer must define 'IdentitySource'."),
                    );
                }
            }
            AuthType::Request => {
                if !auth.function_arn.as_ref().is_some_and(truthy) {
                    return resource_err(
                        id,
                        format!("{name} Lambda Authorizer must define 'FunctionArn'."),
                    );
                }
                if !auth
                    .authorizer_payload_format_version
                    .as_ref()
                    .is_some_and(truthy)
                {
                    return resource_err(
                        id,
                        format!(
                            "{name} Lambda Authorizer must define 'AuthorizerPayloadFormatVersion'."
                        ),
                    );
                }
            }
            AuthType::AwsIam => {}
        }
        if let Some(p) = &auth.enable_function_default_permissions {
            expect(
                Some(p),
                At::Resource(id),
                &format!("Authorizers.{name}.EnableFunctionDefaultPermissions"),
                Expected::Boolean,
                None,
            )?;
        }
        Ok(auth)
    }

    fn auth_type(&self) -> AuthType {
        if self.is_aws_iam_authorizer {
            AuthType::AwsIam
        } else if self.jwt_configuration.as_ref().is_some_and(truthy) {
            AuthType::Jwt
        } else {
            AuthType::Request
        }
    }

    fn attr(&self, name: &str) -> Option<&Value> {
        match name {
            "authorization_scopes" => self.authorization_scopes.as_ref(),
            "jwt_configuration" => self.jwt_configuration.as_ref(),
            "id_source" => self.id_source.as_ref(),
            "function_arn" => self.function_arn.as_ref(),
            "function_invoke_role" => self.function_invoke_role.as_ref(),
            "identity" => self.identity.as_ref(),
            "authorizer_payload_format_version" => self.authorizer_payload_format_version.as_ref(),
            "enable_simple_responses" => self.enable_simple_responses.as_ref(),
            "enable_function_default_permissions" => {
                self.enable_function_default_permissions.as_ref()
            }
            _ => None,
        }
    }

    /// `_validate_input_parameters`.
    fn validate_input_parameters(&self) -> TResult<()> {
        let t = self.auth_type();
        if self
            .authorization_scopes
            .as_ref()
            .is_some_and(|s| !s.is_array())
        {
            return resource_err(&self.api_logical_id, "AuthorizationScopes must be a list.");
        }
        let allowed: &[&str] = match t {
            AuthType::Jwt => &["authorization_scopes", "jwt_configuration", "id_source"],
            AuthType::Request => &[
                "function_arn",
                "function_invoke_role",
                "identity",
                "authorizer_payload_format_version",
                "enable_simple_responses",
                "enable_function_default_permissions",
            ],
            AuthType::AwsIam => &[],
        };
        for (attr, display, hint) in PROPERTY_DISPLAY {
            if self.attr(attr).is_some() && !allowed.contains(attr) {
                return resource_err(
                    &self.api_logical_id,
                    format!("{display} is only supported for {hint}."),
                );
            }
        }
        Ok(())
    }

    /// `generate_openapi`.
    pub fn generate_openapi(&self, partition: &str) -> TResult<Value> {
        Ok(match self.auth_type() {
            AuthType::AwsIam => json!({
                "type": "apiKey",
                "name": "Authorization",
                "in": "header",
                "x-amazon-apigateway-authtype": "awsSigv4",
            }),
            AuthType::Jwt => json!({
                "type": "oauth2",
                X_AUTHORIZER: {
                    "jwtConfiguration": self.jwt_configuration,
                    "identitySource": self.id_source,
                    "type": "jwt",
                },
            }),
            AuthType::Request => {
                let mut a = Map::new();
                a.insert("type".into(), "request".into());
                a.insert(
                    "authorizerUri".into(),
                    json!({"Fn::Sub": [
                        format!("arn:{partition}:apigateway:${{AWS::Region}}:lambda:path/2015-03-31/functions/${{__FunctionArn__}}/invocations"),
                        {"__FunctionArn__": self.function_arn},
                    ]}),
                );
                if let Some(r) = self
                    .function_invoke_role
                    .as_ref()
                    .filter(|r| truthy(r) && r.as_str() != Some("NONE"))
                {
                    a.insert("authorizerCredentials".into(), r.clone());
                }
                if let Some(identity) = self.identity.as_ref().filter(|i| truthy(i)) {
                    let id = expect(
                        Some(identity),
                        At::Resource(&self.api_logical_id),
                        &format!("Auth.Authorizers.{}.Identity", self.name),
                        Expected::Map,
                        None,
                    )?
                    .as_object()
                    .unwrap();
                    if let Some(r) = present(id, "ReauthorizeEvery") {
                        a.insert("authorizerResultTtlInSeconds".into(), r);
                    }
                    a.insert(
                        "identitySource".into(),
                        Value::Array(self.identity_source(id)?),
                    );
                }
                a.insert(
                    "authorizerPayloadFormatVersion".into(),
                    self.authorizer_payload_format_version
                        .clone()
                        .unwrap_or(Value::Null),
                );
                if let Some(s) = self.enable_simple_responses.as_ref().filter(|s| truthy(s)) {
                    a.insert("enableSimpleResponses".into(), s.clone());
                }
                json!({"type": "apiKey", "name": "Unused", "in": "header", X_AUTHORIZER: a})
            }
        })
    }

    /// `_get_identity_source`.
    fn identity_source(&self, identity: &Map<String, Value>) -> TResult<Vec<Value>> {
        let mut out = Vec::new();
        let base = format!("Authorizers.{}.Identity", self.name);
        for (prefix, prop) in [
            ("$request.header.", "Headers"),
            ("$request.querystring.", "QueryStrings"),
            ("$stageVariables.", "StageVariables"),
            ("$context.", "Context"),
        ] {
            let Some(values) = identity.get(prop).filter(|v| truthy(v)) else {
                continue;
            };
            let key = format!("{base}.{prop}");
            let list = expect(
                Some(values),
                At::Resource(&self.api_logical_id),
                &key,
                Expected::List,
                None,
            )?;
            for (i, item) in list.as_array().unwrap().iter().enumerate() {
                expect(
                    Some(item),
                    At::Resource(&self.api_logical_id),
                    &format!("{key}[{i}]"),
                    Expected::String,
                    None,
                )?;
                out.push(Value::from(format!("{prefix}{}", item.as_str().unwrap())));
            }
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------------------
// HttpApiGenerator.

/// Constructor arguments of `HttpApiGenerator`.
pub struct HttpApiGenerator<'a, 'b> {
    pub logical_id: String,
    pub stage_variables: Option<Value>,
    pub depends_on: Option<Value>,
    pub definition_body: Option<Value>,
    pub definition_uri: Option<Value>,
    pub name: Option<Value>,
    pub stage_name: Option<Value>,
    pub tags: Option<Value>,
    pub auth: Option<Value>,
    pub cors_configuration: Option<Value>,
    pub access_log_settings: Option<Value>,
    pub route_settings: Option<Value>,
    pub default_route_settings: Option<Value>,
    pub resource_attributes: Map<String, Value>,
    pub passthrough_resource_attributes: Map<String, Value>,
    pub domain: Option<Value>,
    pub fail_on_warnings: Option<Value>,
    pub description: Option<Value>,
    pub disable_execute_api_endpoint: Option<Value>,
    pub ctx: &'a Ctx<'b>,
}

/// What `HttpApiGenerator.to_cloudformation` returns, plus the (mutated) tags.
pub struct Generated {
    pub http_api: CfnResource,
    pub stage: Option<CfnResource>,
    pub domain: Option<CfnResource>,
    pub basepath_mappings: Vec<CfnResource>,
    pub route53: Option<CfnResource>,
    pub permissions: Vec<CfnResource>,
    /// `self.tags` after `_add_tags` (the same dict as `SamHttpApi.Tags` when one was given).
    pub tags: Option<Value>,
}

fn t(v: &Option<Value>) -> bool {
    v.as_ref().is_some_and(truthy)
}

impl HttpApiGenerator<'_, '_> {
    fn err<T>(&self, msg: impl AsRef<str>) -> TResult<T> {
        resource_err(&self.logical_id, msg)
    }

    fn body_is_valid(&self) -> bool {
        self.definition_body
            .as_ref()
            .is_some_and(OpenApiEditor::is_valid)
    }

    fn editor(&self) -> TResult<OpenApiEditor<'_>> {
        OpenApiEditor::new(self.definition_body.as_ref())
    }

    /// `to_cloudformation(route53_record_set_groups)`.
    pub fn to_cloudformation(mut self, groups: &mut RecordSetGroups) -> TResult<Generated> {
        if !t(&self.stage_name) {
            self.stage_name = Some(Value::from(DEFAULT_STAGE_NAME));
        }
        let http_api = self.construct_http_api()?;
        let (domain, basepath_mappings, route53) = self.construct_api_domain(&http_api, groups)?;
        let permissions = self.construct_authorizer_lambda_permission(&http_api)?;
        let stage = self.construct_stage();
        Ok(Generated {
            http_api,
            stage: Some(stage),
            domain,
            basepath_mappings,
            route53,
            permissions,
            tags: self.tags,
        })
    }

    fn construct_http_api(&mut self) -> TResult<CfnResource> {
        let mut api = CfnResource::with_attributes(
            &self.logical_id,
            "AWS::ApiGatewayV2::Api",
            &self.resource_attributes,
        );
        api.depends_on = self.depends_on.clone();
        if t(&self.definition_uri) && t(&self.definition_body) {
            return self
                .err("Specify either 'DefinitionUri' or 'DefinitionBody' property and not both.");
        }
        if t(&self.cors_configuration) {
            self.add_cors()?;
        }
        self.add_auth()?;
        self.add_tags()?;
        if t(&self.fail_on_warnings) {
            api.set("FailOnWarnings", self.fail_on_warnings.clone());
        }
        if self.disable_execute_api_endpoint.is_some() {
            self.add_endpoint_configuration()?;
        }
        self.add_title()?;
        self.add_description()?;
        self.update_default_path();

        if let Some(uri) = self.definition_uri.clone().filter(truthy) {
            api.set("BodyS3Location", self.construct_body_s3_dict(&uri)?);
        } else if t(&self.definition_body) {
            api.set("Body", self.definition_body.clone());
        } else {
            return self.err(
                "'DefinitionUri' or 'DefinitionBody' are required properties of an 'AWS::Serverless::HttpApi'. Add a value for one of these properties or add a 'HttpApi' event to an 'AWS::Serverless::Function'.",
            );
        }
        Ok(api)
    }

    fn add_endpoint_configuration(&mut self) -> TResult<()> {
        if !t(&self.definition_body) {
            return self
                .err("DisableExecuteApiEndpoint works only within 'DefinitionBody' property.");
        }
        let mut editor = self.editor()?;
        editor.add_endpoint_config(self.disable_execute_api_endpoint.as_ref().unwrap())?;
        self.definition_body = Some(editor.openapi());
        Ok(())
    }

    fn add_cors(&mut self) -> TResult<()> {
        const FIELDS: [&str; 6] = [
            "AllowMethods",
            "AllowHeaders",
            "AllowOrigins",
            "MaxAge",
            "ExposeHeaders",
            "AllowCredentials",
        ];
        if !t(&self.definition_body) {
            return self.err(
                "Cors works only with inline OpenApi specified in 'DefinitionBody' property.",
            );
        }
        let cors = self.cors_configuration.clone().unwrap();
        let mut props: Map<String, Value> = Map::new();
        match &cors {
            Value::Bool(_) => {
                props.insert("AllowOrigins".into(), json!(["*"]));
            }
            c if is_intrinsic(c) => {
                props.insert("AllowOrigins".into(), c.clone());
            }
            Value::Object(m) => {
                let keys = self
                    .ctx
                    .api
                    .http_keys(&self.logical_id, &["CorsConfiguration"], m);
                for k in keys {
                    if !FIELDS.contains(&k.as_str()) {
                        return self.err(format!("Invalid key '{k}' for 'Cors' property."));
                    }
                }
                props = m.clone();
            }
            _ => return self.err("Invalid value for 'Cors' property."),
        }
        if !self.body_is_valid() {
            return self.err(
                "Unable to add Cors configuration because 'DefinitionBody' does not contain a valid OpenApi definition.",
            );
        }
        if props.get("AllowCredentials") == Some(&Value::Bool(true))
            && props.get("AllowOrigins") == Some(&json!(["*"]))
        {
            return self.err(
                "Unable to add Cors configuration because 'AllowCredentials' can not be true when 'AllowOrigin' is \"'*'\" or not set.",
            );
        }
        let mut editor = self.editor()?;
        editor.add_cors(
            props.get("AllowOrigins"),
            props.get("AllowHeaders"),
            props.get("AllowMethods"),
            props.get("ExposeHeaders"),
            props.get("MaxAge"),
            Some(props.get("AllowCredentials").unwrap_or(&Value::Bool(false))),
        )?;
        self.definition_body = Some(editor.openapi());
        Ok(())
    }

    fn update_default_path(&mut self) {
        if !t(&self.fail_on_warnings) || !t(&self.definition_body) {
            return;
        }
        if let Some(Value::Object(paths)) = self
            .definition_body
            .as_mut()
            .and_then(|b| b.get_mut("paths"))
        {
            if let Some(v) = paths.shift_remove(DEFAULT_STAGE_NAME) {
                paths.insert(format!("/{DEFAULT_STAGE_NAME}"), v);
            }
        }
    }

    fn add_auth(&mut self) -> TResult<()> {
        if !t(&self.auth) {
            return Ok(());
        }
        if !t(&self.definition_body) {
            return self.err(
                "Auth works only with inline OpenApi specified in the 'DefinitionBody' property.",
            );
        }
        let auth = self.auth.clone().unwrap();
        let empty = Map::new();
        let am = auth.as_object().unwrap_or(&empty);
        if !am.keys().all(|k| {
            ["Authorizers", "DefaultAuthorizer", "EnableIamAuthorizer"].contains(&k.as_str())
        }) {
            return self.err("Invalid value for 'Auth' property");
        }
        if !self.body_is_valid() {
            return self.err(
                "Unable to add Auth configuration because 'DefinitionBody' does not contain a valid OpenApi definition.",
            );
        }
        let mut editor = self.editor()?;
        let authorizers =
            self.get_authorizers(am.get("Authorizers"), am.get("EnableIamAuthorizer"))?;
        for (name, a) in &authorizers {
            editor.add_security_scheme(name, a.generate_openapi(self.ctx.partition)?);
        }
        self.set_default_authorizer(&mut editor, &authorizers, am.get("DefaultAuthorizer"))?;
        self.definition_body = Some(editor.openapi());
        Ok(())
    }

    fn add_tags(&mut self) -> TResult<()> {
        if t(&self.tags) && !t(&self.definition_body) {
            return self.err(
                "Tags works only with inline OpenApi specified in the 'DefinitionBody' property.",
            );
        }
        if !t(&self.definition_body) {
            return Ok(());
        }
        if t(&self.tags) && !self.body_is_valid() {
            return self.err(
                "Unable to add `Tags` because 'DefinitionBody' does not contain a valid OpenApi definition.",
            );
        }
        if !self.body_is_valid() {
            return Ok(());
        }
        // `if not self.tags: self.tags = {}`: only a non-empty Tags is still the template's
        // (for a converted HttpApi, a `Py27Dict`) when `httpapi:createdBy` is added to it.
        let own = t(&self.tags);
        if !own {
            self.tags = Some(Value::Object(Map::new()));
        }
        if let Some(Value::Object(m)) = &mut self.tags {
            m.insert(HTTP_API_TAG_NAME.into(), "SAM".into());
        }
        let mut editor = self.editor()?;
        if let Some(Value::Object(m)) = &self.tags {
            if own {
                let order = self.ctx.api.http_keys(&self.logical_id, &["Tags"], m);
                let ordered: Map<String, Value> = order
                    .into_iter()
                    .map(|k| (k.clone(), m[&k].clone()))
                    .collect();
                editor.add_tags(&ordered)?;
            } else {
                editor.add_tags(m)?;
            }
        }
        self.definition_body = Some(editor.openapi());
        Ok(())
    }

    fn construct_authorizer_lambda_permission(
        &self,
        http_api: &CfnResource,
    ) -> TResult<Vec<CfnResource>> {
        let Some(auth) = self.auth.as_ref().filter(|a| truthy(a)) else {
            return Ok(vec![]);
        };
        let authorizers =
            self.get_authorizers(auth.get("Authorizers"), auth.get("EnableIamAuthorizer"))?;
        let mut out = Vec::new();
        for (name, a) in &authorizers {
            let Some(arn) = a.function_arn.as_ref().filter(|f| truthy(f)) else {
                continue;
            };
            if !a
                .enable_function_default_permissions
                .as_ref()
                .is_some_and(truthy)
            {
                continue;
            }
            out.push(self.authorizer_permission(
                &format!("{}{name}AuthorizerPermission", self.logical_id),
                arn,
                http_api.ref_(),
            ));
        }
        Ok(out)
    }

    /// `_get_authorizer_permission`.
    fn authorizer_permission(&self, id: &str, arn: &Value, api_id: Value) -> CfnResource {
        let mut p = CfnResource::with_attributes(
            id,
            "AWS::Lambda::Permission",
            &self.passthrough_resource_attributes,
        );
        p.set("Action", Value::from("lambda:InvokeFunction"));
        p.set("FunctionName", arn.clone());
        p.set("Principal", Value::from("apigateway.amazonaws.com"));
        p.set(
            "SourceArn",
            json!({"Fn::Sub": [
                "arn:${AWS::Partition}:execute-api:${AWS::Region}:${AWS::AccountId}:${__ApiId__}/authorizers/*",
                {"__ApiId__": api_id},
            ]}),
        );
        p
    }

    fn set_default_authorizer(
        &self,
        editor: &mut OpenApiEditor<'_>,
        authorizers: &IndexMap<String, Authorizer>,
        default: Option<&Value>,
    ) -> TResult<()> {
        let Some(default) = default.filter(|d| truthy(d)) else {
            return Ok(());
        };
        if is_no_value(default) {
            return Ok(());
        }
        let d = expect(
            Some(default),
            At::Resource(&self.logical_id),
            "Auth.DefaultAuthorizer",
            Expected::String,
            None,
        )?
        .as_str()
        .unwrap();
        if !authorizers.contains_key(d) {
            return self.err(format!(
                "Unable to set DefaultAuthorizer because '{d}' was not defined in 'Authorizers'."
            ));
        }
        for path in editor.iter_on_path() {
            editor.set_path_default_authorizer(&path, d, authorizers)?;
        }
        Ok(())
    }

    /// `_get_authorizers`.
    fn get_authorizers(
        &self,
        config: Option<&Value>,
        enable_iam: Option<&Value>,
    ) -> TResult<IndexMap<String, Authorizer>> {
        let mut out = IndexMap::new();
        if enable_iam == Some(&Value::Bool(true)) {
            out.insert("AWS_IAM".to_owned(), Authorizer::aws_iam());
        }
        let Some(config) = config.filter(|c| truthy(c)) else {
            return Ok(out);
        };
        let id = &self.logical_id;
        let m = expect(
            Some(config),
            At::Resource(id),
            "Auth.Authorizers",
            Expected::Map,
            None,
        )?;
        let m = m.as_object().unwrap();
        for name in self.ctx.api.http_keys(id, &["Auth", "Authorizers"], m) {
            let name = &name;
            let a = expect(
                Some(&m[name]),
                At::Resource(id),
                &format!("Auth.Authorizers.{name}"),
                Expected::Map,
                None,
            )?
            .as_object()
            .unwrap();
            if a.contains_key("OpenIdConnectUrl") {
                return self.err(format!(
                    "'OpenIdConnectUrl' is no longer a supported property for authorizer '{name}'. Please refer to the AWS SAM documentation."
                ));
            }
            out.insert(name.clone(), Authorizer::from_config(id, name, a)?);
        }
        Ok(out)
    }

    /// `_construct_body_s3_dict`.
    fn construct_body_s3_dict(&self, uri: &Value) -> TResult<Value> {
        let (bucket, key, version) = match uri {
            Value::Object(m) => {
                if !m.get("Bucket").is_some_and(truthy) || !m.get("Key").is_some_and(truthy) {
                    return self.err(
                        "'DefinitionUri' requires Bucket and Key properties to be specified.",
                    );
                }
                (
                    m["Bucket"].clone(),
                    m["Key"].clone(),
                    m.get("Version").cloned(),
                )
            }
            other => {
                let parsed = other
                    .as_str()
                    .and_then(crate::resources::function::parse_s3_uri);
                let Some((b, k, v)) = parsed else {
                    return self.err(
                        "'DefinitionUri' is not a valid S3 Uri of the form 's3://bucket/key' with optional versionId query parameter.",
                    );
                };
                (Value::from(b), Value::from(k), v.map(Value::from))
            }
        };
        let mut out = Map::new();
        out.insert("Bucket".into(), bucket);
        out.insert("Key".into(), key);
        if let Some(v) = version {
            out.insert("Version".into(), v);
        }
        Ok(Value::Object(out))
    }

    fn construct_stage(&self) -> CfnResource {
        let stage_name = self.stage_name.clone().unwrap();
        let prefix = stage_name.as_str().unwrap_or("");
        let id = if !prefix.is_empty() && prefix.chars().all(char::is_alphanumeric) {
            format!("{}{prefix}Stage", self.logical_id)
        } else if prefix == DEFAULT_STAGE_NAME {
            format!("{}ApiGatewayDefaultStage", self.logical_id)
        } else {
            LogicalIdGenerator::new(
                format!("{}Stage", self.logical_id),
                Some(&Value::from(prefix)),
                None,
            )
            .gen()
        };
        let mut s = CfnResource::with_attributes(
            id,
            "AWS::ApiGatewayV2::Stage",
            &self.passthrough_resource_attributes,
        );
        s.set("ApiId", json!({"Ref": self.logical_id}));
        s.set("StageName", stage_name);
        s.set("StageVariables", self.stage_variables.clone());
        s.set("AccessLogSettings", self.access_log_settings.clone());
        s.set("DefaultRouteSettings", self.default_route_settings.clone());
        s.set("Tags", self.tags.clone());
        s.set("AutoDeploy", Value::Bool(true));
        s.set("RouteSettings", self.route_settings.clone());
        s
    }

    fn deep_get_err(&self, ex: String, trailing_quote: bool) -> String {
        if trailing_quote {
            format!("Invalid 'DefinitionBody': {ex}'.")
        } else {
            format!("Invalid 'DefinitionBody': {ex}.")
        }
    }

    fn add_description(&mut self) -> TResult<()> {
        let Some(description) = self.description.clone().filter(truthy) else {
            return Ok(());
        };
        let Some(body) = self.definition_body.as_ref().filter(|b| truthy(b)) else {
            return self.err(
                "Description works only with inline OpenApi specified in the 'DefinitionBody' property.",
            );
        };
        match open_api::dict_deep_get(body, "info.description") {
            Err(e) => return self.err(self.deep_get_err(e, true)),
            Ok(Some(d)) if truthy(d) => {
                return self.err(
                    "Unable to set Description because it is already defined within inline OpenAPI specified in the 'DefinitionBody' property.",
                )
            }
            Ok(_) => {}
        }
        let mut editor = self.editor()?;
        editor.add_description(&description);
        self.definition_body = Some(editor.openapi());
        Ok(())
    }

    fn add_title(&mut self) -> TResult<()> {
        let Some(name) = self.name.clone().filter(truthy) else {
            return Ok(());
        };
        let Some(body) = self.definition_body.as_ref().filter(|b| truthy(b)) else {
            return self.err(
                "Name works only with inline OpenApi specified in the 'DefinitionBody' property.",
            );
        };
        match open_api::dict_deep_get(body, "info.title") {
            Err(e) => return self.err(self.deep_get_err(e, false)),
            Ok(title) if title != Some(&open_api::default_title()) => {
                return self.err(
                    "Unable to set Name because it is already defined within inline OpenAPI specified in the 'DefinitionBody' property.",
                )
            }
            Ok(_) => {}
        }
        let mut editor = self.editor()?;
        editor.add_title(&name);
        self.definition_body = Some(editor.openapi());
        Ok(())
    }

    /// `_construct_api_domain`.
    #[allow(clippy::type_complexity)]
    fn construct_api_domain(
        &mut self,
        api: &CfnResource,
        groups: &mut RecordSetGroups,
    ) -> TResult<(Option<CfnResource>, Vec<CfnResource>, Option<CfnResource>)> {
        let Some(domain) = &self.domain else {
            return Ok((None, vec![], None));
        };
        let owner = DomainOwner {
            logical_id: &self.logical_id,
            attributes: &self.passthrough_resource_attributes,
            tag_name: HTTP_API_TAG_NAME,
        };
        let d = api_v2_domain::construct_api_domain(&owner, domain, api, groups)?;
        self.domain = Some(Value::Object(d.config));
        Ok((Some(d.domain), d.basepath_mappings, d.route53))
    }
}
