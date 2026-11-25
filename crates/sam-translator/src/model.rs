//! Resource model (upstream `samtranslator/model/__init__.py`, `model/types.py`,
//! `model/tags/resource_tagging.py`, `validator/value_validator.py`).
//!
//! Generated CloudFormation resources are untyped [`CfnResource`] property bags: the
//! conformance comparison ignores key order, and upstream's per-type classes only add
//! "which properties exist" plus a couple of runtime attributes. SAM resources and event
//! sources keep upstream's declarative property table ([`PropSpec`]) because its
//! validation order and messages are observable in the error fixtures.

use serde_json::{json, Map, Value};

use crate::error::{Cause, TResult};

/// The CloudFormation types whose upstream class declares a `Tags` property, i.e. the
/// ones `assign_tags` / `PropagateTags` write to.
const TAGGABLE: &[&str] = &[
    "AWS::ApiGateway::ApiKey",
    "AWS::ApiGateway::DomainName",
    "AWS::ApiGateway::DomainNameAccessAssociation",
    "AWS::ApiGateway::DomainNameV2",
    "AWS::ApiGateway::RestApi",
    "AWS::ApiGateway::Stage",
    "AWS::ApiGateway::UsagePlan",
    "AWS::ApiGatewayV2::Api",
    "AWS::ApiGatewayV2::DomainName",
    "AWS::ApiGatewayV2::Stage",
    "AWS::AppSync::GraphQLApi",
    "AWS::CloudFormation::Stack",
    "AWS::CodeDeploy::Application",
    "AWS::CodeDeploy::DeploymentGroup",
    "AWS::DynamoDB::Table",
    "AWS::IAM::Role",
    "AWS::IoT::TopicRule",
    "AWS::Lambda::CapacityProvider",
    "AWS::Lambda::Function",
    "AWS::Lambda::MicrovmImage",
    "AWS::Lambda::NetworkConnector",
    "AWS::Lambda::WebFunction",
    "AWS::S3::Bucket",
    "AWS::SNS::Topic",
    "AWS::SQS::Queue",
    "AWS::StepFunctions::StateMachine",
];

/// Resource attributes upstream copies from a SAM resource (`_supported_resource_attributes`).
pub const SUPPORTED_ATTRIBUTES: &[&str] = &[
    "DeletionPolicy",
    "UpdatePolicy",
    "Condition",
    "UpdateReplacePolicy",
    "Metadata",
];
/// `_pass_through_attributes`: what generated children inherit.
pub const PASS_THROUGH_ATTRIBUTES: &[&str] =
    &["Condition", "DeletionPolicy", "UpdateReplacePolicy"];

/// A generated CloudFormation resource (upstream `Resource` subclass instance).
#[derive(Debug, Clone, PartialEq)]
pub struct CfnResource {
    pub logical_id: String,
    pub resource_type: String,
    pub properties: Map<String, Value>,
    pub depends_on: Option<Value>,
    /// Resource attributes in insertion order (`resource_attributes`).
    pub attributes: Map<String, Value>,
}

impl CfnResource {
    pub fn new(logical_id: impl Into<String>, resource_type: &str) -> Self {
        CfnResource {
            logical_id: logical_id.into(),
            resource_type: resource_type.to_owned(),
            properties: Map::new(),
            depends_on: None,
            attributes: Map::new(),
        }
    }

    /// `Resource(logical_id, attributes=attrs)`.
    pub fn with_attributes(
        logical_id: impl Into<String>,
        resource_type: &str,
        attrs: &Map<String, Value>,
    ) -> Self {
        let mut r = Self::new(logical_id, resource_type);
        r.attributes = attrs.clone();
        r
    }

    /// `self.Prop = value`; `None`/`null` leaves the property unset, as upstream drops
    /// `None` properties in `to_dict`.
    pub fn set(&mut self, name: &str, value: impl Into<Option<Value>>) -> &mut Self {
        match value.into() {
            None | Some(Value::Null) => {
                self.properties.remove(name);
            }
            Some(v) => {
                self.properties.insert(name.to_owned(), v);
            }
        }
        self
    }

    pub fn get(&self, name: &str) -> Option<&Value> {
        self.properties.get(name)
    }

