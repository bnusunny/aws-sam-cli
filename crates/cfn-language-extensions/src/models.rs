//! `samcli/lib/cfn_language_extensions/models.py`.

use std::collections::HashSet;

use indexmap::IndexMap;
use serde_json::{Map, Value};

/// `ResolutionMode`: what an unresolvable reference does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResolutionMode {
    /// Raise `UnresolvableReferenceError`.
    Full,
    /// Keep the reference in the output (what SAM CLI uses).
    #[default]
    Partial,
}

/// `PseudoParameterValues`. `partition` and `url_suffix` are derived from `region` when
/// unset.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PseudoParameterValues {
    pub region: String,
    pub account_id: String,
    pub stack_id: Option<String>,
    pub stack_name: Option<String>,
    pub notification_arns: Option<Vec<String>>,
    pub partition: Option<String>,
    pub url_suffix: Option<String>,
}

impl PseudoParameterValues {
    pub fn new(region: impl Into<String>, account_id: impl Into<String>) -> Self {
        PseudoParameterValues {
            region: region.into(),
            account_id: account_id.into(),
            ..Default::default()
        }
    }

    /// The value `Ref`/`Fn::Sub` see for a pseudo parameter, `None` when it has none.
    /// (`pseudo.partition or derive_partition(region)`: an empty string also derives.)
    pub fn get(&self, name: &str) -> Option<Value> {
        let s = |v: &str| Some(Value::String(v.to_string()));
        match name {
            "AWS::AccountId" => s(&self.account_id),
            "AWS::Region" => s(&self.region),
            "AWS::StackId" => self.stack_id.as_deref().and_then(s),
            "AWS::StackName" => self.stack_name.as_deref().and_then(s),
            "AWS::NotificationARNs" => self
                .notification_arns
                .as_ref()
                .map(|a| Value::Array(a.iter().map(|x| Value::String(x.clone())).collect())),
            "AWS::Partition" => match self.partition.as_deref() {
                Some(p) if !p.is_empty() => s(p),
                _ => s(crate::utils::derive_partition(&self.region)),
            },
            "AWS::URLSuffix" => match self.url_suffix.as_deref() {
                Some(p) if !p.is_empty() => s(p),
                _ => s(crate::utils::derive_url_suffix(&self.region)),
            },
            _ => None,
        }
    }
}

/// `ParsedTemplate`. Sections that are missing, null or empty are empty maps;
/// `resources` stays `None` when missing/null so validation can report it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParsedTemplate {
    pub aws_template_format_version: Option<Value>,
    pub description: Option<Value>,
    pub parameters: Map<String, Value>,
    pub mappings: Map<String, Value>,
    pub conditions: Map<String, Value>,
    pub resources: Option<Value>,
    pub outputs: Map<String, Value>,
    pub transform: Option<Value>,
}

/// `TemplateProcessingContext`: the mutable state the pipeline threads through.
#[derive(Debug, Clone, Default)]
pub struct TemplateProcessingContext {
    pub fragment: Map<String, Value>,
    pub parameter_values: Map<String, Value>,
    pub pseudo_parameters: Option<PseudoParameterValues>,
    pub resolution_mode: ResolutionMode,
    pub parsed_template: Option<ParsedTemplate>,
    pub resolved_conditions: IndexMap<String, bool>,
    pub request_id: String,
    /// `_evaluating_conditions`: circular-reference detection.
    pub evaluating_conditions: HashSet<String>,
}

impl TemplateProcessingContext {
    pub fn new(fragment: Map<String, Value>) -> Self {
        TemplateProcessingContext {
            fragment,
            ..Default::default()
        }
    }

    pub fn with_parameters(mut self, parameter_values: Map<String, Value>) -> Self {
        self.parameter_values = parameter_values;
        self
    }

    pub fn with_pseudo(mut self, pseudo: Option<PseudoParameterValues>) -> Self {
        self.pseudo_parameters = pseudo;
        self
    }

    pub fn with_mode(mut self, mode: ResolutionMode) -> Self {
        self.resolution_mode = mode;
        self
    }

    /// `name in context.parsed_template.parameters`.
    pub fn has_template_parameter(&self, name: &str) -> bool {
        self.parsed_template
            .as_ref()
            .is_some_and(|p| p.parameters.contains_key(name))
    }

