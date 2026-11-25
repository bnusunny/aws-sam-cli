//! `AWS::Serverless::GraphQLApi` (upstream `model/sam_resources.py::SamGraphQLApi`,
//! `internal/model/appsync.py`, and the pydantic model
//! `internal/schema_source/aws_serverless_graphqlapi.py`).

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::error::{resource_err, TResult};
use crate::model::{pass, prop_strict, tag_list, CfnResource, Parsed, PropSpec, V};
use crate::policies::docs;
use crate::resources::ResourceKind;
use crate::translator::Ctx;
use crate::util::{truthy, truthy_opt};

static DICT_OR_BOOL: [V; 2] = [V::Dict, V::Bool];

const PROPS: &[PropSpec] = &[
    pass("Name"),
    prop_strict("Tags", false, V::Dict),
    pass("XrayEnabled"),
    prop_strict("Auth", true, V::Dict),
    prop_strict("SchemaInline", false, V::Str),
    prop_strict("SchemaUri", false, V::Str),
    prop_strict("Logging", false, V::OneOf(&DICT_OR_BOOL)),
    prop_strict("DataSources", false, V::Dict),
    prop_strict("Functions", false, V::Dict),
    prop_strict("Resolvers", false, V::Dict),
    prop_strict("ApiKeys", false, V::Dict),
    prop_strict("DomainName", false, V::Dict),
    prop_strict("Cache", false, V::Dict),
    pass("Visibility"),
    pass("OwnerContact"),
    pass("IntrospectionConfig"),
    pass("QueryDepthLimit"),
    pass("ResolverCountLimit"),
];

pub static KIND: ResourceKind = ResourceKind {
    resource_type: "AWS::Serverless::GraphQLApi",
    validate_setattr: false,
    properties: PROPS,
    translate,
    referable: &[],
};

const APPSYNC_PIPELINE_RESOLVER_JS_CODE: &str = "
export function request(ctx) {
    return {};
}

export function response(ctx) {
    return ctx.prev.result;
}
";

// ---------------------------------------------------------------------------------------
// The pydantic (v1) model `aws_serverless_graphqlapi.Properties`.

