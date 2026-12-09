//! The SAM resource-type registry (upstream `ResourceTypeResolver(sam_resources)`).
//!
//! # Adding a resource type
//!
//! 1. Create `src/resources/<type>.rs` (e.g. `simple_table.rs`) exporting
//!    `pub static KIND: ResourceKind` with the upstream `resource_type`, its
//!    `property_types` table as [`PropSpec`]s (same order and validators as upstream: the
//!    order decides which error is reported first), its `referable_properties`, and a
//!    `translate` function that is the port of `to_cloudformation` (plus
//!    `resources_to_link` / `validate_before_transform` if the type has them).
//! 2. Add `mod <type>;` below and replace the type's `pending(..)` entry in [`REGISTRY`]
//!    with `&<type>::KIND`. Nothing else in the pipeline changes: `from_dict`
//!    validation, plugin hooks, logical-id collision checks, resource-reference
//!    resolution (`!Ref Func.Alias`) and error aggregation are generic.
//! 3. Add the newly passing fixture IDs to `tests/conformance-passing.txt`.
//!
//! `translate` gets the parsed resource ([`Parsed`]: properties after
//! `before_transform_resource` plugins and `validate_properties`, `DependsOn`, resource
//! attributes) and the mutable [`Ctx`] (intrinsics/mappings resolvers, partition,
//! the input and output templates, deployment preferences). It returns the generated
//! [`CfnResource`]s or an [`Error`]: `Error::Cause` is collected
//! like upstream's `InvalidResourceException`s, `Error::Document` aborts the transform.
//! A type that changes its logical id (LayerVersion) assigns `parsed.logical_id`.

pub mod api;
pub mod api_event;
pub mod api_plugins;
pub mod api_state;
pub mod api_v2_domain;
pub mod application;
pub mod capacity_provider;
pub mod common;
pub mod connector;
pub mod function;
pub mod gen_common;
pub mod graphql_api;
pub mod http_api;
pub mod http_api_event;
pub mod http_api_generator;
pub mod implicit_http_api;
pub mod layer_version;
pub mod microvm_image;
pub mod network_connector;
pub mod open_api;
pub mod pyval;
pub mod schema;
pub mod simple_table;
pub mod state_machine;
pub mod state_machine_events;
pub mod swagger;
pub mod web_function;
pub mod websocket_api;

use serde_json::{Map, Value};

use crate::error::{Cause, Error, TResult};
use crate::model::{self, CfnResource, Parsed, PropSpec};
use crate::translator::Ctx;

/// One SAM resource type.
pub struct ResourceKind {
    pub resource_type: &'static str,
    /// Upstream `Resource.validate_setattr`: `False` (GraphQLApi) lets `from_dict` set any
    /// property name, so an unknown property is not an error.
    pub validate_setattr: bool,
    pub properties: &'static [PropSpec],
    /// Port of `to_cloudformation`.
    pub translate: fn(&mut Parsed, &mut Ctx<'_>) -> TResult<Vec<CfnResource>>,
    /// `referable_properties`: `(property, generated CloudFormation type)`, for
    /// `!Ref <Id>.<Property>`.
    pub referable: &'static [(&'static str, &'static str)],
}

/// Every SAM resource type, in no particular order (dispatch is by type name).
pub static REGISTRY: &[&ResourceKind] = &[
    &function::KIND,
    &web_function::KIND,
    &api::KIND,
    &http_api::KIND,
    &websocket_api::KIND,
    &simple_table::KIND,
    &application::KIND,
    &layer_version::KIND,
    &state_machine::KIND,
    &connector::KIND,
    &graphql_api::KIND,
    &capacity_provider::KIND,
    &network_connector::KIND,
    &microvm_image::KIND,
];

/// `ResourceTypeResolver.resolve_resource_type`.
pub fn lookup(resource_type: &str) -> Option<&'static ResourceKind> {
    REGISTRY
        .iter()
        .copied()
        .find(|k| k.resource_type == resource_type)
}

