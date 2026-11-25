//! The API half of the plugin chain: `to_py27_compatible_template`,
//! DefaultDefinitionBodyPlugin, ImplicitRestApiPlugin, ImplicitHttpApiPlugin and
//! `Globals.fix_openapi_definitions`.

use serde_json::Value;

use crate::error::{Error, TResult};
use crate::resources::implicit_http_api;

/// DefaultDefinitionBodyPlugin, ImplicitRestApiPlugin and ImplicitHttpApiPlugin, in
/// upstream order.
pub fn before_transform_template(template: &mut Value) -> TResult<()> {
    implicit_http_api::add_default_definition_bodies(template)?;
    implicit_rest_api(template)?;
    implicit_http_api::on_before_transform_template(template)
}

fn implicit_rest_api(template: &Value) -> TResult<()> {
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
            if e.get("Type").and_then(Value::as_str) == Some("Api") {
                return Err(Error::NotImplemented(
                    "Api events (implicit API generation) are not yet ported".into(),
                ));
            }
        }
    }
    Ok(())
}

/// `Globals.fix_openapi_definitions` (runs at the end of GlobalsPlugin).
pub fn fix_openapi_definitions(_template: &mut Value) {}