/// A pydantic field type.
#[derive(Clone, Copy)]
enum Ty {
    /// `PassThroughProp`: anything.
    Pass,
    /// `dict[str, Any]`.
    AnyDict,
    /// `str` (pydantic v1 coerces numbers).
    Str,
    /// `bool` (pydantic v1 coerces 0/1 and "true"/"no"/...).
    Bool,
    Lit(&'static [&'static str]),
    Model(&'static [Field]),
    List(&'static Ty),
    /// `dict[str, T]`.
    Map(&'static Ty),
    /// `Union[...]`: first branch that validates wins.
    Union(&'static [Ty]),
}

#[derive(Clone, Copy)]
struct Field {
    name: &'static str,
    ty: Ty,
    /// `T | None`: may be missing or null.
    optional: bool,
}

const fn req(name: &'static str, ty: Ty) -> Field {
    Field {
        name,
        ty,
        optional: false,
    }
}

const fn opt(name: &'static str, ty: Ty) -> Field {
    Field {
        name,
        ty,
        optional: true,
    }
}

const AUTH_TYPES: &[&str] = &[
    "AWS_IAM",
    "API_KEY",
    "AWS_LAMBDA",
    "OPENID_CONNECT",
    "AMAZON_COGNITO_USER_POOLS",
];
const LAMBDA_AUTHORIZER: &[Field] = &[
    opt("AuthorizerResultTtlInSeconds", Ty::Pass),
    req("AuthorizerUri", Ty::Pass),
    opt("IdentityValidationExpression", Ty::Pass),
];
const OPENID_CONNECT: &[Field] = &[
    opt("AuthTTL", Ty::Pass),
    opt("ClientId", Ty::Pass),
    opt("IatTTL", Ty::Pass),
    opt("Issuer", Ty::Pass),
];
const USER_POOL: &[Field] = &[
    opt("AppIdClientRegex", Ty::Pass),
    opt("AwsRegion", Ty::Pass),
    opt("DefaultAction", Ty::Pass),
    req("UserPoolId", Ty::Pass),
];
const AUTHORIZER: &[Field] = &[
    req("Type", Ty::Lit(AUTH_TYPES)),
    opt("LambdaAuthorizer", Ty::Model(LAMBDA_AUTHORIZER)),
    opt("OpenIDConnect", Ty::Model(OPENID_CONNECT)),
    opt("UserPool", Ty::Model(USER_POOL)),
];
static AUTHORIZER_TY: Ty = Ty::Model(AUTHORIZER);
const AUTH: &[Field] = &[
    AUTHORIZER[0],
    AUTHORIZER[1],
    AUTHORIZER[2],
    AUTHORIZER[3],
    opt("Additional", Ty::List(&AUTHORIZER_TY)),
];
const API_KEY: &[Field] = &[
    opt("ApiKeyId", Ty::Pass),
    opt("Description", Ty::Pass),
    opt("ExpiresOn", Ty::Pass),
];
static API_KEY_TY: Ty = Ty::Model(API_KEY);
const LOGGING: &[Field] = &[
    opt("CloudWatchLogsRoleArn", Ty::Pass),
    opt("ExcludeVerboseContent", Ty::Pass),
    opt("FieldLogLevel", Ty::Pass),
];
const DELTA_SYNC: &[Field] = &[
    req("BaseTableTTL", Ty::Pass),
    req("DeltaSyncTableName", Ty::Pass),
    req("DeltaSyncTableTTL", Ty::Pass),
];
static PERMISSION_TY: Ty = Ty::Lit(&["Read", "Write"]);
const DDB_DATASOURCE: &[Field] = &[
    req("TableName", Ty::Pass),
    opt("ServiceRoleArn", Ty::Pass),
    opt("TableArn", Ty::Pass),
    opt("Permissions", Ty::List(&PERMISSION_TY)),
    opt("Name", Ty::Pass),
    opt("Description", Ty::Pass),
    opt("Region", Ty::Pass),
    opt("DeltaSync", Ty::Model(DELTA_SYNC)),
    opt("UseCallerCredentials", Ty::Pass),
    opt("Versioned", Ty::Pass),
];
static DDB_DATASOURCE_TY: Ty = Ty::Model(DDB_DATASOURCE);
const LAMBDA_DATASOURCE: &[Field] = &[
    req("FunctionArn", Ty::Pass),
    opt("ServiceRoleArn", Ty::Pass),
    opt("Name", Ty::Pass),
    opt("Description", Ty::Pass),
];
static LAMBDA_DATASOURCE_TY: Ty = Ty::Model(LAMBDA_DATASOURCE);
const DATASOURCES: &[Field] = &[
    opt("DynamoDb", Ty::Map(&DDB_DATASOURCE_TY)),
    opt("Lambda", Ty::Map(&LAMBDA_DATASOURCE_TY)),
];
const RUNTIME: &[Field] = &[req("Name", Ty::Pass), req("Version", Ty::Pass)];
const SYNC: &[Field] = &[
    req("ConflictDetection", Ty::Pass),
    opt("ConflictHandler", Ty::Pass),
    opt(
        "LambdaConflictHandlerConfig",
        Ty::Model(&[req("LambdaConflictHandlerArn", Ty::Pass)]),
    ),
];
const FUNCTION: &[Field] = &[
    opt("DataSource", Ty::Union(&[Ty::AnyDict, Ty::Str])),
    opt("Runtime", Ty::Model(RUNTIME)),
    opt("InlineCode", Ty::Pass),
    opt("CodeUri", Ty::Pass),
    opt("Description", Ty::Pass),
    opt("MaxBatchSize", Ty::Pass),
    opt("Name", Ty::Str),
    opt("Id", Ty::Pass),
    opt("Sync", Ty::Model(SYNC)),
];
static FUNCTION_TY: Ty = Ty::Model(FUNCTION);
static PASS_TY: Ty = Ty::Pass;
static STR_TY: Ty = Ty::Str;
const CACHING: &[Field] = &[req("Ttl", Ty::Pass), opt("CachingKeys", Ty::List(&PASS_TY))];
const RESOLVER: &[Field] = &[
    opt("FieldName", Ty::Str),
    opt("Caching", Ty::Model(CACHING)),
    opt("InlineCode", Ty::Pass),
    opt("CodeUri", Ty::Pass),
    opt("MaxBatchSize", Ty::Pass),
    opt("Pipeline", Ty::List(&STR_TY)),
    opt("Runtime", Ty::Model(RUNTIME)),
    opt("Sync", Ty::Model(SYNC)),
];
static RESOLVER_TY: Ty = Ty::Model(RESOLVER);
static RESOLVERS_OF_TYPE_TY: Ty = Ty::Map(&RESOLVER_TY);
const DOMAIN_NAME: &[Field] = &[
    req("CertificateArn", Ty::Pass),
    req("DomainName", Ty::Pass),
    opt("Description", Ty::Pass),
];
const CACHE: &[Field] = &[
    req("ApiCachingBehavior", Ty::Pass),
    req("Ttl", Ty::Pass),
    req("Type", Ty::Pass),
    opt("AtRestEncryptionEnabled", Ty::Pass),
    opt("TransitEncryptionEnabled", Ty::Pass),
];
const PROPERTIES: &[Field] = &[
    req("Auth", Ty::Model(AUTH)),
    opt("Tags", Ty::AnyDict),
    opt("Name", Ty::Pass),
    opt("XrayEnabled", Ty::Bool),
    opt("SchemaInline", Ty::Pass),
    opt("SchemaUri", Ty::Pass),
    opt("Logging", Ty::Union(&[Ty::Model(LOGGING), Ty::Bool])),
    opt("DataSources", Ty::Model(DATASOURCES)),
    opt("Functions", Ty::Map(&FUNCTION_TY)),
    opt("Resolvers", Ty::Map(&RESOLVERS_OF_TYPE_TY)),
    opt("ApiKeys", Ty::Map(&API_KEY_TY)),
    opt("DomainName", Ty::Model(DOMAIN_NAME)),
    opt("Cache", Ty::Model(CACHE)),
    opt("Visibility", Ty::Pass),
    opt("OwnerContact", Ty::Pass),
    opt("IntrospectionConfig", Ty::Pass),
    opt("QueryDepthLimit", Ty::Pass),
    opt("ResolverCountLimit", Ty::Pass),
];

/// pydantic v1 validation: the coerced value (models as maps with every field, `null`
/// when unset, like `.dict()`), or `None` after pushing each error's `loc` to `errs`.
// shortcut: pydantic's `dict(v)` coercion of non-dict iterables (lists of pairs) into
// dicts/models is not ported; such inputs are rejected. Port if a fixture needs it.
fn validate(v: &Value, ty: Ty, loc: &mut Vec<String>, errs: &mut Vec<String>) -> Option<Value> {
    let start = errs.len();
    let fail = |loc: &Vec<String>, errs: &mut Vec<String>| {
        errs.push(loc.join("."));
        None
    };
    match ty {
        Ty::Pass => Some(v.clone()),
        Ty::AnyDict => match v {
            Value::Object(_) => Some(v.clone()),
            _ => fail(loc, errs),
        },
        Ty::Str => match v {
            Value::String(_) => Some(v.clone()),
            Value::Number(_) | Value::Bool(_) => Some(Value::from(crate::pyrepr::str_(v))),
            _ => fail(loc, errs),
        },
        Ty::Bool => match bool_value(v) {
            Some(b) => Some(Value::Bool(b)),
            None => fail(loc, errs),
        },
        Ty::Lit(vals) => match v.as_str() {
            Some(s) if vals.contains(&s) => Some(v.clone()),
            _ => fail(loc, errs),
        },
        Ty::List(item) => {
            let Some(a) = v.as_array() else {
                return fail(loc, errs);
            };
            let mut out = Vec::with_capacity(a.len());
            for (i, x) in a.iter().enumerate() {
                loc.push(i.to_string());
                out.push(validate_field(x, *item, false, loc, errs).unwrap_or(Value::Null));
                loc.pop();
            }
            (errs.len() == start).then_some(Value::Array(out))
        }
        Ty::Map(item) => {
            let Some(m) = v.as_object() else {
                return fail(loc, errs);
            };
            let mut out = Map::new();
            for (k, x) in m {
                loc.push(k.clone());
                out.insert(
                    k.clone(),
                    validate_field(x, *item, false, loc, errs).unwrap_or(Value::Null),
                );
                loc.pop();
            }
            (errs.len() == start).then_some(Value::Object(out))
        }
        Ty::Model(fields) => {
            let Some(m) = v.as_object() else {
                return fail(loc, errs);
            };
            let mut out = Map::new();
            for f in fields {
                loc.push(f.name.to_owned());
                let value = match m.get(f.name) {
                    None if !f.optional => fail(loc, errs),
                    None => None,
                    Some(x) => validate_field(x, f.ty, f.optional, loc, errs),
                };
                loc.pop();
                out.insert(f.name.to_owned(), value.unwrap_or(Value::Null));
            }
            for k in m.keys() {
                if !fields.iter().any(|f| f.name == k) {
                    loc.push(k.clone());
                    fail(loc, errs);
                    loc.pop();
                }
            }
            (errs.len() == start).then_some(Value::Object(out))
        }
        Ty::Union(branches) => {
            let mut branch_errs = Vec::new();
            for b in branches {
                let mut e = Vec::new();
                if let Some(x) = validate(v, *b, loc, &mut e) {
                    return Some(x);
                }
                branch_errs.extend(e);
            }
            errs.extend(branch_errs);
            None
        }
    }
}

/// A field value: `null` is only allowed for `Optional` fields.
fn validate_field(
    v: &Value,
    ty: Ty,
    optional: bool,
    loc: &mut Vec<String>,
    errs: &mut Vec<String>,
) -> Option<Value> {
    if v.is_null() {
        if !optional {
            errs.push(loc.join("."));
        }
        return None;
    }
    validate(v, ty, loc, errs)
}

/// pydantic v1 `bool_validator`.
fn bool_value(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => match n.as_f64() {
            Some(1.0) => Some(true),
            Some(0.0) => Some(false),
            _ => None,
        },
        Value::String(s) => match s.to_lowercase().as_str() {
            "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
            "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------
// Helpers over the validated model.

/// `getattr(model, name)`: `None` when unset.
fn field<'a>(m: &'a Value, name: &str) -> Option<&'a Value> {
    m.get(name).filter(|v| !v.is_null())
}

fn is_truthy(m: &Value, name: &str) -> bool {
    truthy_opt(field(m, name))
}

/// `remove_none_values(d)` (shallow).
fn remove_none(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .filter(|(_, x)| !x.is_null())
                .map(|(k, x)| (k.clone(), x.clone()))
                .collect(),
        ),
        _ => v.clone(),
    }
}

/// `model.dict(exclude_none=True)` (recursive into maps).
fn exclude_none(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .filter(|(_, x)| !x.is_null())
                .map(|(k, x)| (k.clone(), exclude_none(x)))
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(exclude_none).collect()),
        _ => v.clone(),
    }
}

