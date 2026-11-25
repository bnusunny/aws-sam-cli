//! `AWS::Serverless::HttpApi` (upstream `SamHttpApi` in `model/sam_resources.py`).

use crate::error::TResult;
use crate::model::{pass, prop, CfnResource, Parsed, PropSpec, V};
use crate::resources::http_api_generator::HttpApiGenerator;
use crate::resources::ResourceKind;
use crate::translator::Ctx;
use crate::util::truthy;

const PROPERTIES: &[PropSpec] = &[
    prop("__MANAGE_SWAGGER", false, V::Bool),
    pass("Name"),
    prop("StageName", false, V::OneOf(&[V::Str, V::Dict])),
    prop("Tags", false, V::Dict),
    prop("PropagateTags", false, V::Bool),
    prop("DefinitionBody", false, V::Dict),
    prop("DefinitionUri", false, V::OneOf(&[V::Str, V::Dict])),
    prop("StageVariables", false, V::Dict),
    prop("CorsConfiguration", false, V::OneOf(&[V::Bool, V::Dict])),
    prop("AccessLogSettings", false, V::Dict),
    prop("DefaultRouteSettings", false, V::Dict),
    prop("Auth", false, V::Dict),
    prop("RouteSettings", false, V::Dict),
    prop("Domain", false, V::Dict),
    prop("FailOnWarnings", false, V::Bool),
    prop("Description", false, V::Str),
    prop("DisableExecuteApiEndpoint", false, V::Bool),
];

fn translate(p: &mut Parsed, ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    for name in ["CorsConfiguration", "Domain"] {
        if let Some(v) = p.get_mut(name) {
            let r = ctx.intrinsics.resolve_parameter_refs(v)?;
            p.props.insert(name.into(), r);
        }
    }
    // `route53_record_set_groups` is shared with every REST and HTTP API of the template.
    let mut groups = std::mem::take(&mut ctx.api.record_set_groups);
    let get = |n: &str| p.get(n).cloned();
    let gen = HttpApiGenerator {
        logical_id: p.logical_id.clone(),
        stage_variables: get("StageVariables"),
        depends_on: p.depends_on.clone(),
        definition_body: get("DefinitionBody"),
        definition_uri: get("DefinitionUri"),
        name: get("Name"),
        stage_name: get("StageName"),
        tags: get("Tags"),
        auth: get("Auth"),
        cors_configuration: get("CorsConfiguration"),
        access_log_settings: get("AccessLogSettings"),
        route_settings: get("RouteSettings"),
        default_route_settings: get("DefaultRouteSettings"),
        resource_attributes: p.attributes.clone(),
        passthrough_resource_attributes: p.passthrough_attributes(),
        domain: get("Domain"),
        fail_on_warnings: get("FailOnWarnings"),
        description: get("Description"),
        disable_execute_api_endpoint: get("DisableExecuteApiEndpoint"),
        ctx,
    };
    let g = gen.to_cloudformation(&mut groups);
    ctx.api.record_set_groups = groups;
    let g = g?;

    let mut resources = vec![g.http_api];
    resources.extend(g.permissions);
    resources.extend(g.domain);
    resources.extend(g.basepath_mappings);
    resources.extend(g.route53);
    resources.extend(g.stage);

    // `propagate_tags(resources, self.Tags, self.DefinitionBody is not None)`: the
    // generator mutated a non-empty `Tags` dict in place; Stage and DomainName take the
    // dict itself (the V2 Api's tags live in the OpenAPI body).
    let tags = if p.truthy("Tags") {
        g.tags
    } else {
        p.get("Tags").cloned()
    };
    if p.get("DefinitionBody").is_some() && tags.as_ref().is_some_and(truthy) {
        for r in &mut resources {
            if matches!(
                r.resource_type.as_str(),
                "AWS::ApiGatewayV2::Stage" | "AWS::ApiGatewayV2::DomainName"
            ) {
                r.set("Tags", tags.clone());
            }
        }
    }
    Ok(resources)
}

pub static KIND: ResourceKind = ResourceKind {
    resource_type: "AWS::Serverless::HttpApi",
    validate_setattr: true,
    properties: PROPERTIES,
    translate,
    referable: &[
        ("Stage", "AWS::ApiGatewayV2::Stage"),
        ("DomainName", "AWS::ApiGatewayV2::DomainName"),
    ],
};
