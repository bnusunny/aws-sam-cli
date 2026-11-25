//! `AWS::Serverless::MicrovmImage` (upstream `SamMicroVMImage`,
//! `model/microvm_image/generators.py`, `internal/schema_source/aws_serverless_microvmimage.py`).

use serde_json::{json, Value};

use crate::error::{Cause, TResult};
use crate::model::{prop_strict, CfnResource, Parsed, PropSpec, V};
use crate::policies::docs;
use crate::resources::gen_common::{main_resource, propagate_tags_combine, sam_tags};
use crate::resources::schema::{
    self, opt, req, Field, Ty, DICT_OR_INT, DICT_OR_STR, LIST_OF_DICT_OR_STR,
};
use crate::resources::ResourceKind;
use crate::translator::Ctx;
use crate::util::truthy;

static STR_OR_DICT: [V; 2] = [V::Str, V::Dict];

const PROPS: &[PropSpec] = &[
    prop_strict("Name", true, V::OneOf(&STR_OR_DICT)),
    prop_strict("CodeUri", true, V::OneOf(&STR_OR_DICT)),
    prop_strict("BaseImageArn", true, V::OneOf(&STR_OR_DICT)),
    prop_strict("BuildRoleArn", false, V::OneOf(&STR_OR_DICT)),
    prop_strict("BaseImageVersion", true, V::OneOf(&STR_OR_DICT)),
    prop_strict("Description", false, V::OneOf(&STR_OR_DICT)),
    prop_strict("Tags", false, V::Dict),
    prop_strict("Logging", false, V::Dict),
    prop_strict("EgressNetworkConnectors", false, V::List),
    prop_strict("CpuConfigurations", false, V::List),
    prop_strict("Resources", false, V::List),
    prop_strict("AdditionalOsCapabilities", false, V::List),
    prop_strict("Hooks", false, V::Dict),
    prop_strict("EnvironmentVariables", false, V::Dict),
    prop_strict("PropagateTags", false, V::Bool),
];

pub static KIND: ResourceKind = ResourceKind {
    resource_type: "AWS::Serverless::MicrovmImage",
    validate_setattr: true,
    properties: PROPS,
    translate,
    referable: &[],
};

// --- schema (aws_serverless_microvmimage.Properties) -----------------------------------
const HOOK_STATE: Ty = Ty::Union(&[Ty::Dict, Ty::Lit(&["ENABLED", "DISABLED"])]);
static RESOURCE_SPEC: &[Field] = &[req("MinimumMemoryInMiB", DICT_OR_INT)];
static CPU_CONFIGURATION: &[Field] = &[req(
    "Architecture",
    Ty::Union(&[Ty::Dict, Ty::Lit(&["ARM_64", "X86_64"])]),
)];
static MICROVM_HOOKS: &[Field] = &[
    opt("Run", HOOK_STATE),
    opt("RunTimeoutInSeconds", DICT_OR_INT),
    opt("Resume", HOOK_STATE),
    opt("ResumeTimeoutInSeconds", DICT_OR_INT),
    opt("Suspend", HOOK_STATE),
    opt("SuspendTimeoutInSeconds", DICT_OR_INT),
    opt("Terminate", HOOK_STATE),
    opt("TerminateTimeoutInSeconds", DICT_OR_INT),
];
static MICROVM_IMAGE_HOOKS: &[Field] = &[
    opt("Ready", HOOK_STATE),
    opt("ReadyTimeoutInSeconds", DICT_OR_INT),
    opt("Validate", HOOK_STATE),
    opt("ValidateTimeoutInSeconds", DICT_OR_INT),
];
static HOOKS: &[Field] = &[
    opt("Port", DICT_OR_INT),
    opt("MicrovmHooks", Ty::Model(MICROVM_HOOKS)),
    opt("MicrovmImageHooks", Ty::Model(MICROVM_IMAGE_HOOKS)),
];
static CLOUDWATCH_LOGGING: &[Field] =
    &[opt("LogGroup", DICT_OR_STR), opt("LogStream", DICT_OR_STR)];
static LOGGING: &[Field] = &[
    opt("Disabled", Ty::Bool),
    opt("CloudWatch", Ty::Model(CLOUDWATCH_LOGGING)),
];
static SCHEMA: &[Field] = &[
    req("Name", DICT_OR_STR),
    req("CodeUri", DICT_OR_STR),
    req("BaseImageArn", DICT_OR_STR),
    req("BaseImageVersion", DICT_OR_STR),
    opt("BuildRoleArn", DICT_OR_STR),
    opt("Description", DICT_OR_STR),
    opt("Tags", Ty::Dict),
    opt("Logging", Ty::Model(LOGGING)),
    opt("EgressNetworkConnectors", LIST_OF_DICT_OR_STR),
    opt("CpuConfigurations", Ty::List(&Ty::Model(CPU_CONFIGURATION))),
    opt("Resources", Ty::List(&Ty::Model(RESOURCE_SPEC))),
    opt(
        "AdditionalOsCapabilities",
        Ty::List(&Ty::Union(&[Ty::Dict, Ty::Lit(&["ALL"])])),
    ),
    opt("Hooks", Ty::Model(HOOKS)),
    opt("EnvironmentVariables", Ty::Dict),
    opt("PropagateTags", Ty::Bool),
];