/// `value or default` with Python truthiness.
fn or(v: Option<&Value>, default: Value) -> Value {
    match v {
        Some(x) if truthy(x) => x.clone(),
        _ => default,
    }
}

fn get_att(id: &str, attr: &str) -> Value {
    json!({"Fn::GetAtt": [id, attr]})
}

/// A generated `AWS::Serverless::Connector` resource dict.
fn connector_dict(source: Value, destination: Value, permissions: Value) -> Map<String, Value> {
    let Value::Object(m) = json!({
        "Type": crate::resources::connector::RESOURCE_TYPE,
        "Properties": {"Source": source, "Destination": destination, "Permissions": permissions},
    }) else {
        unreachable!("json! object literal")
    };
    m
}

// ---------------------------------------------------------------------------------------
// `to_cloudformation`.

struct Api<'p> {
    p: &'p Parsed,
    none_datasource: Option<CfnResource>,
    datasource_name_map: HashMap<String, Value>,
    function_id_map: HashMap<String, Value>,
    /// Generated connectors, `(logical_id, resource dict)`, translated after the rest.
    connectors: Vec<(String, Map<String, Value>)>,
}

impl Api<'_> {
    fn id(&self) -> &str {
        &self.p.logical_id
    }

    /// `Resource(logical_id, depends_on=self.depends_on, attributes=self.resource_attributes)`.
    fn child(&self, logical_id: String, resource_type: &str) -> CfnResource {
        let mut r = CfnResource::with_attributes(logical_id, resource_type, &self.p.attributes);
        r.depends_on = self.p.depends_on.clone();
        r
    }
}

