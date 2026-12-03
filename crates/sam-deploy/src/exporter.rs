//! `samcli/lib/package/artifact_exporter.py` + `packageable_resources.py` +
//! `samcli/lib/samlib/resource_metadata_normalizer.py`: walk a template, upload every
//! local artifact a packageable property names, and rewrite the property to its S3/ECR
//! location.
//!
//! Every exporter upstream registers is in [`SPECS`] with its property, artifact type and
//! rewrite rule. With `--language-extensions` the template is expanded first and the
//! URIs merged back into the `Fn::ForEach` form ([`crate::lang_ext`]); `Fn::ForEach`
//! entries themselves are never exported, as upstream. Not ported: the
//! `PackagePerformance` experimental upload cache and the Lambda Web Function code
//! bucket (`--resolve-s3` with `AWS::Serverless::WebFunction`): Web Function code goes to
//! the regular bucket, as upstream does when no code-bucket export is configured.

use std::path::Path;

use serde_json::{Map, Value};

use sam_common::aws::s3::BoxFuture;
use sam_template::pyjson;

use crate::archive::{self, ZipPermissions};
use crate::error::{DeployError, Result};
use crate::paths::{self, is_s3_protocol_url, is_s3_url, make_abs_path, parse_s3_url};
use crate::uploaders::{object_name, CodeSigner, Uploaders};
use sam_common::console::Console;
use sam_template::pyyaml;

const LAMBDA_LOCAL_RESOURCES: [&str; 5] = [
    "AWS::Lambda::Function",
    "AWS::Lambda::LayerVersion",
    "AWS::Serverless::Function",
    "AWS::Serverless::LayerVersion",
    "AWS::Serverless::WebFunction",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `ResourceZip`: property becomes `s3://bucket/key`.
    Zip,
    /// `ResourceWithS3UrlDict`: property becomes `{bucket_prop, key_prop[, version_prop]}`.
    S3Dict {
        bucket: &'static str,
        key: &'static str,
        version: Option<&'static str>,
    },
    /// `ResourceImage`: property becomes the pushed image URI.
    Image,
    /// `GraphQLApiCodeResource`: every `CodeUri` under `Resolvers`/`Functions`.
    GraphQlCode,
    /// `ServerlessMicrovmImageResource`.
    MicrovmServerless,
    /// `LambdaMicrovmImageResource`: `CodeArtifact` string or `CodeArtifact.Uri`.
    MicrovmLambda,
    /// `CloudFormationStackResource` / `ServerlessApplicationResource`: package the
    /// child template, upload it, point at its path-style URL.
    Stack,
    /// `CloudFormationStackSetResource`: upload the template file as-is.
    StackSet,
    /// `ECRResource`: nothing to export; used by delete.
    EcrRepo,
}

/// One exporter class upstream registers.
#[derive(Debug, Clone, Copy)]
pub struct Spec {
    pub resource_type: &'static str,
    pub property: &'static str,
    kind: Kind,
    force_zip: bool,
    package_null: bool,
    /// `ARTIFACT_TYPE`: `Zip` or `Image` (matched against `PackageType`, default `Zip`).
    image: bool,
}

const fn zip(t: &'static str, p: &'static str, force_zip: bool, package_null: bool) -> Spec {
    Spec {
        resource_type: t,
        property: p,
        kind: Kind::Zip,
        force_zip,
        package_null,
        image: false,
    }
}

const fn s3dict(
    t: &'static str,
    p: &'static str,
    (bucket, key, version): (&'static str, &'static str, Option<&'static str>),
    force_zip: bool,
    package_null: bool,
) -> Spec {
    Spec {
        resource_type: t,
        property: p,
        kind: Kind::S3Dict {
            bucket,
            key,
            version,
        },
        force_zip,
        package_null,
        image: false,
    }
}

const fn other(
    t: &'static str,
    p: &'static str,
    kind: Kind,
    package_null: bool,
    image: bool,
) -> Spec {
    Spec {
        resource_type: t,
        property: p,
        kind,
        force_zip: false,
        package_null,
        image,
    }
}

const BKV: (&str, &str, Option<&str>) = ("Bucket", "Key", Some("Version"));
const LAMBDA: (&str, &str, Option<&str>) = ("S3Bucket", "S3Key", Some("S3ObjectVersion"));

/// `RESOURCES_EXPORT_LIST` + the three stack exporters, in upstream's list order.
pub const SPECS: &[Spec] = &[
    zip("AWS::Serverless::Function", "CodeUri", true, true),
    other(
        "AWS::Serverless::Function",
        "ImageUri",
        Kind::Image,
        true,
        true,
    ),
    zip("AWS::Serverless::WebFunction", "CodeUri", true, true),
    zip("AWS::Serverless::Api", "DefinitionUri", false, false),
    zip("AWS::Serverless::HttpApi", "DefinitionUri", false, false),
    s3dict(
        "AWS::Serverless::StateMachine",
        "DefinitionUri",
        BKV,
        false,
        false,
    ),
    zip(
        "AWS::AppSync::GraphQLSchema",
        "DefinitionS3Location",
        false,
        false,
    ),
    zip(
        "AWS::AppSync::Resolver",
        "RequestMappingTemplateS3Location",
        false,
        false,
    ),
    zip(
        "AWS::AppSync::Resolver",
        "ResponseMappingTemplateS3Location",
        false,
        false,
    ),
    zip("AWS::AppSync::Resolver", "CodeS3Location", false, false),
    zip(
        "AWS::AppSync::FunctionConfiguration",
        "RequestMappingTemplateS3Location",
        false,
        false,
    ),
    zip(
        "AWS::AppSync::FunctionConfiguration",
        "ResponseMappingTemplateS3Location",
        false,
        false,
    ),
    zip(
        "AWS::AppSync::FunctionConfiguration",
        "CodeS3Location",
        false,
        false,
    ),
    s3dict(
        "AWS::ApiGateway::RestApi",
        "BodyS3Location",
        BKV,
        false,
        false,
    ),
    s3dict(
        "AWS::ApiGatewayV2::Api",
        "BodyS3Location",
        BKV,
        false,
        false,
    ),
    s3dict(
        "AWS::StepFunctions::StateMachine",
        "DefinitionS3Location",
        BKV,
        false,
        false,
    ),
    s3dict("AWS::Lambda::Function", "Code", LAMBDA, true, true),
    other(
        "AWS::Lambda::Function",
        "Code.ImageUri",
        Kind::Image,
        true,
        true,
    ),
    s3dict(
        "AWS::ElasticBeanstalk::ApplicationVersion",
        "SourceBundle",
        ("S3Bucket", "S3Key", None),
        false,
        true,
    ),
    zip("AWS::Serverless::LayerVersion", "ContentUri", true, true),
    s3dict("AWS::Lambda::LayerVersion", "Content", LAMBDA, true, true),
    zip("AWS::Glue::Job", "Command.ScriptLocation", false, true),
    zip(
        "AWS::CloudFormation::ModuleVersion",
        "ModulePackage",
        false,
        true,
    ),
    zip(
        "AWS::CloudFormation::ResourceVersion",
        "SchemaHandlerPackage",
        false,
        true,
    ),
    other(
        "AWS::ECR::Repository",
        "RepositoryName",
        Kind::EcrRepo,
        true,
        false,
    ),
    zip("AWS::Serverless::GraphQLApi", "SchemaUri", false, false),
    other(
        "AWS::Serverless::GraphQLApi",
        "CodeUri",
        Kind::GraphQlCode,
        false,
        false,
    ),
    other(
        "AWS::Serverless::MicrovmImage",
        "CodeUri",
        Kind::MicrovmServerless,
        false,
        false,
    ),
    other(
        "AWS::Lambda::MicrovmImage",
        "CodeArtifact",
        Kind::MicrovmLambda,
        true,
        false,
    ),
    other(
        "AWS::CloudFormation::Stack",
        "TemplateURL",
        Kind::Stack,
        true,
        false,
    ),
    other(
        "AWS::CloudFormation::StackSet",
        "TemplateURL",
        Kind::StackSet,
        true,
        false,
    ),
    other(
        "AWS::Serverless::Application",
        "Location",
        Kind::Stack,
        true,
        false,
    ),
];

/// `METADATA_EXPORTS`: `AWS::ServerlessRepo::Application` license and readme.
const METADATA_SPECS: &[Spec] = &[
    zip(
        "AWS::ServerlessRepo::Application",
        "LicenseUrl",
        false,
        false,
    ),
    zip(
        "AWS::ServerlessRepo::Application",
        "ReadmeUrl",
        false,
        false,
    ),
];

/// What the exporters share: uploaders, signer, the process working directory (upstream
/// checks some paths relative to it) and the console.
#[derive(Clone)]
pub struct ExportContext {
    pub uploaders: Uploaders,
    pub code_signer: CodeSigner,
    pub cwd: String,
    pub console: Console,
    /// `--language-extensions` (resolved with `SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS`):
    /// nested stack templates are expanded before export.
    pub language_extensions: bool,
}

// ---------------------------------------------------------------------------------------
// Value helpers (jmespath dotted search / botocore set_value_from_jmespath / truthiness).

/// `jmespath.search("A.B", d)`.
pub fn search<'a>(d: &'a Map<String, Value>, path: &str) -> Option<&'a Value> {
    let mut parts = path.split('.');
    let mut cur = d.get(parts.next()?)?;
    for p in parts {
        cur = cur.as_object()?.get(p)?;
    }
    Some(cur)
}