    pub fn set_attribute(&mut self, name: &str, value: Value) {
        self.attributes.insert(name.to_owned(), value);
    }

    /// `{"Ref": logical_id}`.
    pub fn ref_(&self) -> Value {
        json!({ "Ref": self.logical_id })
    }

    /// `{"Fn::GetAtt": [logical_id, attr]}`.
    pub fn get_att(&self, attr: &str) -> Value {
        json!({ "Fn::GetAtt": [self.logical_id, attr] })
    }

    /// `get_passthrough_resource_attributes()`.
    pub fn passthrough_attributes(&self) -> Map<String, Value> {
        passthrough(&self.attributes)
    }

    pub fn has_tags_property(&self) -> bool {
        TAGGABLE.contains(&self.resource_type.as_str())
    }

    /// `assign_tags(tags)`.
    pub fn assign_tags(&mut self, tags: &Map<String, Value>) {
        if self.has_tags_property() {
            self.set("Tags", Value::Array(tag_list(Some(tags))));
        }
    }

    /// `to_dict()[logical_id]`.
    pub fn to_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("Type".into(), Value::from(self.resource_type.clone()));
        if let Some(d) = self.depends_on.as_ref().filter(|d| crate::util::truthy(d)) {
            m.insert("DependsOn".into(), d.clone());
        }
        for (k, v) in &self.attributes {
            m.insert(k.clone(), v.clone());
        }
        m.insert("Properties".into(), Value::Object(self.properties.clone()));
        Value::Object(m)
    }
}

/// Pass-through attributes of an attribute map.
pub fn passthrough(attrs: &Map<String, Value>) -> Map<String, Value> {
    PASS_THROUGH_ATTRIBUTES
        .iter()
        .filter_map(|a| attrs.get(*a).map(|v| ((*a).to_owned(), v.clone())))
        .collect()
}

/// `get_tag_list(tags)`.
pub fn tag_list(tags: Option<&Map<String, Value>>) -> Vec<Value> {
    tags.map(|t| {
        t.iter()
            .map(|(k, v)| json!({"Key": k, "Value": if v.is_null() { Value::from("") } else { v.clone() }}))
            .collect()
    })
    .unwrap_or_default()
}

/// `SamResourceMacro.propagate_tags`.
pub fn propagate_tags(
    resources: &mut [CfnResource],
    tags: Option<&Value>,
    propagate: Option<&Value>,
) {
    let (Some(Value::Object(tags)), true) = (tags, crate::util::truthy_opt(propagate)) else {
        return;
    };
    if tags.is_empty() {
        return;
    }
    for r in resources {
        r.assign_tags(tags);
    }
}

// ---------------------------------------------------------------------------------------
// Property validation.

/// Upstream validator callables (`model/types.py`).
#[derive(Debug, Clone, Copy)]
pub enum V {
    Any,
    Str,
    Dict,
    Bool,
    List,
    Int,
    OneOf(&'static [V]),
    ListOf(&'static V),
    DictOf(&'static V, &'static V),
    StrEnum(&'static [&'static str]),
}

impl V {
    pub fn check(&self, v: &Value) -> bool {
        match self {
            V::Any => true,
            V::Str => v.is_string(),
            V::Dict => v.is_object(),
            V::Bool => v.is_boolean(),
            V::List => v.is_array(),
            // isinstance(True, int) is True in Python.
            V::Int => v.is_boolean() || v.as_i64().is_some() || v.as_u64().is_some(),
            V::OneOf(vs) => vs.iter().any(|x| x.check(v)),
            V::ListOf(item) => v
                .as_array()
                .is_some_and(|a| a.iter().all(|i| item.check(i))),
            V::DictOf(_, item) => v
                .as_object()
                .is_some_and(|m| m.values().all(|i| item.check(i))),
            V::StrEnum(vals) => v.as_str().is_some_and(|s| vals.contains(&s)),
        }
    }