fn translate(p: &mut Parsed, ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    // validate_properties_and_return_model: the resource dict's non-None properties.
    let props = Value::Object(
        p.props
            .iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    );
    let mut errs = Vec::new();
    let Some(model) = validate(&props, Ty::Model(PROPERTIES), &mut Vec::new(), &mut errs) else {
        return resource_err(&p.logical_id, format!("Property '{}' is invalid.", errs[0]));
    };

    let mut api = Api {
        p,
        none_datasource: None,
        datasource_name_map: HashMap::new(),
        function_id_map: HashMap::new(),
        connectors: Vec::new(),
    };
    let (appsync_api, cloudwatch_role) = construct_api(&mut api, &model)?;
    let api_id = get_att(&appsync_api.logical_id, "ApiId");
    let schema = construct_schema(&api, &model, &api_id)?;
    let schema_id = schema.logical_id.clone();
    let mut resources = vec![appsync_api, schema];
    resources.extend(cloudwatch_role);

    if let Some(keys) = field(&model, "ApiKeys").filter(|v| truthy(v)) {
        for (relative_id, key) in keys.as_object().into_iter().flatten() {
            let mut k = api.child(format!("{}{relative_id}", api.id()), "AWS::AppSync::ApiKey");
            k.set("ApiId", api_id.clone());
            k.set("ApiKeyId", field(key, "ApiKeyId").cloned());
            k.set("Description", field(key, "Description").cloned());
            k.set("Expires", field(key, "ExpiresOn").cloned());
            resources.push(k);
        }
    }
    if let Some(cache) = field(&model, "Cache") {
        let mut c = api.child(format!("{}ApiCache", api.id()), "AWS::AppSync::ApiCache");
        c.set("ApiId", api_id.clone());
        for name in [
            "ApiCachingBehavior",
            "Type",
            "Ttl",
            "AtRestEncryptionEnabled",
            "TransitEncryptionEnabled",
        ] {
            c.set(name, field(cache, name).cloned());
        }
        resources.push(c);
    }
    if let Some(ds) = field(&model, "DataSources") {
        resources.extend(construct_ddb_datasources(&mut api, ds, &api_id)?);
        resources.extend(construct_lambda_datasources(&mut api, ds, &api_id)?);
    }
    if let Some(dn) = field(&model, "DomainName") {
        let mut d = api.child(
            format!("{}DomainName", api.id()),
            "AWS::AppSync::DomainName",
        );
        for name in ["CertificateArn", "DomainName", "Description"] {
            d.set(name, field(dn, name).cloned());
        }
        let mut a = api.child(
            format!("{}DomainNameApiAssociation", api.id()),
            "AWS::AppSync::DomainNameApiAssociation",
        );
        a.set("ApiId", api_id.clone());
        a.set("DomainName", d.ref_());
        resources.extend([d, a]);
    }
    if let Some(functions) = field(&model, "Functions").filter(|v| truthy(v)) {
        resources.extend(construct_functions(&mut api, functions, &api_id)?);
    }
    if let Some(resolvers) = field(&model, "Resolvers").filter(|v| truthy(v)) {
        resources.extend(construct_resolvers(&api, resolvers, &api_id, &schema_id)?);
    }
    resources.extend(api.none_datasource.take());
    for (id, dict) in std::mem::take(&mut api.connectors) {
        resources.extend(crate::resources::connector::translate_dict(
            &id, &dict, ctx,
        )?);
    }
    Ok(resources)
}

