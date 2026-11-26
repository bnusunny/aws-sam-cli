//! Local processing of the CloudFormation `AWS::LanguageExtensions` transform: a port of
//! aws-sam-cli 1.174.1 `samcli/lib/cfn_language_extensions/`.
//!
//! * [`process_template`] / [`create_default_pipeline`]: expand `Fn::ForEach`,
//!   `Fn::Length`, `Fn::ToJsonString`, `Fn::FindInMap` with `DefaultValue`, and intrinsic
//!   `DeletionPolicy` / `UpdateReplacePolicy`, resolving the other intrinsics it can.
//! * [`IntrinsicResolver`]: the condition and intrinsic resolvers used for partial
//!   resolution (PARTIAL keeps what needs the cloud: `Fn::GetAtt`, resource `Ref`s, ...).
//! * [`packaging`]: `language_extensions_packaging` (artifact URIs merged back into the
//!   `Fn::ForEach` form, `SAM<Prop><Loop>` mappings); the uploads stay in `sam-deploy`.
//! * [`build`]: the same write-back for `sam build` (built artifact paths into the
//!   `Fn::ForEach` form, `BuildContext._get_template_for_output`).
//! * [`sam_integration`]: what SAM CLI commands call before the SAM transform
//!   ([`expand_language_extensions`]) and the `--language-extensions` /
//!   `SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS` switch.
//!
//! Templates are `serde_json::Map`s as `sam-template` loads them. Error text is
//! upstream's `str(InvalidTemplateException)`.
//!
//! Dependency direction: this crate depends on `sam-template` only; `sam-translator`,
//! `sam-deploy` and `sam-cli` call into it, never the reverse.

pub mod api;
pub mod build;
pub mod error;
pub mod models;
pub mod packaging;
pub mod pipeline;
pub mod processors;
pub mod pyval;
pub mod resolvers;
pub mod sam_integration;
pub mod serialization;
pub mod utils;

pub use api::{
    create_default_intrinsic_resolver, create_default_pipeline, load_template, process_template,
};
pub use error::{messages, Error, Result};
pub use models::{
    DynamicArtifactProperty, ParsedTemplate, PseudoParameterValues, ResolutionMode,
    TemplateProcessingContext, PACKAGEABLE_RESOURCE_ARTIFACT_PROPERTIES,
};
pub use pipeline::{ProcessingPipeline, TemplateProcessor};
pub use resolvers::{
    IntrinsicResolver, ResolverKind, RESOLVABLE_INTRINSICS, UNRESOLVABLE_INTRINSICS,
};
pub use sam_integration::{
    check_using_language_extension, expand_language_extensions,
    resolve_language_extensions_enabled, LanguageExtensionResult,
    AWS_LANGUAGE_EXTENSIONS_TRANSFORM, ENABLE_ENV_VAR,
};
pub use serialization::serialize_to_json;