/// `set_value_from_jmespath(d, "A.B", value)`: missing parents become `{}`.
pub fn set_value(d: &mut Map<String, Value>, path: &str, value: Value) {
    match path.split_once('.') {
        None => {
            d.insert(path.to_string(), value);
        }
        Some((head, rest)) => {
            let child = d
                .entry(head.to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !child.is_object() {
                *child = Value::Object(Map::new());
            }
            if let Value::Object(m) = child {
                set_value(m, rest, value);
            }
        }
    }
}

/// Python truthiness.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `str(value)` the way upstream's messages render a property value.
pub fn py_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.into(),
        Some(Value::Number(n)) => pyjson::number_repr(n),
        Some(other) => other.to_string(),
    }
}

fn is_local_file(p: &str) -> bool {
    Path::new(p).is_file()
}

fn is_local_folder(p: &str) -> bool {
    Path::new(p).is_dir()
}

use cfn_language_extensions::utils::is_foreach_key;

/// Regular (non-`Fn::ForEach`) resource logical IDs whose value is a mapping.
pub fn regular_resource_ids(template: &Map<String, Value>) -> Vec<String> {
    template
        .get("Resources")
        .and_then(Value::as_object)
        .map(|r| {
            r.iter()
                .filter(|(k, v)| !is_foreach_key(k) && v.is_object())
                .map(|(k, _)| k.clone())
                .collect()
        })
        .unwrap_or_default()
}

fn resource_mut<'a>(
    template: &'a mut Map<String, Value>,
    id: &str,
) -> Option<&'a mut Map<String, Value>> {
    template
        .get_mut("Resources")?
        .as_object_mut()?
        .get_mut(id)?
        .as_object_mut()
}

// ---------------------------------------------------------------------------------------
// Resource ID / metadata normalizer.

/// `ResourceMetadataNormalizer.get_resource_id`.
pub fn get_resource_id(resource: &Map<String, Value>, logical_id: &str) -> String {
    let metadata = resource.get("Metadata").and_then(Value::as_object);
    if let Some(id) = metadata
        .and_then(|m| m.get("SamResourceId"))
        .and_then(Value::as_str)
    {
        if !id.is_empty() {
            return id.to_string();
        }
    }
    let Some(cdk_path) = metadata
        .and_then(|m| m.get("aws:cdk:path"))
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
    else {
        return logical_id.to_string();
    };
    let parts: Vec<&str> = cdk_path.split('/').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return logical_id.to_string();
    }
    let is_stack =
        resource.get("Type").and_then(Value::as_str) == Some("AWS::CloudFormation::Stack");
    let n = parts.len();
    let mut id =
        if parts[n - 1] == "Resource" || (is_stack && parts[n - 2].ends_with(".NestedStack")) {
            parts[n - 2]
        } else {
            parts[n - 1]
        };
    if is_stack {
        if let Some(stripped) = id.strip_suffix(".NestedStack") {
            id = stripped;
        }
    }
    id.to_string()
}

/// `pathlib.PurePosixPath(p)` rendered with `str()`.
fn pure_path(p: &str) -> String {
    if p.is_empty() {
        return ".".into();
    }
    let lead = if p.starts_with("//") && !p.starts_with("///") {
        "//"
    } else if p.starts_with('/') {
        "/"
    } else {
        ""
    };
    let parts: Vec<&str> = p
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    let s = format!("{lead}{}", parts.join("/"));
    if s.is_empty() {
        ".".into()
    } else {
        s
    }
}