/// `_construct_appsync_api_resources`.
fn construct_api(api: &mut Api<'_>, model: &Value) -> TResult<(CfnResource, Option<CfnResource>)> {
    let mut r = api.child(api.id().to_owned(), "AWS::AppSync::GraphQLApi");
    r.set("Name", or(field(model, "Name"), Value::from(api.id())));
    for name in ["Visibility", "OwnerContact"] {
        if is_truthy(model, name) {
            r.set(name, field(model, name).cloned());
        }
    }
    r.set("XrayEnabled", field(model, "XrayEnabled").cloned());
    for name in [
        "IntrospectionConfig",
        "QueryDepthLimit",
        "ResolverCountLimit",
    ] {
        if is_truthy(model, name) {
            r.set(name, field(model, name).cloned());
        }
    }

    let lambda_auth_arns = parse_auth(api, &mut r, &model["Auth"])?;
    // `_construct_lambda_auth_connector` for each Lambda authorizer.
    for (i, arn) in lambda_auth_arns.into_iter().enumerate() {
        let id = format!("{}ToLambdaAuthConnector{}", api.id(), i + 1);
        let d = connector_dict(
            json!({"Type": "AWS::AppSync::GraphQLApi", "Arn": r.ref_(), "ResourceId": r.get_att("ApiId")}),
            json!({"Type": "AWS::Lambda::Function", "Arn": arn}),
            json!(["Write"]),
        );
        api.connectors.push((id, d));
    }

    let mut tags = match field(model, "Tags") {
        Some(Value::Object(t)) if !t.is_empty() => t.clone(),
        _ => Map::new(),
    };
    tags.insert("graphqlapi:createdBy".into(), Value::from("SAM"));
    r.set("Tags", Value::Array(tag_list(Some(&tags))));

    if field(model, "Logging") == Some(&Value::Bool(false)) {
        return Ok((r, None));
    }
    let (log_config, role) = parse_logging(api, model);
    r.set("LogConfig", log_config);
    Ok((r, role))
}

/// `_parse_and_set_auth_properties`: the Lambda authorizer ARNs.
fn parse_auth(api: &Api<'_>, r: &mut CfnResource, auth: &Value) -> TResult<Vec<Value>> {
    let mut lambda_arns = Vec::new();
    let mut default_auth = auth.clone();
    if let Some(m) = default_auth.as_object_mut() {
        m.remove("Additional");
    }
    let (name, config) = extract_authorizer_config(api, &default_auth, None)?;
    r.set("AuthenticationType", auth["Type"].clone());
    if let (Some(name), Some(config)) = (name, config.filter(truthy)) {
        if name == "LambdaAuthorizerConfig" {
            lambda_arns.push(config["AuthorizerUri"].clone());
        }
        r.set(name, config);
    }

    let mut additional_auths = Vec::new();
    for (index, additional) in field(auth, "Additional")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        let (name, config) = extract_authorizer_config(api, additional, Some(index))?;
        let mut entry = Map::new();
        entry.insert("AuthenticationType".into(), additional["Type"].clone());
        if let (Some(name), Some(config)) = (name, config.filter(truthy)) {
            if name == "LambdaAuthorizerConfig" {
                lambda_arns.push(config["AuthorizerUri"].clone());
            }
            entry.insert(name.into(), config);
        }
        additional_auths.push(Value::Object(entry));
    }
    if !additional_auths.is_empty() {
        r.set(
            "AdditionalAuthenticationProviders",
            Value::Array(additional_auths),
        );
    }
    Ok(lambda_arns)
}

/// `_validate_and_extract_authorizer_config`.
fn extract_authorizer_config(
    api: &Api<'_>,
    auth: &Value,
    index: Option<usize>,
) -> TResult<(Option<&'static str>, Option<Value>)> {
    const MAX_AUTH_PROPERTIES: usize = 2;
    // `if not index`: index 0 reads like the primary authorizer.
    let nonzero = index.filter(|i| *i != 0);
    let set = auth
        .as_object()
        .map_or(0, |m| m.values().filter(|v| !v.is_null()).count());
    if set > MAX_AUTH_PROPERTIES {
        let key_path = match nonzero {
            None => "'Auth'".to_owned(),
            Some(i) => format!("'Auth.Additional.{i}'"),
        };
        return resource_err(
            api.id(),
            format!("{key_path} has more than one authentication configuration defined."),
        );
    }
    let (prop, config_name, type_name) = match auth["Type"].as_str() {
        Some("AWS_LAMBDA") => ("LambdaAuthorizer", "LambdaAuthorizerConfig", "AWS_LAMBDA"),
        Some("OPENID_CONNECT") => ("OpenIDConnect", "OpenIDConnectConfig", "OPENID_CONNECT"),
        Some("AMAZON_COGNITO_USER_POOLS") => {
            ("UserPool", "UserPoolConfig", "AMAZON_COGNITO_USER_POOLS")
        }
        _ => return Ok((None, None)),
    };
    let Some(config) = field(auth, prop) else {
        return resource_err(
            api.id(),
            format!("'{prop}' must be defined if type is '{type_name}'."),
        );
    };
    let mut config = config.clone();
    if prop == "UserPool" && index.is_some() {
        // DefaultAction only applies to the primary authorizer.
        config["DefaultAction"] = Value::Null;
    }
    Ok((Some(config_name), Some(remove_none(&config))))
}

/// `_parse_logging_properties`.
fn parse_logging(api: &Api<'_>, model: &Value) -> (Value, Option<CfnResource>) {
    let logging = field(model, "Logging").filter(|v| v.is_object());
    let mut log_config = Map::new();
    let Some(logging) = logging else {
        // `_create_logging_default`.
        let role = cloudwatch_role(api);
        log_config.insert("FieldLogLevel".into(), Value::from("ALL"));
        log_config.insert("CloudWatchLogsRoleArn".into(), role.get_att("Arn"));
        return (Value::Object(log_config), Some(role));
    };
    if is_truthy(logging, "ExcludeVerboseContent") {
        log_config.insert(
            "ExcludeVerboseContent".into(),
            logging["ExcludeVerboseContent"].clone(),
        );
    }
    log_config.insert(
        "FieldLogLevel".into(),
        or(field(logging, "FieldLogLevel"), Value::from("ALL")),
    );
    if is_truthy(logging, "CloudWatchLogsRoleArn") {
        log_config.insert(
            "CloudWatchLogsRoleArn".into(),
            logging["CloudWatchLogsRoleArn"].clone(),
        );
        return (Value::Object(log_config), None);
    }
    let role = cloudwatch_role(api);
    log_config.insert("CloudWatchLogsRoleArn".into(), role.get_att("Arn"));
    (Value::Object(log_config), Some(role))
}