    /// `PropertyType.expected_type` description, if upstream knows one.
    fn expected(&self) -> Option<String> {
        match self {
            V::Dict => Some("map".into()),
            V::Str => Some("string".into()),
            V::StrEnum(vals) => Some(match vals.len() {
                1 => format!("the string '{}'", vals[0]),
                2 => format!("one of the strings: '{}' or '{}'", vals[0], vals[1]),
                n => {
                    let q: Vec<String> = vals.iter().map(|v| format!("'{v}'")).collect();
                    format!(
                        "one of the strings: {}, or {}",
                        q[..n - 1].join(", "),
                        q[n - 1]
                    )
                }
            }),
            _ => None,
        }
    }
}

/// One entry of upstream `property_types`.
#[derive(Debug, Clone, Copy)]
pub struct PropSpec {
    pub name: &'static str,
    pub required: bool,
    pub validate: V,
    pub supports_intrinsics: bool,
}

/// `PropertyType(required, validate)` (intrinsics allowed).
pub const fn prop(name: &'static str, required: bool, validate: V) -> PropSpec {
    PropSpec {
        name,
        required,
        validate,
        supports_intrinsics: true,
    }
}

/// `Property(required, validate)` (no intrinsics).
pub const fn prop_strict(name: &'static str, required: bool, validate: V) -> PropSpec {
    PropSpec {
        name,
        required,
        validate,
        supports_intrinsics: false,
    }
}

/// `PassThroughProperty(required)`.
pub const fn pass(name: &'static str) -> PropSpec {
    PropSpec {
        name,
        required: false,
        validate: V::Any,
        supports_intrinsics: false,
    }
}

/// `Resource._is_intrinsic_function`: any single-key dict.
fn looks_intrinsic(v: &Value) -> bool {
    v.as_object().is_some_and(|m| m.len() == 1)
}

/// A parsed SAM resource or event source (`Resource.from_dict` result): the
/// properties that passed `__setattr__`/`validate_properties`, plus attributes.
#[derive(Debug, Clone, Default)]
pub struct Parsed {
    pub logical_id: String,
    /// For event sources: the event's own id (`relative_id`).
    pub relative_id: Option<String>,
    pub resource_type: String,
    pub props: Map<String, Value>,
    pub depends_on: Option<Value>,
    pub attributes: Map<String, Value>,
}

impl Parsed {
    /// `getattr(self, name)`: `None` when unset or null.
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.props.get(name).filter(|v| !v.is_null())
    }

    pub fn get_mut(&mut self, name: &str) -> Option<&mut Value> {
        self.props.get_mut(name).filter(|v| !v.is_null())
    }

    /// Python truthiness of `self.<name>`.
    pub fn truthy(&self, name: &str) -> bool {
        self.get(name).is_some_and(crate::util::truthy)
    }

    pub fn str(&self, name: &str) -> Option<&str> {
        self.get(name).and_then(Value::as_str)
    }

    pub fn passthrough_attributes(&self) -> Map<String, Value> {
        passthrough(&self.attributes)
    }

    pub fn condition(&self) -> Option<&Value> {
        self.attributes.get("Condition")
    }
}

/// `Resource._validate_logical_id`.
pub fn validate_logical_id(logical_id: &str) -> TResult<()> {
    if !logical_id.is_empty() && logical_id.chars().all(|c| c.is_ascii_alphanumeric()) {
        Ok(())
    } else {
        Err(Cause::invalid_resource(logical_id, "Logical ids must be alphanumeric.").into())
    }
}

/// `Resource._validate_resource_dict`.
pub fn validate_resource_dict(
    logical_id: &str,
    expected_type: &str,
    dict: &Map<String, Value>,
) -> TResult<()> {
    let Some(t) = dict.get("Type") else {
        return Err(
            Cause::invalid_resource(logical_id, "Resource dict missing key 'Type'.").into(),
        );
    };
    if t.as_str() != Some(expected_type) {
        return Err(Cause::invalid_resource(
            logical_id,
            &format!(
                "Resource has incorrect Type; expected '{expected_type}', got '{}'",
                crate::pyrepr::str_(t)
            ),
        )
        .into());
    }
    if dict.get("Properties").is_some_and(|p| !p.is_object()) {
        return Err(Cause::invalid_resource(
            logical_id,
            "Properties of a resource must be an object.",
        )
        .into());
    }
    Ok(())
}