fn is_cdk_project(template: &Map<String, Value>, cwd: &str) -> bool {
    let resources = template.get("Resources").and_then(Value::as_object);
    let metadata_resource = resources.is_some_and(|r| {
        r.values()
            .any(|v| v.get("Type").and_then(Value::as_str) == Some("AWS::CDK::Metadata"))
    });
    let cdk_path = resources.is_some_and(|r| {
        r.values().any(|v| {
            v.get("Metadata")
                .and_then(|m| m.get("aws:cdk:path"))
                .is_some_and(truthy)
        })
    });
    let files = std::fs::read_dir(cwd)
        .map(|rd| {
            rd.flatten().any(|e| {
                let n = e.file_name();
                n == "manifest.json" || n == "tree.json" || n == "cdk.json"
            })
        })
        .unwrap_or(false);
    metadata_resource || cdk_path || files
}

/// `ResourceMetadataNormalizer.normalize(template, normalize_parameters)`.
pub fn normalize(
    template: &mut Map<String, Value>,
    normalize_parameters: bool,
    cwd: &str,
    console: &Console,
) {
    for logical_id in regular_resource_ids(template) {
        let Some(resource) = resource_mut(template, &logical_id) else {
            continue;
        };
        let mut metadata = match resource.get("Metadata") {
            Some(v) if truthy(v) => v.as_object().cloned().unwrap_or_default(),
            _ => Map::new(),
        };
        let is_normalized = metadata.get("SamNormalized").is_some_and(truthy);
        if !is_normalized {
            let asset_property = metadata.get("aws:asset:property").cloned();
            let asset_path =
                if asset_property.as_ref().and_then(Value::as_str) == Some("Code.ImageUri") {
                    let asset_meta = extract_image_asset_metadata(&metadata);
                    for (k, v) in asset_meta {
                        metadata.insert(k, v);
                    }
                    Some(Value::String(logical_id.to_lowercase()))
                } else {
                    metadata.get("aws:asset:path").cloned()
                };
            let has_prop = asset_property.as_ref().is_some_and(truthy);
            let has_path = asset_path.as_ref().is_some_and(truthy);
            if has_prop && has_path {
                let key = py_str(asset_property.as_ref());
                if let Some(Value::Object(props)) = resource.get_mut("Properties") {
                    let nested: Vec<&str> = key.split('.').collect();
                    let mut target = props;
                    for k in &nested[..nested.len() - 1] {
                        target.insert(k.to_string(), Value::Object(Map::new()));
                        target = target
                            .get_mut(*k)
                            .and_then(Value::as_object_mut)
                            .expect("just inserted");
                    }
                    target.insert(
                        nested[nested.len() - 1].to_string(),
                        asset_path.clone().unwrap_or(Value::Null),
                    );
                }
                metadata.insert("SamNormalized".into(), Value::Bool(true));
            } else if has_prop || has_path {
                console.info(&format!(
                    "WARNING: Ignoring Metadata for Resource {logical_id}. Metadata contains only aws:asset:path or aws:assert:property but not both"
                ));
            }
        }
        if metadata.get("aws:asset:is-bundled").is_some_and(truthy) {
            metadata.insert("SkipBuild".into(), Value::Bool(true));
        }
        let rid = get_resource_id(resource, &logical_id);
        metadata.insert("SamResourceId".into(), Value::String(rid));
        resource.insert("Metadata".into(), Value::Object(metadata));
    }
    if normalize_parameters && is_cdk_project(template, cwd) {
        let resources_copy: Map<String, Value> = template
            .get("Resources")
            .and_then(Value::as_object)
            .map(|r| {
                r.iter()
                    .filter(|(_, v)| {
                        v.get("Type").and_then(Value::as_str).unwrap_or("")
                            != "AWS::CloudFormation::Stack"
                    })
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let as_string = pyjson::dumps(
            &Value::Object(resources_copy),
            &pyjson::DumpOptions::default(),
        );
        let re = regex::Regex::new(
            "^AssetParameters[0-9a-fA-F]{64}(?:S3Bucket|S3VersionKey|ArtifactHash)[0-9a-fA-F]{8}$",
        )
        .expect("static regex");
        if let Some(Value::Object(params)) = template.get_mut("Parameters") {
            for (name, p) in params.iter_mut() {
                if let Value::Object(p) = p {
                    if re.is_match(name)
                        && !p.contains_key("Default")
                        && p.get("Type").and_then(Value::as_str) == Some("String")
                        && !as_string.contains(&format!("\"Ref\": \"{name}\""))
                    {
                        p.insert("Default".into(), Value::String(" ".into()));
                    }
                }
            }
        }
    }
}

fn extract_image_asset_metadata(m: &Map<String, Value>) -> Map<String, Value> {
    let asset_path = pure_path(
        m.get("aws:asset:path")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let dockerfile = pure_path(
        m.get("aws:asset:dockerfile-path")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let mut out = Map::new();
    out.insert("Dockerfile".into(), Value::String(dockerfile));
    out.insert("DockerContext".into(), Value::String(asset_path));
    out.insert(
        "DockerBuildArgs".into(),
        m.get("aws:asset:docker-build-args")
            .cloned()
            .unwrap_or(Value::Object(Map::new())),
    );
    out.insert(
        "DockerBuildExtraParams".into(),
        m.get("aws:asset:docker-build-extra-params")
            .cloned()
            .unwrap_or(Value::Array(Vec::new())),
    );
    out
}

// ---------------------------------------------------------------------------------------
// Upload helpers (samcli/lib/package/utils.py).

impl ExportContext {
    /// `upload_local_artifacts`.
    #[allow(clippy::too_many_arguments)]
    async fn upload_local_artifacts(
        &self,
        resource_type: &str,
        resource_id: &str,
        resource: &Map<String, Value>,
        property_path: &str,
        parent_dir: &str,
        extension: Option<&str>,
        local_path: Option<Value>,
    ) -> Result<String> {
        let local = match local_path {
            Some(v) if !v.is_null() => v,
            _ => search(resource, property_path)
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or_else(|| Value::String(parent_dir.to_string())),
        };
        if is_s3_protocol_url(&local) {
            return Ok(local.as_str().unwrap_or_default().to_string());
        }
        let Some(local) = local.as_str() else {
            return Err(DeployError::InvalidLocalPath {
                resource_id: resource_id.into(),
                property_name: property_path.into(),
                local_path: py_str(Some(&local)),
            });
        };
        let local = make_abs_path(parent_dir, local);
        if is_local_folder(&local) {
            let md5 = archive::dir_checksum(&local)?;
            let perms = if LAMBDA_LOCAL_RESOURCES.contains(&resource_type) {
                ZipPermissions::Lambda
            } else {
                ZipPermissions::Plain
            };
            let zip = archive::make_zip(&local, perms)?;
            return self
                .uploader_for(resource_type)
                .upload_bytes(zip, &object_name(&md5, extension))
                .await;
        }
        if is_local_file(&local) {
            return self
                .uploader_for(resource_type)
                .upload_with_dedup(Path::new(&local), None, None)
                .await;
        }
        Err(DeployError::InvalidLocalPath {
            resource_id: resource_id.into(),
            property_name: property_path.into(),
            local_path: local,
        })
    }

    /// `Uploaders.get(EXPORT_DESTINATION)`: Web Function code goes to the stack's code
    /// bucket when there is one.
    fn uploader_for(&self, resource_type: &str) -> &crate::uploaders::S3Uploader {
        match &self.uploaders.web_function {
            Some((u, _)) if resource_type == "AWS::Serverless::WebFunction" => u,
            _ => &self.uploaders.s3,
        }
    }

    /// `ResourceZip.do_export`.
    async fn zip_do_export(
        &self,
        spec: &Spec,
        resource_id: &str,
        resource: &mut Map<String, Value>,
        parent_dir: &str,
        property_path: &str,
        local_path: Option<Value>,
    ) -> Result<()> {
        let sign = self.code_signer.should_sign_package(resource_id);
        let ext = if sign { Some("zip") } else { None };
        let mut url = self
            .upload_local_artifacts(
                spec.resource_type,
                resource_id,
                resource,
                property_path,
                parent_dir,
                ext,
                local_path,
            )
            .await?;
        if sign {
            let version = self.uploaders.s3.get_version_of_artifact(&url).await?;
            url = self
                .code_signer
                .sign_package(resource_id, &url, &version, &self.console)
                .await?;
        }
        // `ServerlessWebFunctionResource.do_export`: code uploaded to the stack's code
        // bucket names the bucket through its export (CloudFormation then keeps the bucket
        // stack while this stack uses it); code already in S3 keeps its location.
        if spec.resource_type == "AWS::Serverless::WebFunction" {
            let original_s3 = search(resource, property_path).is_some_and(is_s3_protocol_url);
            if let (Some((_, export)), false) = (&self.uploaders.web_function, original_s3) {
                if let Some(loc) = parse_s3_url(&url, true) {
                    let mut code = Map::new();
                    code.insert(
                        "Bucket".into(),
                        serde_json::json!({"Fn::ImportValue": export}),
                    );
                    code.insert("Key".into(), Value::String(loc.key));
                    if let Some(v) = loc.version {
                        code.insert("Version".into(), Value::String(v));
                    }
                    set_value(resource, property_path, Value::Object(code));
                    return Ok(());
                }
            }
        }
        set_value(resource, property_path, Value::String(url));
        Ok(())
    }

    fn export_failed(
        resource_id: &str,
        property: &str,
        value: Option<&Value>,
        ex: DeployError,
    ) -> DeployError {
        DeployError::ExportFailed {
            resource_id: resource_id.into(),
            property_name: property.into(),
            property_value: py_str(value),
            ex: ex.to_string(),
        }
    }

    /// `ResourceZip.export` for the zip-like kinds.
    async fn export_zip_like(
        &self,
        spec: &Spec,
        resource_id: &str,
        resource: &mut Map<String, Value>,
        parent_dir: &str,
        params: Option<&Map<String, Value>>,
    ) -> Result<()> {
        if resource.get("InlineCode").is_some_and(|v| !v.is_null()) {
            return Ok(());
        }
        let property_value = search(resource, spec.property).cloned();
        if !property_value.as_ref().is_some_and(truthy) && !spec.package_null {
            return Ok(());
        }
        if property_value.as_ref().is_some_and(Value::is_object) {
            return Ok(());
        }
        // FORCE_ZIP: a lone (non-zip) file is copied into a temp dir and that dir zipped.
        // Upstream checks the raw value against the process working directory.
        let mut temp_dir = None;
        if spec.force_zip {
            if let Some(p) = property_value.as_ref().and_then(Value::as_str) {
                let in_cwd = paths::in_cwd(&self.cwd, p);
                if in_cwd.is_file() && !archive::is_zip_file(&in_cwd) {
                    let dir = tempfile::tempdir()?;
                    std::fs::copy(&in_cwd, dir.path().join(paths::basename(p)))?;
                    set_value(
                        resource,
                        spec.property,
                        Value::String(paths::path_str(dir.path())),
                    );
                    temp_dir = Some(dir);
                }
            }
        }
        let r = match spec.kind {
            Kind::S3Dict {
                bucket,
                key,
                version,
            } => {
                match self
                    .upload_local_artifacts(
                        spec.resource_type,
                        resource_id,
                        resource,
                        spec.property,
                        parent_dir,
                        None,
                        None,
                    )
                    .await
                {
                    Ok(url) => match parse_s3_url(&url, version.is_some()) {
                        Some(loc) => {
                            set_value(
                                resource,
                                spec.property,
                                Value::Object(loc.to_map(bucket, key, version)),
                            );
                            Ok(())
                        }
                        None => Err(DeployError::User(format!(
                            "URL given to the parse method is not a valid S3 url {url}"
                        ))),
                    },
                    Err(e) => Err(e),
                }
            }
            Kind::Stack => {
                self.stack_do_export(spec, resource_id, resource, parent_dir, params)
                    .await
            }
            Kind::StackSet => {
                self.stackset_do_export(spec, resource_id, resource, parent_dir)
                    .await
            }
            _ => {
                self.zip_do_export(spec, resource_id, resource, parent_dir, spec.property, None)
                    .await
            }
        };
        drop(temp_dir);
        r.map_err(|e| Self::export_failed(resource_id, spec.property, property_value.as_ref(), e))
    }

    /// `CloudFormationStackResource.do_export`.
    async fn stack_do_export(
        &self,
        spec: &Spec,
        resource_id: &str,
        resource: &mut Map<String, Value>,
        parent_dir: &str,
        params: Option<&Map<String, Value>>,
    ) -> Result<()> {
        let Some(template_path) = resource.get(spec.property).cloned() else {
            return Ok(());
        };
        if template_path.is_null() {
            return Ok(());
        }
        let Some(template_path) = template_path.as_str() else {
            return Err(DeployError::User(format!(
                "expected string or bytes-like object, got '{}'",
                py_type(&template_path)
            )));
        };
        if is_s3_url(template_path) {
            return Ok(());
        }
        let abs = make_abs_path(parent_dir, template_path);
        if !is_local_file(&abs) {
            return Err(DeployError::InvalidTemplateUrlParameter {
                resource_id: resource_id.into(),
                property_name: spec.property.into(),
                template_path: abs,
            });
        }
        let exported = if self.language_extensions {
            self.stack_export_with_language_extensions(
                template_path,
                parent_dir,
                &abs,
                resource_id,
                resource,
                params,
            )
            .await?
        } else {
            let child = TemplateExport::from_file(self, template_path, parent_dir, resource_id)?;
            child.export().await?
        };
        let text = pyyaml::dump(&Value::Object(exported));
        let remote = object_name(&archive::md5_hex(text.as_bytes()), Some("template"));
        let url = self
            .uploaders
            .s3
            .upload_bytes(text.into_bytes(), &remote)
            .await?;
        let loc = parse_s3_url(&url, true).unwrap_or(paths::S3Location {
            bucket: String::new(),
            key: String::new(),
            version: None,
        });
        let https = self
            .uploaders
            .s3
            .to_path_style_s3_url(&loc.key, loc.version.as_deref());
        set_value(resource, spec.property, Value::String(https));
        Ok(())
    }

    /// `CloudFormationStackSetResource.do_export`.
    async fn stackset_do_export(
        &self,
        spec: &Spec,
        resource_id: &str,
        resource: &mut Map<String, Value>,
        parent_dir: &str,
    ) -> Result<()> {
        let Some(Value::String(template_path)) = resource.get(spec.property).cloned() else {
            return Ok(());
        };
        if is_s3_url(&template_path) {
            return Ok(());
        }
        let abs = make_abs_path(parent_dir, &template_path);
        if !is_local_file(&abs) {
            return Err(DeployError::InvalidTemplateUrlParameter {
                resource_id: resource_id.into(),
                property_name: spec.property.into(),
                template_path: abs,
            });
        }
        let remote = object_name(&archive::file_checksum(Path::new(&abs))?, Some("template"));
        let url = self.uploaders.s3.upload(Path::new(&abs), &remote).await?;
        let loc = parse_s3_url(&url, true).unwrap_or(paths::S3Location {
            bucket: String::new(),
            key: String::new(),
            version: None,
        });
        let https = self
            .uploaders
            .s3
            .to_path_style_s3_url(&loc.key, loc.version.as_deref());
        set_value(resource, spec.property, Value::String(https));
        Ok(())
    }

    /// `ResourceImage.export`.
    async fn export_image(
        &self,
        spec: &Spec,
        resource_id: &str,
        resource: &mut Map<String, Value>,
        parent_dir: &str,
    ) -> Result<()> {
        let property_value = search(resource, spec.property).cloned();
        if property_value.as_ref().is_some_and(Value::is_object) {
            return Ok(());
        }
        let r = async {
            let image = property_value.as_ref().filter(|v| truthy(v)).ok_or(
                DeployError::ImageNotFound {
                    resource_id: resource_id.into(),
                    property_name: spec.property.into(),
                },
            )?;
            let image = py_str(Some(image));
            if paths::is_ecr_url(&image) {
                return Ok(image);
            }
            let archive_path = make_abs_path(parent_dir, &image);
            let image = if is_local_file(&archive_path) {
                archive_path
            } else {
                image
            };
            self.uploaders.ecr.upload(&image, resource_id).await
        }
        .await;
        match r {
            Ok(url) => {
                set_value(resource, spec.property, Value::String(url));
                Ok(())
            }
            Err(e) => Err(Self::export_failed(
                resource_id,
                spec.property,
                property_value.as_ref(),
                e,
            )),
        }
    }

    /// `GraphQLApiCodeResource.export`.
    async fn export_graphql_code(
        &self,
        spec: &Spec,
        resource_id: &str,
        resource: &mut Map<String, Value>,
        parent_dir: &str,
    ) -> Result<()> {
        if resource.get("InlineCode").is_some_and(|v| !v.is_null()) {
            return Ok(());
        }
        // find_all_paths_and_values: depth-first with an explicit stack (LIFO).
        let mut root = Map::new();
        for k in ["Resolvers", "Functions"] {
            if let Some(v) = resource.get(k) {
                root.insert(k.to_string(), v.clone());
            }
        }
        let mut stack: Vec<(Value, String)> = vec![(Value::Object(root), String::new())];
        let mut found: Vec<(String, Value)> = Vec::new();
        while let Some((node, path)) = stack.pop() {
            if let Value::Object(m) = node {
                for (k, v) in m {
                    if k == spec.property {
                        found.push((format!("{path}{k}"), v));
                    } else if v.is_object() {
                        stack.push((v, format!("{path}{k}.")));
                    }
                }
            }
        }
        for (path, value) in found {
            if value.is_object() {
                return Ok(());
            }
            self.zip_do_export(
                spec,
                resource_id,
                resource,
                parent_dir,
                &path,
                Some(value.clone()),
            )
            .await
            .map_err(|e| Self::export_failed(resource_id, &path, Some(&value), e))?;
        }
        Ok(())
    }

    /// `_check_microvm_image_source`.
    fn check_microvm_source(
        &self,
        resource_id: &str,
        property: &str,
        local: &str,
        parent_dir: &str,
    ) -> Result<()> {
        let abs = make_abs_path(parent_dir, local);
        if is_local_file(&abs) && !archive::is_zip_file(Path::new(&abs)) {
            return Err(DeployError::ExportFailed {
                resource_id: resource_id.into(),
                property_name: property.into(),
                property_value: local.into(),
                ex: format!(
                    "'{abs}' is a file. A MicrovmImage source must be a directory containing a Dockerfile, or a .zip of one, for example '{}'.",
                    paths::dirname(&abs)
                ),
            });
        }
        if is_local_folder(&abs) {
            let found: Vec<&str> = [".aws-sam", ".git"]
                .into_iter()
                .filter(|n| Path::new(&abs).join(n).is_dir())
                .collect();
            if !found.is_empty() {
                self.console.info(&format!(
                    "MicrovmImage '{resource_id}': {property} directory '{abs}' contains {}, and the whole directory is uploaded. Put the Dockerfile and application code in a subdirectory and point {property} at it, or point {property} at a prepared .zip.",
                    found.join(" and ")
                ));
            }
        }
        Ok(())
    }

    async fn export_microvm_lambda(
        &self,
        spec: &Spec,
        resource_id: &str,
        resource: &mut Map<String, Value>,
        parent_dir: &str,
    ) -> Result<()> {
        if resource.get("InlineCode").is_some_and(|v| !v.is_null()) {
            return Ok(());
        }
        let artifact = resource.get(spec.property).cloned();
        let (local, path) = match &artifact {
            Some(Value::Object(m)) => (m.get("Uri").cloned(), format!("{}.Uri", spec.property)),
            other => (other.clone(), spec.property.to_string()),
        };
        let Some(local) = local
            .as_ref()
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            return Ok(());
        };
        let wrap = |resource: &mut Map<String, Value>| {
            if path == spec.property {
                let v = resource.get(spec.property).cloned().unwrap_or(Value::Null);
                let mut m = Map::new();
                m.insert("Uri".into(), v);
                resource.insert(spec.property.into(), Value::Object(m));
            }
        };
        if parse_s3_url(&local, false).is_some() {
            wrap(resource);
            return Ok(());
        }
        self.check_microvm_source(resource_id, &path, &local, parent_dir)?;
        match self
            .zip_do_export(spec, resource_id, resource, parent_dir, &path, None)
            .await
        {
            Ok(()) => {
                wrap(resource);
                Ok(())
            }
            Err(e) => Err(Self::export_failed(
                resource_id,
                &path,
                Some(&Value::String(local)),
                e,
            )),
        }
    }

    /// Run one exporter on one resource.
    async fn export_one(
        &self,
        spec: &Spec,
        resource_id: &str,
        resource: &mut Map<String, Value>,
        parent_dir: &str,
        params: Option<&Map<String, Value>>,
    ) -> Result<()> {
        match spec.kind {
            Kind::EcrRepo => Ok(()),
            Kind::Image => {
                self.export_image(spec, resource_id, resource, parent_dir)
                    .await
            }
            Kind::GraphQlCode => {
                self.export_graphql_code(spec, resource_id, resource, parent_dir)
                    .await
            }
            Kind::MicrovmLambda => {
                self.export_microvm_lambda(spec, resource_id, resource, parent_dir)
                    .await
            }
            Kind::MicrovmServerless => {
                if resource.get("InlineCode").is_none_or(Value::is_null) {
                    if let Some(code) = resource.get(spec.property).and_then(Value::as_str) {
                        if !code.is_empty() && parse_s3_url(code, false).is_none() {
                            let code = code.to_string();
                            self.check_microvm_source(
                                resource_id,
                                spec.property,
                                &code,
                                parent_dir,
                            )?;
                        }
                    }
                }
                self.export_zip_like(spec, resource_id, resource, parent_dir, params)
                    .await
            }
            _ => {
                self.export_zip_like(spec, resource_id, resource, parent_dir, params)
                    .await
            }
        }
    }

    /// `include_transform_export_handler` over the whole template
    /// (`_export_global_artifacts_pass`).
    pub(crate) fn global_artifacts_pass<'a>(
        &'a self,
        node: &'a mut Map<String, Value>,
        template_dir: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let keys: Vec<String> = node.keys().cloned().collect();
            for key in keys {
                let Some(val) = node.get_mut(&key) else {
                    continue;
                };
                if key == "Fn::Transform" {
                    if let Value::Object(t) = val {
                        if t.get("Name").and_then(Value::as_str) == Some("AWS::Include") {
                            let loc = t.get("Parameters").and_then(|p| p.get("Location")).cloned();
                            if let Some(Value::String(loc)) = loc {
                                if !loc.is_empty() && parse_s3_url(&loc, false).is_none() {
                                    let abs = paths::join(template_dir, &loc);
                                    if !is_local_file(&abs) {
                                        return Err(DeployError::InvalidLocalPath {
                                            resource_id: "AWS::Include".into(),
                                            property_name: "Location".into(),
                                            local_path: abs,
                                        });
                                    }
                                    let url = self
                                        .uploaders
                                        .s3
                                        .upload_with_dedup(Path::new(&abs), None, None)
                                        .await?;
                                    if let Some(Value::Object(p)) = t.get_mut("Parameters") {
                                        p.insert("Location".into(), Value::String(url));
                                    }
                                }
                            }
                        }
                    }
                } else if let Value::Object(m) = val {
                    self.global_artifacts_pass(m, template_dir).await?;
                } else if let Value::Array(items) = val {
                    for item in items.iter_mut() {
                        if let Value::Object(m) = item {
                            self.global_artifacts_pass(m, template_dir).await?;
                        }
                    }
                }
            }
            Ok(())
        })
    }
}