/// `_construct_cloudwatch_role`.
fn cloudwatch_role(api: &Api<'_>) -> CfnResource {
    let mut role = api.child(format!("{}CloudWatchRole", api.id()), "AWS::IAM::Role");
    role.set(
        "AssumeRolePolicyDocument",
        docs::assume_role_for("appsync.amazonaws.com"),
    );
    role.set(
        "ManagedPolicyArns",
        json!([{"Fn::Sub": "arn:${AWS::Partition}:iam::aws:policy/service-role/AWSAppSyncPushToCloudWatchLogs"}]),
    );
    role
}

/// `_construct_appsync_schema`.
fn construct_schema(api: &Api<'_>, model: &Value, api_id: &Value) -> TResult<CfnResource> {
    let inline = is_truthy(model, "SchemaInline");
    let uri = is_truthy(model, "SchemaUri");
    if !inline && !uri {
        return resource_err(
            api.id(),
            "One of 'SchemaInline' or 'SchemaUri' must be set.",
        );
    }
    if inline && uri {
        return resource_err(
            api.id(),
            "Both 'SchemaInline' and 'SchemaUri' cannot be defined at the same time.",
        );
    }
    let mut s = api.child(format!("{}Schema", api.id()), "AWS::AppSync::GraphQLSchema");
    s.set("ApiId", api_id.clone());
    s.set("Definition", field(model, "SchemaInline").cloned());
    s.set("DefinitionS3Location", field(model, "SchemaUri").cloned());
    Ok(s)
}

/// `_create_appsync_data_source_logical_id`.
fn datasource_logical_id(api: &Api<'_>, kind: &str, relative_id: &str) -> String {
    format!("{}{relative_id}{kind}DataSource", api.id())
}

/// `_construct_ddb_datasources`.
fn construct_ddb_datasources(
    api: &mut Api<'_>,
    datasources: &Value,
    api_id: &Value,
) -> TResult<Vec<CfnResource>> {
    let mut out = Vec::new();
    let Some(ddb) = field(datasources, "DynamoDb").and_then(Value::as_object) else {
        return Ok(out);
    };
    for (relative_id, d) in ddb {
        let id = datasource_logical_id(api, "DynamoDB", relative_id);
        let mut r = api.child(id.clone(), "AWS::AppSync::DataSource");
        r.set(
            "Name",
            or(field(d, "Name"), Value::from(relative_id.as_str())),
        );
        r.set("Type", Value::from("AMAZON_DYNAMODB"));
        r.set("ApiId", api_id.clone());
        r.set("Description", field(d, "Description").cloned());

        let mut config = Map::new();
        config.insert(
            "AwsRegion".into(),
            or(field(d, "Region"), json!({"Ref": "AWS::Region"})),
        );
        config.insert("TableName".into(), d["TableName"].clone());
        for name in ["UseCallerCredentials", "Versioned"] {
            if is_truthy(d, name) {
                config.insert(name.into(), d[name].clone());
            }
        }
        if let Some(delta) = field(d, "DeltaSync") {
            config.insert("DeltaSyncConfig".into(), delta.clone());
        }
        r.set("DynamoDBConfig", Value::Object(config));

        // `_parse_ddb_datasource_role`.
        let mut extra = Vec::new();
        if is_truthy(d, "ServiceRoleArn") {
            r.set("ServiceRoleArn", d["ServiceRoleArn"].clone());
        } else {
            let table_arn = if is_truthy(d, "TableArn") {
                d["TableArn"].clone()
            } else {
                // `_compose_dynamodb_table_arn`
                json!({"Fn::Sub": [
                    "arn:${AWS::Partition}:dynamodb:${__Region__}:${AWS::AccountId}:table/${__TableName__}",
                    {"__TableName__": d["TableName"].clone(),
                     "__Region__": or(field(d, "Region"), json!({"Ref": "AWS::Region"}))},
                ]})
            };
            let permissions = field(d, "Permissions")
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or_else(|| json!(["Read", "Write"]));
            let role = datasource_role(api, &id);
            r.set("ServiceRoleArn", role.get_att("Arn"));
            let c = connector_dict(
                json!({"Type": "AWS::AppSync::DataSource", "Arn": r.ref_(), "RoleName": role.ref_()}),
                json!({"Type": "AWS::DynamoDB::Table", "Arn": table_arn}),
                permissions,
            );
            api.connectors.push((format!("{id}ToTableConnector"), c));
            extra.push(role);
        }
        api.datasource_name_map
            .insert(relative_id.clone(), get_att(&id, "Name"));
        out.push(r);
        out.extend(extra);
    }
    Ok(out)
}

