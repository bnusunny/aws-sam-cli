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
//! [`CfnResource`]s or an [`Error`](crate::error::Error): `Error::Cause` is collected
//! like upstream's `InvalidResourceException`s, `Error::Document` aborts the transform.
//! A type that changes its logical id (LayerVersion) assigns `parsed.logical_id`.

pub mod api;
pub mod api_event;
pub mod api_plugins;
pub mod api_state;
pub mod function;
pub mod http_api;
pub mod http_api_event;
pub mod http_api_generator;
pub mod implicit_http_api;
pub mod open_api;
pub mod pyval;
pub mod state_machine;
pub mod state_machine_events;
pub mod swagger;

use serde_json::{Map, Value};

use crate::error::{Cause, Error, TResult};
use crate::model::{self, CfnResource, Parsed, PropSpec};
use crate::translator::Ctx;

/// One SAM resource type.
pub struct ResourceKind {
    pub resource_type: &'static str,
    pub properties: &'static [PropSpec],
    /// Port of `to_cloudformation`.
    pub translate: fn(&mut Parsed, &mut Ctx<'_>) -> TResult<Vec<CfnResource>>,
    /// `referable_properties`: `(property, generated CloudFormation type)`, for
    /// `!Ref <Id>.<Property>`.
    pub referable: &'static [(&'static str, &'static str)],
}

fn not_ported(p: &mut Parsed, _: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    Err(Error::NotImplemented(format!(
        "resource type {}",
        p.resource_type
    )))
}

/// A type upstream supports that sam-rs has not ported yet: it is recognised (so it is
/// not passed through as plain CloudFormation) and fails with `NotImplemented`.
macro_rules! pending {
    ($t:literal) => {
        &ResourceKind {
            resource_type: $t,
            properties: &[],
            translate: not_ported,
            referable: &[],
        }
    };
}

/// Every SAM resource type, in no particular order (dispatch is by type name).
pub static REGISTRY: &[&ResourceKind] = &[
    &function::KIND,
    pending!("AWS::Serverless::WebFunction"),
    &api::KIND,
    &http_api::KIND,
    pending!("AWS::Serverless::WebSocketApi"),
    pending!("AWS::Serverless::SimpleTable"),
    pending!("AWS::Serverless::Application"),
    pending!("AWS::Serverless::LayerVersion"),
    &state_machine::KIND,
    pending!("AWS::Serverless::Connector"),
    pending!("AWS::Serverless::GraphQLApi"),
    pending!("AWS::Serverless::CapacityProvider"),
    pending!("AWS::Serverless::NetworkConnector"),
    pending!("AWS::Serverless::MicrovmImage"),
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
    if kind.properties.is_empty() {
        return Err(Error::NotImplemented(format!(
            "resource type {}",
            kind.resource_type
        )));
    }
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
    crate::plugins::before_transform_resource(logical_id, kind.resource_type, &mut props)?;
    if dict.contains_key("Properties") {
        ctx.sam_resources_mut()[logical_id]["Properties"] = Value::Object(props.clone());
    }
    model::assign_and_validate(
        logical_id,
        kind.resource_type,
        kind.properties,
        &props,
        &dict,
    )
}