fn py_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// `Template` from `artifact_exporter.py`.
pub struct TemplateExport<'c> {
    ctx: &'c ExportContext,
    pub template: Map<String, Value>,
    pub template_dir: String,
    parent_stack_id: String,
    /// `Template(parameter_values=...)`: passed to nested stack exporters so a child's
    /// language extensions see the parent's pseudo parameters and rebindings.
    pub parameter_values: Option<Map<String, Value>>,
}

impl<'c> TemplateExport<'c> {
    /// `Template(template_path, parent_dir, ..., template_dict=d, normalize_template=True,
    /// normalize_parameters=True)`.
    pub fn from_value(
        ctx: &'c ExportContext,
        template_path: &str,
        parent_dir: &str,
        template: Value,
    ) -> Result<Self> {
        let Value::Object(mut template) = template else {
            return Err(DeployError::Template("template is not a mapping".into()));
        };
        let template_dir = if parent_dir.is_empty() {
            ctx.cwd.clone()
        } else {
            paths::dirname(&paths::abspath(
                &ctx.cwd,
                &make_abs_path(parent_dir, template_path),
            ))
        };
        normalize(&mut template, true, &ctx.cwd, &ctx.console);
        Ok(TemplateExport {
            ctx,
            template,
            template_dir,
            parent_stack_id: String::new(),
            parameter_values: None,
        })
    }

