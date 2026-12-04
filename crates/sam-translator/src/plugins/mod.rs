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

use crate::error::TResult;

/// `on_before_transform_template` of every plugin, in order.
pub fn before_transform_template(
    template: &mut Value,
    _parameters: &Map<String, Value>,
    api: &mut crate::resources::api_state::State,
) -> TResult<()> {
    crate::resources::api_plugins::before_transform_template(template, api)?;
    globals::on_before_transform_template(template, api)?;
    crate::resources::api_plugins::fix_openapi_definitions(template, api);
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
