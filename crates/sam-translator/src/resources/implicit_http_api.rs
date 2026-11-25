//! ImplicitHttpApiPlugin (upstream `plugins/api/implicit_http_api_plugin.py`) and the
//! HttpApi half of DefaultDefinitionBodyPlugin.
//!
//! Not ported yet: a Function with an `HttpApi` event fails as NotImplemented.

use serde_json::Value;

use crate::error::{Error, TResult};

/// DefaultDefinitionBodyPlugin for `AWS::Serverless::HttpApi` (OpenAPI skeleton).
pub fn add_default_definition_bodies(_template: &mut Value) -> TResult<()> {
    Ok(())
}

/// `ImplicitHttpApiPlugin.on_before_transform_template`.
pub fn on_before_transform_template(template: &mut Value) -> TResult<()> {
    let Some(resources) = template.get("Resources").and_then(Value::as_object) else {
        return Ok(());
    };
    for r in resources.values() {
        if !matches!(
            r.get("Type").and_then(Value::as_str),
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
        if events
            .values()
            .any(|e| e.get("Type").and_then(Value::as_str) == Some("HttpApi"))
        {
            return Err(Error::NotImplemented(
                "HttpApi events (implicit HTTP API generation) are not yet ported".into(),
            ));
        }
    }
    Ok(())
}