    /// `Template(template_path, parent_dir, ..., parent_stack_id=...)` reading the file.
    pub fn from_file(
        ctx: &'c ExportContext,
        template_path: &str,
        parent_dir: &str,
        parent_stack_id: &str,
    ) -> Result<Self> {
        if !(parent_dir.starts_with('/') && is_local_folder(parent_dir)) {
            return Err(DeployError::User(format!(
                "parent_dir parameter must be an absolute path to a folder {parent_dir}"
            )));
        }
        let abs = make_abs_path(parent_dir, template_path);
        let text = std::fs::read_to_string(&abs)?;
        let value = sam_template::yaml::load_template(&text, sam_template::LoadMode::Cli)
            .map_err(|e| DeployError::Template(e.to_string()))?;
        let Value::Object(mut template) = value else {
            return Err(DeployError::Template(format!("{abs} is not a mapping")));
        };
        normalize(&mut template, true, &ctx.cwd, &ctx.console);
        Ok(TemplateExport {
            ctx,
            template,
            template_dir: paths::dirname(&abs),
            parent_stack_id: parent_stack_id.to_string(),
            parameter_values: None,
        })
    }

    /// `Template(..., parameter_values=...)`.
    pub fn with_parameter_values(mut self, parameter_values: Option<Map<String, Value>>) -> Self {
        self.parameter_values = parameter_values;
        self
    }