/// The `<datasource>Role` IAM role AppSync assumes.
fn datasource_role(api: &Api<'_>, datasource_id: &str) -> CfnResource {
    let mut role = api.child(format!("{datasource_id}Role"), "AWS::IAM::Role");
    role.set(
        "AssumeRolePolicyDocument",
        json!({"Version": "2012-10-17", "Statement": [{
            "Action": ["sts:AssumeRole"], "Effect": "Allow",
            "Principal": {"Service": ["appsync.amazonaws.com"]}}]}),
    );
    role
}

/// `_construct_lambda_datasources`.
fn construct_lambda_datasources(
    api: &mut Api<'_>,
    datasources: &Value,
    api_id: &Value,
) -> TResult<Vec<CfnResource>> {
    let mut out = Vec::new();
    let Some(lambda) = field(datasources, "Lambda").and_then(Value::as_object) else {
        return Ok(out);
    };
    for (relative_id, d) in lambda {
        let id = datasource_logical_id(api, "Lambda", relative_id);
        let mut r = api.child(id.clone(), "AWS::AppSync::DataSource");
        r.set(
            "Name",
            or(field(d, "Name"), Value::from(relative_id.as_str())),
        );
        r.set("Type", Value::from("AWS_LAMBDA"));
        r.set("ApiId", api_id.clone());
        r.set("Description", field(d, "Description").cloned());
        r.set(
            "LambdaConfig",
            json!({"LambdaFunctionArn": d["FunctionArn"].clone()}),
        );
        // `_parse_lambda_datasource_role`.
        let mut extra = Vec::new();
        if is_truthy(d, "ServiceRoleArn") {
            r.set("ServiceRoleArn", d["ServiceRoleArn"].clone());
        } else {
            let role = datasource_role(api, &id);
            r.set("ServiceRoleArn", role.get_att("Arn"));
            let c = connector_dict(
                json!({"Type": "AWS::AppSync::DataSource", "Arn": r.ref_(), "RoleName": role.ref_()}),
                json!({"Type": "AWS::Lambda::Function", "Arn": d["FunctionArn"].clone()}),
                json!(["Write"]),
            );
            api.connectors.push((format!("{id}ToLambdaConnector"), c));
            extra.push(role);
        }
        api.datasource_name_map
            .insert(relative_id.clone(), get_att(&id, "Name"));
        out.push(r);
        out.extend(extra);
    }
    Ok(out)
}

/// `_construct_appsync_function_configurations`.
fn construct_functions(
    api: &mut Api<'_>,
    functions: &Value,
    api_id: &Value,
) -> TResult<Vec<CfnResource>> {
    let mut out = Vec::new();
    for (relative_id, f) in functions.as_object().into_iter().flatten() {
        if is_truthy(f, "Id") {
            if remove_none(f).as_object().map_or(0, Map::len) != 1 {
                return resource_err(
                    relative_id,
                    "'Id' cannot be defined with other properties in Function.",
                );
            }
            api.function_id_map
                .insert(relative_id.clone(), f["Id"].clone());
            continue;
        }
        let id = format!("{}{relative_id}", api.id());
        let mut r = api.child(id.clone(), "AWS::AppSync::FunctionConfiguration");
        r.set("ApiId", api_id.clone());
        r.set(
            "Name",
            or(field(f, "Name"), Value::from(relative_id.as_str())),
        );
        let (code, code_uri) = parse_function_code(f, relative_id)?;
        r.set("Code", code);
        r.set("CodeS3Location", code_uri);
        let ds = parse_datasource_name(api, relative_id, f, api_id)?;
        r.set("DataSourceName", ds);
        r.set("MaxBatchSize", field(f, "MaxBatchSize").cloned());
        r.set("Description", field(f, "Description").cloned());
        r.set("Runtime", parse_runtime(f, relative_id)?);
        if let Some(sync) = field(f, "Sync") {
            r.set("SyncConfig", remove_none(sync));
        }
        api.function_id_map
            .insert(relative_id.clone(), get_att(&id, "FunctionId"));
        out.push(r);
    }
    Ok(out)
}

/// `_parse_function_code_properties`: `(InlineCode, CodeUri)`.
fn parse_function_code(f: &Value, relative_id: &str) -> TResult<(Option<Value>, Option<Value>)> {
    let inline = is_truthy(f, "InlineCode");
    let uri = is_truthy(f, "CodeUri");
    if inline && uri {
        return resource_err(
            relative_id,
            "Both 'InlineCode' and 'CodeUri' cannot be defined at the same time.",
        );
    }
    if inline {
        return Ok((Some(f["InlineCode"].clone()), None));
    }
    if uri {
        return Ok((None, Some(f["CodeUri"].clone())));
    }
    resource_err(relative_id, "One of 'InlineCode' or 'CodeUri' must be set.")
}

