//! The plugin chain (upstream `translator.prepare_plugins`, `plugins/sam_plugins.py`).
//!
//! Upstream order: ServerlessAppPlugin, DefaultDefinitionBodyPlugin,
//! ImplicitRestApiPlugin, ImplicitHttpApiPlugin, GlobalsPlugin,
//! PolicyTemplatesForResourcePlugin. Each hook runs the plugins in that order.
//! ServerlessAppPlugin keeps state across its hooks, so the translate loop calls it
//! directly (`resources::application::ServerlessAppPlugin`).

pub mod globals;
pub mod policy_templates;

use serde_json::{Map, Value};

use crate::error::{Error, TResult};

/// `on_before_transform_template` of every plugin, in order.
pub fn before_transform_template(
    template: &mut Value,
    _parameters: &Map<String, Value>,
) -> TResult<()> {
    // DefaultDefinitionBodyPlugin only edits AWS::Serverless::Api / HttpApi, which are
    // not ported yet (they fail in the resource registry).
    implicit_api_before_template(template)?;
    globals::on_before_transform_template(template)?;
    Ok(())
}

/// `on_before_transform_resource` of every plugin, in order.
pub fn before_transform_resource(
    logical_id: &str,
    resource_type: &str,
    props: &mut Map<String, Value>,
) -> TResult<()> {
    policy_templates::on_before_transform_resource(logical_id, resource_type, props)
}

/// `on_after_transform_template` of every plugin, in order (only ServerlessAppPlugin
/// has one; the translate loop calls it on `Ctx::serverless_app`).
pub fn after_transform_template(_template: &mut Value) -> TResult<()> {
    Ok(())
}

/// ImplicitRestApiPlugin / ImplicitHttpApiPlugin: functions with `Api` / `HttpApi`
/// events need the implicit API generators, which a later item ports.
fn implicit_api_before_template(template: &Value) -> TResult<()> {
    let Some(resources) = template.get("Resources").and_then(Value::as_object) else {
        return Ok(());
    };
    for r in resources.values() {
        let ty = r.get("Type").and_then(Value::as_str);
        if !matches!(
            ty,
            Some("AWS::Serverless::Function" | "AWS::Serverless::StateMachine")
        ) {
            continue;
        }
        let Some(events) = r
            .get("Properties")
            .and_then(|p| p.get("Events"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        for e in events.values() {
            if let Some(t @ ("Api" | "HttpApi")) = e.get("Type").and_then(Value::as_str) {
                return Err(Error::NotImplemented(format!(
                    "{t} events (implicit API generation) are not yet ported"
                )));
            }
        }
    }
    Ok(())
}