    /// `Template(..., parent_stack_id=...)`.
    pub fn with_parent_stack_id(mut self, parent_stack_id: &str) -> Self {
        self.parent_stack_id = parent_stack_id.to_string();
        self
    }

    /// Apply `Globals.Function.CodeUri` to functions without one (`_apply_global_values`).
    fn apply_global_values(&mut self) {
        let global = self
            .template
            .get("Globals")
            .and_then(|g| g.get("Function"))
            .and_then(|f| f.get("CodeUri"))
            .cloned();
        let Some(global) = global.filter(|g| !g.is_null()) else {
            return;
        };
        for id in regular_resource_ids(&self.template) {
            let Some(r) = resource_mut(&mut self.template, &id) else {
                continue;
            };
            let is_fn = r.get("Type").and_then(Value::as_str) == Some("AWS::Serverless::Function");
            if let Some(Value::Object(props)) = r.get_mut("Properties") {
                if is_fn && !props.contains_key("CodeUri") {
                    props.insert("CodeUri".into(), global.clone());
                }
            }
        }
    }

    /// `Template.export()`: the packaged template.
    pub fn export(mut self) -> BoxFuture<'c, Result<Map<String, Value>>> {
        Box::pin(async move {
            let ctx = self.ctx;
            // _export_metadata
            if let Some(Value::Object(meta)) = self.template.get_mut("Metadata") {
                for spec in METADATA_SPECS {
                    if let Some(Value::Object(d)) = meta.get_mut(spec.resource_type) {
                        ctx.export_zip_like(spec, spec.resource_type, d, &self.template_dir, None)
                            .await?;
                    }
                }
            }
            if !self.template.contains_key("Resources") {
                return Ok(self.template);
            }
            self.apply_global_values();
            let dir = self.template_dir.clone();
            ctx.global_artifacts_pass(&mut self.template, &dir).await?;
            for logical_id in regular_resource_ids(&self.template) {
                let Some(resource) = resource_mut(&mut self.template, &logical_id) else {
                    continue;
                };
                let rtype = resource
                    .get("Type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let resource_id = get_resource_id(resource, &logical_id);
                let full_path = if self.parent_stack_id.is_empty() {
                    resource_id
                } else {
                    format!("{}/{resource_id}", self.parent_stack_id)
                };
                // `resource.get("Properties", {})`: exporting into a missing Properties
                // still uploads, into a dict that is then dropped.
                let mut detached = Map::new();
                let props: &mut Map<String, Value> = match resource.get_mut("Properties") {
                    Some(Value::Object(p)) => p,
                    Some(_) => {
                        return Err(DeployError::Template(format!(
                            "'NoneType' object has no attribute 'get' (Properties of {logical_id})"
                        )))
                    }
                    None => &mut detached,
                };
                for spec in SPECS {
                    if spec.resource_type != rtype {
                        continue;
                    }
                    let package_type = props
                        .get("PackageType")
                        .and_then(Value::as_str)
                        .unwrap_or("Zip");
                    let want = if spec.image { "Image" } else { "Zip" };
                    if package_type != want {
                        continue;
                    }
                    ctx.export_one(
                        spec,
                        &full_path,
                        props,
                        &dir,
                        self.parameter_values.as_ref(),
                    )
                    .await?;
                }
            }
            Ok(self.template)
        })
    }
}