    /// The `Default` of template parameter `name`, when it is declared as a mapping with a
    /// `Default` key (`Some(Null)` for `Default: null`).
    pub fn template_parameter_default(&self, name: &str) -> Option<&Value> {
        self.parsed_template
            .as_ref()?
            .parameters
            .get(name)?
            .as_object()?
            .get("Default")
    }
}

/// `PACKAGEABLE_RESOURCE_ARTIFACT_PROPERTIES`: resource type -> artifact property paths
/// (dotted, jmespath-style), derived upstream from `RESOURCES_WITH_LOCAL_PATHS` and
/// `RESOURCES_WITH_IMAGE_COMPONENT` (minus `AWS::ECR::Repository`), in that order.
pub const PACKAGEABLE_RESOURCE_ARTIFACT_PROPERTIES: &[(&str, &[&str])] = &[
    ("AWS::Serverless::GraphQLApi", &["SchemaUri", "CodeUri"]),
    ("AWS::Serverless::Function", &["CodeUri", "ImageUri"]),
    ("AWS::Serverless::WebFunction", &["CodeUri"]),
    ("AWS::Serverless::Api", &["DefinitionUri"]),
    ("AWS::Serverless::HttpApi", &["DefinitionUri"]),
    ("AWS::Serverless::StateMachine", &["DefinitionUri"]),
    ("AWS::AppSync::GraphQLSchema", &["DefinitionS3Location"]),
    (
        "AWS::AppSync::Resolver",
        &[
            "RequestMappingTemplateS3Location",
            "ResponseMappingTemplateS3Location",
            "CodeS3Location",
        ],
    ),
    (
        "AWS::AppSync::FunctionConfiguration",
        &[
            "RequestMappingTemplateS3Location",
            "ResponseMappingTemplateS3Location",
            "CodeS3Location",
        ],
    ),
    ("AWS::Lambda::Function", &["Code", "Code.ImageUri"]),
    ("AWS::ApiGateway::RestApi", &["BodyS3Location"]),
    ("AWS::ApiGatewayV2::Api", &["BodyS3Location"]),
    (
        "AWS::ElasticBeanstalk::ApplicationVersion",
        &["SourceBundle"],
    ),
    ("AWS::CloudFormation::ModuleVersion", &["ModulePackage"]),
    (
        "AWS::CloudFormation::ResourceVersion",
        &["SchemaHandlerPackage"],
    ),
    ("AWS::CloudFormation::Stack", &["TemplateURL"]),
    ("AWS::CloudFormation::StackSet", &["TemplateURL"]),
    ("AWS::Serverless::Application", &["Location"]),
    ("AWS::Lambda::LayerVersion", &["Content"]),
    ("AWS::Serverless::LayerVersion", &["ContentUri"]),
    ("AWS::Serverless::MicrovmImage", &["CodeUri"]),
    (
        "AWS::Lambda::MicrovmImage",
        &["CodeArtifact", "CodeArtifact.Uri"],
    ),
    ("AWS::Glue::Job", &["Command.ScriptLocation"]),
    (
        "AWS::StepFunctions::StateMachine",
        &["DefinitionS3Location"],
    ),
];

/// `PACKAGEABLE_RESOURCE_ARTIFACT_PROPERTIES.get(resource_type)`.
pub fn artifact_properties(resource_type: &str) -> Option<&'static [&'static str]> {
    PACKAGEABLE_RESOURCE_ARTIFACT_PROPERTIES
        .iter()
        .find(|(t, _)| *t == resource_type)
        .map(|(_, p)| *p)
}

/// One enclosing `Fn::ForEach` of a nested loop: `(foreach_key, loop_variable, collection)`.
pub type OuterLoop = (String, String, Vec<String>);

/// `DynamicArtifactProperty`: an artifact property inside a `Fn::ForEach` body whose value
/// uses the loop variable (e.g. `CodeUri: ./services/${Name}`).
#[derive(Debug, Clone, PartialEq)]
pub struct DynamicArtifactProperty {
    pub foreach_key: String,
    pub loop_name: String,
    pub loop_variable: String,
    pub collection: Vec<String>,
    pub resource_key: String,
    pub resource_type: String,
    pub property_name: String,
    pub property_value: Value,
    pub collection_is_parameter_ref: bool,
    pub collection_parameter_name: Option<String>,
    pub outer_loops: Vec<OuterLoop>,
}