/// `SamResourceType` values: what `SamTemplate.iterate()` (Globals, parser checks) visits.
const SAM_TEMPLATE_TYPES: &[&str] = &[
    "AWS::Serverless::Api",
    "AWS::Serverless::Function",
    "AWS::Serverless::WebFunction",
    "AWS::Serverless::SimpleTable",
    "AWS::Serverless::Application",
    "AWS::Serverless::LayerVersion",
    "AWS::Serverless::HttpApi",
    "AWS::Serverless::WebSocketApi",
    "AWS::Serverless::StateMachine",
    "AWS::Serverless::CapacityProvider",
    "AWS::Serverless::MicrovmImage",
    "AWS::Serverless::NetworkConnector",
];

/// Logical ids `SamTemplate.iterate()` yields, raising upstream's
/// "Every Condition member must be a string." for non-string conditions.
pub fn sam_resource_types(template: &Value) -> TResult<Vec<String>> {
    let mut out = Vec::new();
    let Some(resources) = template.get("Resources").and_then(Value::as_object) else {
        return Ok(out);
    };
    for (id, r) in resources {
        let Some(r) = r.as_object() else { continue };
        if let Some(c) = r.get("Condition") {
            if crate::util::truthy(c) && !c.is_string() {
                return Err(Error::document(Cause::invalid_template(
                    "Every Condition member must be a string.",
                )));
            }
        }
        if r.get("Type")
            .and_then(Value::as_str)
            .is_some_and(|t| SAM_TEMPLATE_TYPES.contains(&t))
        {
            out.push(id.clone());
        }
    }
    Ok(out)
}

/// `Resource.from_dict(logical_id, resource_dict, sam_plugins=...)` for a SAM resource.
pub fn from_dict(logical_id: &str, kind: &ResourceKind, ctx: &mut Ctx<'_>) -> TResult<Parsed> {
    if ctx
        .tctx
        .non_string_keys
        .is_some_and(|k| k.contains(&["Resources", logical_id]))
    {
        // `_validate_logical_id` fails `isinstance(logical_id, str)` for an int/bool/null key.
        return Err(
            Cause::invalid_resource(logical_id, "Logical ids must be alphanumeric.").into(),
        );
    }
    model::validate_logical_id(logical_id)?;
    let dict = ctx.sam_resources()[logical_id]
        .as_object()
        .cloned()
        .unwrap_or_default();
    model::validate_resource_dict(logical_id, kind.resource_type, &dict)?;
    // Plugins edit the input template's Properties in place (or a throwaway map).
    let mut props = match dict.get("Properties") {
        Some(Value::Object(p)) => p.clone(),
        _ => Map::new(),
    };
    ctx.serverless_app
        .before_transform_resource(logical_id, kind.resource_type, &mut props)?;
    crate::plugins::before_transform_resource(logical_id, kind.resource_type, &mut props)?;
    if dict.contains_key("Properties") {
        ctx.sam_resource_mut(logical_id).expect("resource exists")["Properties"] =
            Value::Object(props.clone());
    }
    // `for name, value in properties.items()` runs in the dict's own order: Python 2.7 order
    // for a converted HttpApi (it names the first unknown property).
    if ctx.api.http_is_converted(logical_id) {
        let order = ctx.api.http_keys(logical_id, &[], &props);
        let mut old = std::mem::take(&mut props);
        for k in order {
            if let Some(v) = old.shift_remove(&k) {
                props.insert(k, v);
            }
        }
    }
    // `for name in properties: if not isinstance(name, str)` runs before `setattr`'s
    // unknown-property check, key by key.
    if let Some(nsk) = ctx.tctx.non_string_keys {
        for name in props.keys() {
            if nsk.contains(&["Resources", logical_id, "Properties", name]) {
                return Err(Cause::invalid_resource(
                    logical_id,
                    &format!("Property names must be strings, got {}.", py_key_repr(name)),
                )
                .into());
            }
            if kind.validate_setattr && !kind.properties.iter().any(|s| s.name == name) {
                break;
            }
        }
    }
    if !kind.validate_setattr {
        props.retain(|name, _| kind.properties.iter().any(|s| s.name == name));
    }
    model::assign_and_validate(
        logical_id,
        kind.resource_type,
        kind.properties,
        &props,
        &dict,
    )
}

/// `repr()` of a non-string YAML key, given as sam-template writes it (`json.dumps` form).
fn py_key_repr(key: &str) -> &str {
    match key {
        "true" => "True",
        "false" => "False",
        "null" => "None",
        k => k,
    }
}