/// The property assignment and `validate_properties` half of `from_dict`, after the
/// `before_transform_resource` plugins ran on `properties`.
pub fn assign_and_validate(
    logical_id: &str,
    resource_type: &str,
    specs: &[PropSpec],
    properties: &Map<String, Value>,
    dict: &Map<String, Value>,
) -> TResult<Parsed> {
    let mut parsed = Parsed {
        logical_id: logical_id.to_owned(),
        resource_type: resource_type.to_owned(),
        ..Default::default()
    };
    for (name, value) in properties {
        if !specs.iter().any(|s| s.name == name) {
            return Err(Cause::invalid_resource(
                logical_id,
                &format!("property {name} not defined for resource of type {resource_type}"),
            )
            .into());
        }
        parsed.props.insert(name.clone(), value.clone());
    }
    if let Some(d) = dict.get("DependsOn") {
        parsed.depends_on = Some(d.clone());
    }
    for a in SUPPORTED_ATTRIBUTES {
        if let Some(v) = dict.get(*a) {
            parsed.attributes.insert((*a).to_owned(), v.clone());
        }
    }
    validate_properties(&parsed, specs)?;
    Ok(parsed)
}

/// `Resource.validate_properties`.
pub fn validate_properties(parsed: &Parsed, specs: &[PropSpec]) -> TResult<()> {
    for spec in specs {
        let value = parsed.get(spec.name);
        if spec.supports_intrinsics && value.is_some_and(looks_intrinsic) {
            continue;
        }
        match value {
            None if spec.required => {
                return Err(Cause::invalid_resource(
                    &parsed.logical_id,
                    &format!("Missing required property '{}'.", spec.name),
                )
                .into())
            }
            None => {}
            Some(v) if !spec.validate.check(v) => {
                return Err(Cause::property_type(
                    &parsed.logical_id,
                    spec.name,
                    spec.validate.expected().as_deref(),
                )
                .into())
            }
            Some(_) => {}
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// `sam_expect`.

/// Where a `sam_expect` failure is reported.
#[derive(Clone, Copy)]
pub enum At<'a> {
    Resource(&'a str),
    Attribute(&'a str),
    Event(&'a str),
}

/// `sam_expect(value, id, key_path).to_be_a(expected, message)`.
pub fn expect<'v>(
    value: Option<&'v Value>,
    at: At<'_>,
    key_path: &str,
    kind: Expected,
    message: Option<&str>,
) -> TResult<&'v Value> {
    let ok = value.is_some_and(|v| kind.matches(v));
    if ok {
        return Ok(value.unwrap());
    }
    let desc = kind.desc();
    Err(match at {
        At::Event(id) => Cause::invalid_event(
            Some(id),
            &message
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Property '{key_path}' should be a {desc}.")),
        ),
        At::Resource(id) => match message {
            Some(m) => Cause::invalid_resource(id, m),
            None => Cause::property_type(id, key_path, Some(desc)),
        },
        At::Attribute(id) => match message {
            Some(m) => Cause::invalid_resource(id, m),
            None => Cause::attribute_type(id, key_path, Some(desc)),
        },
    }
    .into())
}

/// `sam_expect(...).to_not_be_none(message)`.
pub fn expect_some<'v>(
    value: Option<&'v Value>,
    at: At<'_>,
    key_path: &str,
    message: Option<&str>,
) -> TResult<&'v Value> {
    match value.filter(|v| !v.is_null()) {
        Some(v) => Ok(v),
        None => {
            let msg = message
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Property '{key_path}' is required."));
            Err(match at {
                At::Event(id) => Cause::invalid_event(Some(id), &msg),
                At::Resource(id) | At::Attribute(id) => Cause::invalid_resource(id, &msg),
            }
            .into())
        }
    }
}

/// `ExpectedType`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Expected {
    Map,
    List,
    String,
    Integer,
    Boolean,
}

impl Expected {
    fn desc(self) -> &'static str {
        match self {
            Expected::Map => "map",
            Expected::List => "list",
            Expected::String => "string",
            Expected::Integer => "integer",
            Expected::Boolean => "boolean",
        }
    }
    fn matches(self, v: &Value) -> bool {
        match self {
            Expected::Map => v.is_object(),
            Expected::List => v.is_array(),
            Expected::String => v.is_string(),
            Expected::Integer => v.is_boolean() || v.as_i64().is_some() || v.as_u64().is_some(),
            Expected::Boolean => v.is_boolean(),
        }
    }
}