/// `_parse_datasource_name`.
fn parse_datasource_name(
    api: &mut Api<'_>,
    relative_id: &str,
    f: &Value,
    api_id: &Value,
) -> TResult<Value> {
    let Some(ds) = field(f, "DataSource").filter(|v| truthy(v)) else {
        return resource_err(relative_id, "'DataSource' must be set.");
    };
    let Some(name) = ds.as_str() else {
        // An intrinsic (GetAtt, ImportValue, Sub, ...).
        return Ok(ds.clone());
    };
    if name.to_lowercase() == "none" {
        let none = api.none_datasource.get_or_insert_with(|| {
            let id = format!("{}NoneDataSource", api.p.logical_id);
            let mut r =
                CfnResource::with_attributes(&id, "AWS::AppSync::DataSource", &api.p.attributes);
            r.depends_on = api.p.depends_on.clone();
            r.set("ApiId", api_id.clone());
            r.set("Name", Value::from(id));
            r.set("Type", Value::from("NONE"));
            r
        });
        return Ok(none.get_att("Name"));
    }
    if let Some(v) = api.datasource_name_map.get(name) {
        return Ok(v.clone());
    }
    resource_err(
        relative_id,
        format!("Either define DataSource '{name}' in 'DataSources' or use intrinsic function like GetAtt, ImportValue, Sub or another one to reference a DataSource defined outside of this GraphQLApi resource."),
    )
}

/// `_parse_runtime`.
fn parse_runtime(r: &Value, relative_id: &str) -> TResult<Value> {
    match field(r, "Runtime") {
        Some(rt) => {
            Ok(json!({"Name": rt["Name"].clone(), "RuntimeVersion": rt["Version"].clone()}))
        }
        None => resource_err(
            relative_id,
            format!("'Runtime' must be defined as a property in {relative_id}."),
        ),
    }
}

/// `_construct_appsync_resolver_resources`.
fn construct_resolvers(
    api: &Api<'_>,
    resolvers: &Value,
    api_id: &Value,
    schema_id: &str,
) -> TResult<Vec<CfnResource>> {
    let mut out = Vec::new();
    for (type_name, of_type) in resolvers.as_object().into_iter().flatten() {
        for (relative_id, res) in of_type.as_object().into_iter().flatten() {
            let mut r = CfnResource::with_attributes(
                format!("{}{type_name}{relative_id}", api.id()),
                "AWS::AppSync::Resolver",
                &api.p.attributes,
            );
            r.depends_on = Some(json!([schema_id]));
            let inline = is_truthy(res, "InlineCode");
            let uri = is_truthy(res, "CodeUri");
            if uri && inline {
                return resource_err(
                    relative_id,
                    "Both 'InlineCode' and 'CodeUri' cannot be defined at the same time.",
                );
            }
            r.set("Code", field(res, "InlineCode").cloned());
            r.set("CodeS3Location", field(res, "CodeUri").cloned());
            if !inline && !uri {
                r.set("Code", Value::from(APPSYNC_PIPELINE_RESOLVER_JS_CODE));
                r.set(
                    "Runtime",
                    json!({"Name": "APPSYNC_JS", "RuntimeVersion": "1.0.0"}),
                );
            } else {
                r.set("Runtime", parse_runtime(res, relative_id)?);
            }
            r.set("ApiId", api_id.clone());
            r.set(
                "FieldName",
                or(field(res, "FieldName"), Value::from(relative_id.as_str())),
            );
            r.set("TypeName", Value::from(type_name.as_str()));

            if !is_truthy(res, "Pipeline") {
                return resource_err(
                    relative_id,
                    format!("Resolver '{relative_id}' must have Pipeline defined. Unit resolvers are not supported. If you need a Unit resolver you can use AppSync resource."),
                );
            }
            r.set("Kind", Value::from("PIPELINE"));
            let mut function_ids = Vec::new();
            for f in res["Pipeline"].as_array().into_iter().flatten() {
                let name = f.as_str().unwrap_or_default();
                let Some(fid) = api.function_id_map.get(name) else {
                    return resource_err(relative_id, format!("Function '{name}' does not exist."));
                };
                function_ids.push(fid.clone());
            }
            r.set("PipelineConfig", json!({"Functions": function_ids}));
            if let Some(caching) = field(res, "Caching") {
                r.set("CachingConfig", exclude_none(caching));
            }
            if is_truthy(res, "MaxBatchSize") {
                r.set("MaxBatchSize", res["MaxBatchSize"].clone());
            }
            out.push(r);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first_error(props: Value) -> Option<String> {
        let mut errs = Vec::new();
        validate(&props, Ty::Model(PROPERTIES), &mut Vec::new(), &mut errs);
        errs.into_iter().next()
    }

    #[test]
    fn pydantic_locations_and_coercion() {
        // Field errors come before extra-field errors; union branches report in order.
        assert_eq!(
            first_error(json!({"Auth": {"Type": "API_KEY"}, "Logging": {"X": 1}})).as_deref(),
            Some("Logging.X")
        );
        assert_eq!(
            first_error(json!({"Auth": {"Type": "API_KEY", "Additional": {"Type": "AWS_IAM"}}}))
                .as_deref(),
            Some("Auth.Additional")
        );
        assert_eq!(
            first_error(json!({"Auth": {"Type": "API_KEY", "Additional": [{"Type": "X"}]}}))
                .as_deref(),
            Some("Auth.Additional.0.Type")
        );
        let mut errs = Vec::new();
        let m = validate(
            &json!({"Auth": {"Type": "API_KEY"}, "XrayEnabled": "yes", "Logging": "false",
                    "Functions": {"F": {"Name": 5}}}),
            Ty::Model(PROPERTIES),
            &mut Vec::new(),
            &mut errs,
        )
        .unwrap();
        assert_eq!(m["XrayEnabled"], json!(true));
        assert_eq!(m["Logging"], json!(false));
        assert_eq!(m["Functions"]["F"]["Name"], json!("5"));
    }
}