// ---------------------------------------------------------------------------------------
// Read-side helpers used by delete.

/// `Template.get_s3_info()`: the bucket and prefix of the first S3 artifact found.
pub fn get_s3_info(template: &Map<String, Value>) -> (Option<String>, Option<String>) {
    let mut t = template.clone();
    apply_globals_in(&mut t);
    for id in regular_resource_ids(&t) {
        let r = &t["Resources"][&id];
        let rtype = r.get("Type").and_then(Value::as_str).unwrap_or("");
        let empty = Map::new();
        let props = r
            .get("Properties")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        for spec in SPECS {
            if spec.resource_type != rtype || spec.image || matches!(spec.kind, Kind::EcrRepo) {
                continue;
            }
            if props
                .get("PackageType")
                .and_then(Value::as_str)
                .unwrap_or("Zip")
                != "Zip"
            {
                continue;
            }
            let (bucket, key) = property_s3_location(spec, props);
            let prefix = key.and_then(|k| k.rsplit_once('/').map(|(p, _)| p.to_string()));
            if bucket.is_some() {
                return (bucket, prefix);
            }
            break;
        }
    }
    (None, None)
}

fn apply_globals_in(t: &mut Map<String, Value>) {
    let global = t
        .get("Globals")
        .and_then(|g| g.get("Function"))
        .and_then(|f| f.get("CodeUri"))
        .cloned();
    if let Some(g) = global.filter(|g| !g.is_null()) {
        for id in regular_resource_ids(t) {
            if let Some(r) = resource_mut(t, &id) {
                let is_fn =
                    r.get("Type").and_then(Value::as_str) == Some("AWS::Serverless::Function");
                if let Some(Value::Object(p)) = r.get_mut("Properties") {
                    if is_fn && !p.contains_key("CodeUri") {
                        p.insert("CodeUri".into(), g.clone());
                    }
                }
            }
        }
    }
}