fn or_default(f: &Parsed, name: &str, default: Value) -> Value {
    f.get(name)
        .filter(|v| truthy(v))
        .cloned()
        .unwrap_or(default)
}

/// `_build_s3_resource_arn`.
fn s3_resource_arn(f: &mut Parsed, ctx: &Ctx<'_>) -> TResult<Value> {
    let code_uri = f.props.get_mut("CodeUri").expect("CodeUri is required");
    let resolved = if code_uri.is_object() {
        ctx.intrinsics.resolve_parameter_refs(code_uri)?
    } else {
        code_uri.clone()
    };
    if let Some(rest) = resolved.as_str().and_then(|s| s.strip_prefix("s3://")) {
        let bucket = rest.split('/').next().unwrap_or_default();
        if !bucket.is_empty() {
            return Ok(json!({"Fn::Sub": format!("arn:${{AWS::Partition}}:s3:::{bucket}/*")}));
        }
        return Err(Cause::invalid_resource(
            &f.logical_id,
            "CodeUri must be a valid S3 URI with a bucket name (e.g. s3://bucket/key.zip).",
        )
        .into());
    }
    Ok(json!({"Fn::Sub": ["arn:${AWS::Partition}:s3:::${Bucket}/*",
        {"Bucket": {"Fn::Select": [2, {"Fn::Split": ["/", f.props["CodeUri"]]}]}}]}))
}

fn translate(f: &mut Parsed, ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    schema::validate_properties(&f.logical_id, &f.props, SCHEMA)?;
    let passthrough = f.passthrough_attributes();
    let mut resources = Vec::new();

    let mut build_role_arn = f.get("BuildRoleArn").cloned();
    if !build_role_arn.as_ref().is_some_and(truthy) {
        let mut role = CfnResource::with_attributes(
            format!("{}BuildRole", f.logical_id),
            "AWS::IAM::Role",
            &passthrough,
        );
        role.set(
            "AssumeRolePolicyDocument",
            docs::assume_role_for("lambda.amazonaws.com"),
        );
        let s3 = s3_resource_arn(f, ctx)?;
        role.set(
            "Policies",
            json!([{"PolicyName": "MicrovmImageBuildPolicy", "PolicyDocument": {
                "Version": "2012-10-17",
                "Statement": [
                    {"Effect": "Allow", "Action": ["s3:GetObject"], "Resource": s3},
                    {"Effect": "Allow", "Action": ["logs:CreateLogGroup", "logs:CreateLogStream", "logs:PutLogEvents"], "Resource": "*"},
                ]}}]),
        );
        role.set("Tags", sam_tags(None));
        build_role_arn = Some(role.get_att("Arn"));
        resources.push(role);
    }

    let mut image = main_resource(
        &f.logical_id,
        "AWS::Lambda::MicrovmImage",
        f.depends_on.as_ref(),
        &f.attributes,
    );
    image.set("Name", f.get("Name").cloned());
    image.set("CodeArtifact", json!({"Uri": f.props["CodeUri"]}));
    image.set("BaseImageArn", f.get("BaseImageArn").cloned());
    image.set("BuildRoleArn", build_role_arn);
    image.set("BaseImageVersion", f.get("BaseImageVersion").cloned());
    image.set("Description", or_default(f, "Description", json!("")));
    image.set("Tags", sam_tags(f.get("Tags")));
    image.set("Logging", or_default(f, "Logging", json!({})));
    image.set(
        "EgressNetworkConnectors",
        or_default(f, "EgressNetworkConnectors", json!([])),
    );
    image.set(
        "CpuConfigurations",
        or_default(f, "CpuConfigurations", json!([])),
    );
    image.set("Resources", or_default(f, "Resources", json!([])));
    image.set(
        "AdditionalOsCapabilities",
        or_default(f, "AdditionalOsCapabilities", json!([])),
    );
    image.set("Hooks", or_default(f, "Hooks", json!({})));
    let env: Vec<Value> = f
        .get("EnvironmentVariables")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| json!({"Key": k, "Value": v}))
                .collect()
        })
        .unwrap_or_default();
    image.set("EnvironmentVariables", Value::Array(env));
    resources.push(image);

    propagate_tags_combine(&mut resources, f.get("Tags"), f.get("PropagateTags"));
    Ok(resources)
}