/// `get_property_value` of the S3 exporters: `(Bucket, Key)` when both are known strings.
fn property_s3_location(
    spec: &Spec,
    props: &Map<String, Value>,
) -> (Option<String>, Option<String>) {
    match spec.kind {
        Kind::S3Dict { bucket, key, .. } => {
            let d = props.get(spec.property).and_then(Value::as_object);
            let b = d.and_then(|d| d.get(bucket)).and_then(Value::as_str);
            let k = d.and_then(|d| d.get(key)).and_then(Value::as_str);
            match (b, k) {
                (Some(b), Some(k)) => (Some(b.into()), Some(k.into())),
                _ => (None, None),
            }
        }
        Kind::MicrovmLambda => {
            let v = props.get(spec.property);
            let uri = match v {
                Some(Value::Object(m)) => m.get("Uri"),
                other => other,
            };
            match uri
                .and_then(Value::as_str)
                .and_then(|u| parse_s3_url(u, false))
            {
                Some(l) => (Some(l.bucket), Some(l.key)),
                None => (None, None),
            }
        }
        _ => match search(props, spec.property)
            .and_then(Value::as_str)
            .and_then(|u| parse_s3_url(u, false))
        {
            Some(l) => (Some(l.bucket), Some(l.key)),
            None => (None, None),
        },
    }
}

/// `Template.get_ecr_repos()`: logical ID -> repository name of non-retained
/// `AWS::ECR::Repository` resources.
pub fn get_ecr_repos(template: &Map<String, Value>) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    for id in regular_resource_ids(template) {
        let r = &template["Resources"][&id];
        if r.get("DeletionPolicy").and_then(Value::as_str) == Some("Retain")
            || r.get("Type").and_then(Value::as_str) != Some("AWS::ECR::Repository")
        {
            continue;
        }
        let name = r
            .get("Properties")
            .and_then(|p| p.get("RepositoryName"))
            .and_then(Value::as_str)
            .map(str::to_string);
        out.push((id, name));
    }
    out
}

/// `Template.delete(retain_resources)`: remove the artifacts a deployed template points at.
pub async fn delete_artifacts(
    ctx: &ExportContext,
    template: &Map<String, Value>,
    retain: &[String],
) -> Result<()> {
    let mut t = template.clone();
    apply_globals_in(&mut t);
    for id in regular_resource_ids(&t) {
        let r = &t["Resources"][&id];
        if r.get("DeletionPolicy").and_then(Value::as_str) == Some("Retain") || retain.contains(&id)
        {
            continue;
        }
        let rtype = r.get("Type").and_then(Value::as_str).unwrap_or("");
        let empty = Map::new();
        let props = r
            .get("Properties")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        for spec in SPECS {
            if spec.resource_type != rtype {
                continue;
            }
            let want = if spec.image { "Image" } else { "Zip" };
            if props
                .get("PackageType")
                .and_then(Value::as_str)
                .unwrap_or("Zip")
                != want
            {
                continue;
            }
            match spec.kind {
                Kind::EcrRepo => {
                    if let Some(name) = search(props, spec.property)
                        .and_then(Value::as_str)
                        .filter(|n| !n.is_empty())
                    {
                        ctx.uploaders.ecr.delete_ecr_repository(name).await?;
                    }
                }
                Kind::Image => {
                    if let Some(uri) = props.get(spec.property).and_then(Value::as_str) {
                        if paths::is_ecr_url(uri) {
                            ctx.uploaders
                                .ecr
                                .delete_artifact(uri, &id, spec.property)
                                .await?;
                        }
                    }
                }
                Kind::GraphQlCode | Kind::Stack | Kind::StackSet => {
                    // ResourceZip.delete on a property that is not a plain s3:// URL
                    // finds no key and deletes nothing.
                    if let (_, Some(key)) = property_s3_location(spec, props) {
                        ctx.uploaders.s3.delete_artifact(&key, true).await?;
                    }
                }
                _ if rtype == "AWS::Serverless::WebFunction" => {}
                _ => {
                    if let (_, Some(key)) = property_s3_location(spec, props) {
                        ctx.uploaders.s3.delete_artifact(&key, true).await?;
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dotted_search_and_set() {
        let mut m = json!({"Command": {"ScriptLocation": "a.py"}})
            .as_object()
            .cloned()
            .unwrap();
        assert_eq!(search(&m, "Command.ScriptLocation"), Some(&json!("a.py")));
        assert_eq!(search(&m, "Command.Missing"), None);
        set_value(&mut m, "Code.ImageUri", json!("x"));
        assert_eq!(m["Code"], json!({"ImageUri": "x"}));
    }

    // tests/unit/lib/samlib/test_resource_metadata_normalizer.py (resource id cases)
    #[test]
    fn resource_ids() {
        let r = |v: Value| v.as_object().cloned().unwrap();
        assert_eq!(
            get_resource_id(&r(json!({"Metadata": {"SamResourceId": "Custom"}})), "L"),
            "Custom"
        );
        assert_eq!(
            get_resource_id(
                &r(json!({"Metadata": {"aws:cdk:path": "Stack/Fn/Resource"}})),
                "L"
            ),
            "Fn"
        );
        assert_eq!(
            get_resource_id(&r(json!({"Metadata": {"aws:cdk:path": "Stack/Fn"}})), "L"),
            "Fn"
        );
        assert_eq!(
            get_resource_id(&r(json!({"Metadata": {"aws:cdk:path": "a/b/c/d"}})), "L"),
            "L"
        );
        assert_eq!(
            get_resource_id(
                &r(
                    json!({"Type": "AWS::CloudFormation::Stack", "Metadata": {"aws:cdk:path": "Root/Child.NestedStack/Child.NestedStackResource"}})
                ),
                "L"
            ),
            "Child"
        );
        assert_eq!(get_resource_id(&r(json!({})), "L"), "L");
    }

    #[test]
    fn normalizer_sets_ids_and_cdk_assets() {
        let mut t = json!({"Resources": {
            "F": {"Type": "AWS::Lambda::Function", "Properties": {"Code": "x"},
                  "Metadata": {"aws:asset:path": "asset.abc", "aws:asset:property": "Code"}},
            "G": {"Type": "AWS::S3::Bucket"}
        }})
        .as_object()
        .cloned()
        .unwrap();
        normalize(&mut t, false, "/nonexistent", &Console::capture([]));
        assert_eq!(
            t["Resources"]["F"]["Properties"]["Code"],
            json!("asset.abc")
        );
        assert_eq!(
            t["Resources"]["F"]["Metadata"]["SamNormalized"],
            json!(true)
        );
        assert_eq!(t["Resources"]["F"]["Metadata"]["SamResourceId"], json!("F"));
        assert_eq!(
            t["Resources"]["G"]["Metadata"],
            json!({"SamResourceId": "G"})
        );
    }

    #[test]
    fn pure_paths() {
        assert_eq!(pure_path(""), ".");
        assert_eq!(pure_path("a//b/./c/"), "a/b/c");
        assert_eq!(pure_path("/x/../y"), "/x/../y");
    }
}
