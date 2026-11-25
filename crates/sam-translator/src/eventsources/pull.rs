//! Pull (event source mapping) event sources (upstream `model/eventsources/pull.py`):
//! Kinesis, DynamoDB, SQS, MSK, MQ, SelfManagedKafka, DocumentDB.

use sam_template::intrinsics::is_intrinsic;
use serde_json::{json, Map, Value};

use crate::error::{Cause, TResult};
use crate::eventsources::{EventCtx, EventKind};
use crate::model::{
    expect, pass, prop, prop_strict, At, CfnResource, Expected, Parsed, PropSpec, V,
};
use crate::policies::docs;
use crate::translator::Ctx;
use crate::util::truthy;

/// `PassThroughProperty(True)`.
const fn pass_req(name: &'static str) -> PropSpec {
    PropSpec {
        required: true,
        ..pass(name)
    }
}

/// `PullEventSource.property_types` (with `StartingPosition` overridden in place, as
/// `{**base, "StartingPosition": PassThroughProperty(True)}` keeps the key position),
/// followed by the subclass's own properties.
macro_rules! pull_props {
    ($starting_position:expr; $($extra:expr),* $(,)?) => {
        &[
            prop("BatchSize", false, V::Int),
            $starting_position,
            pass("StartingPositionTimestamp"),
            prop("Enabled", false, V::Bool),
            prop("MaximumBatchingWindowInSeconds", false, V::Int),
            prop("MaximumRetryAttempts", false, V::Int),
            prop("BisectBatchOnFunctionError", false, V::Bool),
            prop("MaximumRecordAgeInSeconds", false, V::Int),
            prop("DestinationConfig", false, V::Dict),
            prop("ParallelizationFactor", false, V::Int),
            prop("Topics", false, V::List),
            prop("Queues", false, V::List),
            prop("SourceAccessConfigurations", false, V::List),
            prop("SecretsManagerKmsKeyId", false, V::Str),
            prop("TumblingWindowInSeconds", false, V::Int),
            prop("FunctionResponseTypes", false, V::List),
            prop("KafkaBootstrapServers", false, V::List),
            prop("FilterCriteria", false, V::Dict),
            pass("KmsKeyArn"),
            prop("ConsumerGroupId", false, V::Str),
            prop("ScalingConfig", false, V::Dict),
            prop("ProvisionedPollerConfig", false, V::Dict),
            prop("SchemaRegistryConfig", false, V::Dict),
            prop("MetricsConfig", false, V::Dict),
            prop("LoggingConfig", false, V::Dict),
            prop("ConsumptionMode", false, V::Str),
            $($extra),*
        ]
    };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Kinesis,
    DynamoDB,
    Sqs,
    Msk,
    Mq,
    SelfManagedKafka,
    DocumentDB,
}

impl Kind {
    fn of(p: &Parsed) -> Kind {
        match p.resource_type.as_str() {
            "Kinesis" => Kind::Kinesis,
            "DynamoDB" => Kind::DynamoDB,
            "SQS" => Kind::Sqs,
            "MSK" => Kind::Msk,
            "MQ" => Kind::Mq,
            "SelfManagedKafka" => Kind::SelfManagedKafka,
            _ => Kind::DocumentDB,
        }
    }
}

pub static KINESIS: EventKind = EventKind {
    event_type: "Kinesis",
    properties: pull_props!(pass_req("StartingPosition"); pass_req("Stream")),
    link: None,
    translate,
};
pub static DYNAMODB: EventKind = EventKind {
    event_type: "DynamoDB",
    properties: pull_props!(pass_req("StartingPosition"); pass_req("Stream")),
    link: None,
    translate,
};
pub static SQS: EventKind = EventKind {
    event_type: "SQS",
    properties: pull_props!(pass("StartingPosition"); pass_req("Queue")),
    link: None,
    translate,
};
pub static MSK: EventKind = EventKind {
    event_type: "MSK",
    properties: pull_props!(pass_req("StartingPosition"); pass_req("Stream")),
    link: None,
    translate,
};
pub static MQ: EventKind = EventKind {
    event_type: "MQ",
    properties: pull_props!(
        pass("StartingPosition");
        pass_req("Broker"),
        prop_strict("DynamicPolicyName", false, V::Bool),
    ),
    link: None,
    translate,
};
pub static SELF_MANAGED_KAFKA: EventKind = EventKind {
    event_type: "SelfManagedKafka",
    properties: pull_props!(pass("StartingPosition");),
    link: None,
    translate,
};
pub static DOCUMENTDB: EventKind = EventKind {
    event_type: "DocumentDB",
    properties: pull_props!(
        pass("StartingPosition");
        pass_req("Cluster"),
        pass_req("DatabaseName"),
        pass("CollectionName"),
        pass("FullDocument"),
    ),
    link: None,
    translate,
};

const RESOURCE_TYPES_WITH_EVENT_FILTERING: &[&str] = &[
    "DocumentDB",
    "DynamoDB",
    "Kinesis",
    "MQ",
    "MSK",
    "SelfManagedKafka",
    "SQS",
];
const ARN_SEGMENTS_COUNT: usize = 6;
const REGISTRY_SEGMENT_POS_IN_ARN: usize = 5;

/// `InvalidEventException(id, msg)`.
fn invalid<T>(id: &str, msg: &str) -> TResult<T> {
    Err(Cause::invalid_event(Some(id), msg).into())
}

/// `esm.<key>` as a map, set to `{}` first when unset or falsy (`if not esm.X: esm.X = {}`).
fn config_map<'a>(esm: &'a mut CfnResource, key: &str) -> &'a mut Map<String, Value> {
    let slot = esm.properties.entry(key.to_owned()).or_insert(Value::Null);
    if !truthy(slot) || !slot.is_object() {
        *slot = Value::Object(Map::new());
    }
    slot.as_object_mut().expect("set to a map above")
}

/// `PullEventSource.to_cloudformation`.
fn translate(
    p: &mut Parsed,
    ectx: &mut EventCtx<'_>,
    ctx: &mut Ctx<'_>,
) -> TResult<Vec<CfnResource>> {
    let kind = Kind::of(p);
    let function = ectx.function;
    let mut esm = CfnResource::with_attributes(
        &p.logical_id,
        "AWS::Lambda::EventSourceMapping",
        &function.passthrough_attributes(),
    );
    esm.set("FunctionName", function.name_or_arn());
    esm.set("EventSourceArn", event_source_arn(p, kind));
    for name in [
        "StartingPosition",
        "StartingPositionTimestamp",
        "BatchSize",
        "Enabled",
        "MaximumBatchingWindowInSeconds",
        "MaximumRetryAttempts",
        "BisectBatchOnFunctionError",
        "MaximumRecordAgeInSeconds",
        "ParallelizationFactor",
        "Topics",
        "Queues",
        "SourceAccessConfigurations",
        "TumblingWindowInSeconds",
        "FunctionResponseTypes",
        "FilterCriteria",
        "KmsKeyArn",
        "ScalingConfig",
        "ProvisionedPollerConfig",
        "MetricsConfig",
        "LoggingConfig",
    ] {
        esm.set(name, p.get(name).cloned());
    }

    validate_filter_criteria(p)?;

    if p.truthy("KafkaBootstrapServers") {
        esm.set(
            "SelfManagedEventSource",
            json!({"Endpoints": {"KafkaBootstrapServers": p.get("KafkaBootstrapServers")}}),
        );
    }

    if p.truthy("ConsumerGroupId") {
        let structure = json!({"ConsumerGroupId": p.get("ConsumerGroupId")});
        match kind {
            Kind::Msk => {
                esm.set("AmazonManagedKafkaEventSourceConfig", structure);
            }
            Kind::SelfManagedKafka => {
                esm.set("SelfManagedKafkaEventSourceConfig", structure);
            }
            _ => {
                return invalid(
                    &p.logical_id,
                    &format!(
                        "Property ConsumerGroupId not defined for resource of type {}.",
                        p.resource_type
                    ),
                )
            }
        }
    }

    if p.truthy("SchemaRegistryConfig") {
        let key = match kind {
            Kind::Msk => Some("AmazonManagedKafkaEventSourceConfig"),
            Kind::SelfManagedKafka => Some("SelfManagedKafkaEventSourceConfig"),
            _ => None,
        };
        if let Some(key) = key {
            let src = p.get("SchemaRegistryConfig").cloned().unwrap();
            config_map(&mut esm, key).insert("SchemaRegistryConfig".into(), src);
        }
    }

    if p.truthy("ConsumptionMode") {
        if kind != Kind::SelfManagedKafka {
            return invalid(
                &p.logical_id,
                &format!(
                    "Property ConsumptionMode not defined for resource of type {}.",
                    p.resource_type
                ),
            );
        }
        let mode = p.get("ConsumptionMode").cloned().unwrap();
        config_map(&mut esm, "SelfManagedKafkaEventSourceConfig")
            .insert("ConsumptionMode".into(), mode);
    }

    let mut destination_config_policy: Option<Value> = None;
    if p.truthy("DestinationConfig") {
        let logical_id = p.logical_id.clone();
        let dc = p.get_mut("DestinationConfig").unwrap();
        expect(
            dc.get("OnFailure"),
            At::Event(&logical_id),
            "DestinationConfig.OnFailure",
            Expected::Map,
            None,
        )?;
        let on_failure = dc
            .get_mut("OnFailure")
            .and_then(Value::as_object_mut)
            .unwrap();
        if let Some(dt) = on_failure.get("Type").cloned().filter(truthy) {
            // `del on_failure["Type"]`: the generated DestinationConfig omits it.
            on_failure.remove("Type");
            let dt = dt.as_str().unwrap_or("");
            if !["SQS", "SNS", "S3", "Kafka"].contains(&dt) {
                return invalid(
                    &logical_id,
                    "The only valid values for 'Type' are 'SQS', 'SNS', 'S3', and 'Kafka'",
                );
            }
            let dest = on_failure
                .get("Destination")
                .cloned()
                .unwrap_or(Value::Null);
            destination_config_policy = match dt {
                "SQS" => Some(docs::sqs_send_message(&dest, &logical_id)),
                "SNS" => Some(docs::sns_publish(&dest, &logical_id)),
                "S3" => Some(docs::s3_send_event_payload(&dest, &logical_id)),
                _ => None,
            };
        }
        esm.set("DestinationConfig", p.get("DestinationConfig").cloned());
    }

    // add_extra_eventsourcemapping_fields
    if kind == Kind::DocumentDB {
        let mut cfg = Map::new();
        cfg.insert(
            "DatabaseName".into(),
            p.get("DatabaseName").cloned().unwrap_or(Value::Null),
        );
        for name in ["CollectionName", "FullDocument"] {
            if p.truthy(name) {
                cfg.insert(name.into(), p.get(name).cloned().unwrap());
            }
        }
        esm.set("DocumentDBEventSourceConfig", Value::Object(cfg));
    }

    link_policy(p, kind, ectx.role, ctx, destination_config_policy)?;
    Ok(vec![esm])
}

/// `get_event_source_arn`.
fn event_source_arn(p: &Parsed, kind: Kind) -> Option<Value> {
    let name = match kind {
        Kind::Kinesis | Kind::DynamoDB | Kind::Msk => "Stream",
        Kind::Sqs => "Queue",
        Kind::Mq => "Broker",
        Kind::DocumentDB => "Cluster",
        Kind::SelfManagedKafka => return None,
    };
    p.get(name).cloned()
}

/// `get_policy_arn` (`ArnGenerator.generate_aws_managed_policy_arn`).
fn policy_arn(kind: Kind, ctx: &Ctx<'_>) -> Option<Value> {
    let name = match kind {
        Kind::Kinesis => "service-role/AWSLambdaKinesisExecutionRole",
        Kind::DynamoDB => "service-role/AWSLambdaDynamoDBExecutionRole",
        Kind::Sqs => "service-role/AWSLambdaSQSQueueExecutionRole",
        Kind::Msk => "service-role/AWSLambdaMSKExecutionRole",
        _ => return None,
    };
    Some(Value::from(format!(
        "arn:{}:iam::aws:policy/{name}",
        ctx.partition
    )))
}

/// `role.Policies`, set to `[]` when `None`.
fn role_policies(role: &mut CfnResource) -> &mut Vec<Value> {
    let slot = role
        .properties
        .entry("Policies".to_owned())
        .or_insert(Value::Null);
    if !slot.is_array() {
        *slot = Value::Array(vec![]);
    }
    slot.as_array_mut().expect("set to a list above")
}

/// `PullEventSource._link_policy`.
fn link_policy(
    p: &Parsed,
    kind: Kind,
    role: &mut CfnResource,
    ctx: &mut Ctx<'_>,
    destination_config_policy: Option<Value>,
) -> TResult<()> {
    let arn = policy_arn(kind, ctx);
    let statements = policy_statements(p, kind, ctx)?;
    if let Some(arn) = arn {
        let arns = role
            .properties
            .entry("ManagedPolicyArns".to_owned())
            .or_insert_with(|| Value::Array(vec![]));
        if let Value::Array(a) = arns {
            if !a.contains(&arn) {
                a.push(arn);
            }
        }
    }
    if let Some(statements) = statements {
        let policies = role_policies(role);
        for policy in statements {
            let doc = policy.get("PolicyDocument");
            let same_doc = policies
                .iter()
                .any(|d| d.get("PolicyDocument").is_some_and(|x| Some(x) == doc));
            if !policies.contains(&policy) && !same_doc {
                policies.push(policy);
            }
        }
    }
    if let Some(dcp) = destination_config_policy.filter(truthy) {
        let unset = role.get("Policies").is_none_or(Value::is_null);
        let policies = role_policies(role);
        if unset {
            policies.push(dcp);
        } else if !policies.is_empty() && !policies.contains(&dcp) {
            let doc = dcp.get("PolicyDocument").cloned().unwrap_or(Value::Null);
            let empty = Value::Object(Map::new());
            let same_doc = policies
                .iter()
                .any(|d| d.get("PolicyDocument").unwrap_or(&empty) == &doc);
            if !same_doc {
                policies.push(dcp);
            }
        }
    }
    Ok(())
}

/// `get_policy_statements`.
fn policy_statements(p: &Parsed, kind: Kind, ctx: &mut Ctx<'_>) -> TResult<Option<Vec<Value>>> {
    match kind {
        Kind::Kinesis | Kind::DynamoDB | Kind::Sqs => Ok(None),
        Kind::Msk => {
            let mut statements = Vec::new();
            if p.truthy("SchemaRegistryConfig") {
                if let Some(s) = schema_registry_permissions(p, ctx)? {
                    statements.extend(s);
                }
            }
            if let Some(Value::Array(confs)) = p.get("SourceAccessConfigurations") {
                for conf in confs {
                    if conf.is_object()
                        && conf.get("Type").and_then(Value::as_str)
                            == Some("CLIENT_CERTIFICATE_TLS_AUTH")
                        && conf.get("URI").is_some_and(truthy)
                    {
                        statements.push(secret_statement(&conf["URI"]));
                    }
                }
            }
            if statements.is_empty() {
                return Ok(None);
            }
            Ok(Some(vec![json!({
                "PolicyName": "MSKExecutionRolePolicy",
                "PolicyDocument": {"Statement": statements}
            })]))
        }
        Kind::Mq => {
            let uri = validate_source_access_configurations(
                p,
                &["BASIC_AUTH", "VIRTUAL_HOST"],
                "BASIC_AUTH",
            )?;
            let name = if p.truthy("DynamicPolicyName") {
                format!("{}AMQPolicy", p.logical_id)
            } else {
                "SamAutoGeneratedAMQPolicy".to_owned()
            };
            let mut statements = vec![
                secret_statement(&uri),
                json!({"Action": ["mq:DescribeBroker"], "Effect": "Allow", "Resource": p.get("Broker")}),
            ];
            if p.truthy("SecretsManagerKmsKeyId") {
                let key = validate_secrets_manager_kms_key_id(p)?;
                statements.push(json!({"Action": "kms:Decrypt", "Effect": "Allow",
                    "Resource": {"Fn::Sub": kms_key_arn(&key)}}));
            }
            Ok(Some(vec![json!({
                "PolicyName": name,
                "PolicyDocument": {"Statement": statements}
            })]))
        }
        Kind::SelfManagedKafka => smk_policy_statements(p, ctx),
        Kind::DocumentDB => {
            let uri = validate_source_access_configurations(p, &["BASIC_AUTH"], "BASIC_AUTH")?;
            let mut statements = vec![
                secret_statement(&uri),
                json!({"Action": ["rds:DescribeDBClusterParameters"], "Effect": "Allow",
                    "Resource": {"Fn::Sub": "arn:${AWS::Partition}:rds:${AWS::Region}:${AWS::AccountId}:cluster-pg:*"}}),
                json!({"Action": ["rds:DescribeDBSubnetGroups"], "Effect": "Allow",
                    "Resource": {"Fn::Sub": "arn:${AWS::Partition}:rds:${AWS::Region}:${AWS::AccountId}:subgrp:*"}}),
                json!({"Action": ["rds:DescribeDBClusters"], "Effect": "Allow", "Resource": p.get("Cluster")}),
                vpc_permission(),
            ];
            if p.truthy("SecretsManagerKmsKeyId") {
                let key = validate_secrets_manager_kms_key_id(p)?;
                statements.push(kms_decrypt_policy(&key));
            }
            Ok(Some(vec![json!({
                "PolicyName": "SamAutoGeneratedDocumentDBPolicy",
                "PolicyDocument": {"Statement": statements}
            })]))
        }
    }
}

fn secret_statement(uri: &Value) -> Value {
    json!({"Action": ["secretsmanager:GetSecretValue"], "Effect": "Allow", "Resource": uri})
}

fn vpc_permission() -> Value {
    json!({"Action": [
        "ec2:CreateNetworkInterface",
        "ec2:DescribeNetworkInterfaces",
        "ec2:DeleteNetworkInterface",
        "ec2:DescribeVpcs",
        "ec2:DescribeSubnets",
        "ec2:DescribeSecurityGroups"
    ], "Effect": "Allow", "Resource": "*"})
}

fn kms_key_arn(key: &str) -> String {
    format!("arn:${{AWS::Partition}}:kms:${{AWS::Region}}:${{AWS::AccountId}}:key/{key}")
}

/// `_get_kms_decrypt_policy`.
fn kms_decrypt_policy(key: &str) -> Value {
    json!({"Action": ["kms:Decrypt"], "Effect": "Allow", "Resource": {"Fn::Sub": kms_key_arn(key)}})
}

/// `_validate_filter_criteria`.
fn validate_filter_criteria(p: &Parsed) -> TResult<()> {
    let Some(fc) = p.get("FilterCriteria").filter(|v| truthy(v)) else {
        return Ok(());
    };
    if is_intrinsic(fc) {
        return Ok(());
    }
    if !RESOURCE_TYPES_WITH_EVENT_FILTERING.contains(&p.resource_type.as_str()) {
        return invalid(
            p.event_id(),
            &format!(
                "FilterCriteria is only available for {} events.",
                RESOURCE_TYPES_WITH_EVENT_FILTERING.join(", ")
            ),
        );
    }
    let ok = fc
        .as_object()
        .is_some_and(|m| m.is_empty() || (m.len() == 1 && m.contains_key("Filters")));
    if !ok {
        return invalid(p.event_id(), "FilterCriteria field has a wrong format");
    }
    Ok(())
}

/// `validate_secrets_manager_kms_key_id`, returning the key id.
fn validate_secrets_manager_kms_key_id(p: &Parsed) -> TResult<String> {
    let v = expect(
        p.get("SecretsManagerKmsKeyId"),
        At::Event(p.event_id()),
        "SecretsManagerKmsKeyId",
        Expected::String,
        None,
    )?;
    Ok(v.as_str().unwrap_or_default().to_owned())
}

/// `_validate_source_access_configurations`.
fn validate_source_access_configurations(
    p: &Parsed,
    supported_types: &[&str],
    required_type: &str,
) -> TResult<Value> {
    let id = p.event_id();
    let Some(sac) = p.get("SourceAccessConfigurations").filter(|v| truthy(v)) else {
        return invalid(
            id,
            &format!(
                "No SourceAccessConfigurations for Amazon {} event provided.",
                p.resource_type
            ),
        );
    };
    let Value::Array(confs) = sac else {
        return invalid(
            id,
            "Provided SourceAccessConfigurations cannot be parsed into a list.",
        );
    };
    let mut required_type_uri: Option<Value> = None;
    for (index, conf) in confs.iter().enumerate() {
        expect(
            Some(conf),
            At::Event(id),
            &format!("SourceAccessConfigurations[{index}]"),
            Expected::Map,
            None,
        )?;
        let event_type = expect(
            conf.get("Type"),
            At::Event(id),
            &format!("SourceAccessConfigurations[{index}].Type"),
            Expected::String,
            None,
        )?
        .as_str()
        .unwrap_or_default();
        if !supported_types.contains(&event_type) {
            return invalid(
                id,
                &format!(
                    "Invalid property Type specified in SourceAccessConfigurations. The supported values are: {}.",
                    crate::pyrepr::repr_list(supported_types)
                ),
            );
        }
        if event_type == required_type {
            if required_type_uri.as_ref().is_some_and(truthy) {
                return invalid(
                    id,
                    &format!(
                        "Multiple {required_type} properties specified in SourceAccessConfigurations."
                    ),
                );
            }
            required_type_uri = conf.get("URI").cloned();
            if !required_type_uri.as_ref().is_some_and(truthy) {
                return invalid(
                    id,
                    &format!(
                        "No {required_type} URI property specified in SourceAccessConfigurations."
                    ),
                );
            }
        }
    }
    match required_type_uri.filter(truthy) {
        Some(u) => Ok(u),
        None => invalid(
            id,
            &format!("No {required_type} property specified in SourceAccessConfigurations."),
        ),
    }
}

/// `validate_schema_registry_config`.
fn validate_schema_registry_config(p: &Parsed) -> TResult<()> {
    let id = p.event_id();
    let Some(cfg) = p.get("SchemaRegistryConfig").filter(|v| truthy(v)) else {
        return Ok(());
    };
    expect(
        Some(cfg),
        At::Event(id),
        "SchemaRegistryConfig",
        Expected::Map,
        None,
    )?;
    let cfg = cfg.as_object().expect("checked to be a map");
    for field in [
        "SchemaRegistryURI",
        "EventRecordFormat",
        "SchemaValidationConfigs",
    ] {
        if !cfg.contains_key(field) {
            return invalid(
                id,
                &format!("Missing required field {field} in SchemaRegistryConfig"),
            );
        }
    }
    let fmt = cfg.get("EventRecordFormat").and_then(Value::as_str);
    if !matches!(fmt, Some("JSON" | "SOURCE")) {
        return invalid(
            id,
            "EventRecordFormat in SchemaRegistryConfig must be either 'JSON' or 'SOURCE'",
        );
    }
    if !cfg
        .get("SchemaValidationConfigs")
        .is_some_and(Value::is_array)
    {
        return invalid(id, "SchemaValidationConfigs must be a list");
    }
    if let Some(access) = cfg.get("AccessConfigs").filter(|v| truthy(v)) {
        let Value::Array(access) = access else {
            return invalid(id, "AccessConfigs in SchemaRegistryConfig must be a list");
        };
        for c in access {
            let ok = c
                .as_object()
                .is_some_and(|m| m.contains_key("Type") && m.contains_key("URI"));
            if !ok {
                return invalid(
                    id,
                    "Each AccessConfig must be a dict with 'Type' and 'URI' fields",
                );
            }
        }
    }
    Ok(())
}

/// `get_schema_registry_permissions`.
fn schema_registry_permissions(p: &Parsed, ctx: &mut Ctx<'_>) -> TResult<Option<Vec<Value>>> {
    let Some(cfg) = p.get("SchemaRegistryConfig").filter(|v| truthy(v)) else {
        return Ok(None);
    };
    validate_schema_registry_config(p)?;
    let mut statements = Vec::new();
    if let Some(Value::Array(access)) = cfg.get("AccessConfigs") {
        for c in access {
            if let Some(uri) = c.as_object().and_then(|m| m.get("URI")) {
                statements.push(secret_statement(uri));
            }
        }
    }
    let registry_uri = cfg.get("SchemaRegistryURI").cloned().unwrap_or(Value::Null);
    // `str(registry_arn)` only yields a registry name for strings starting with "arn".
    let registry_arn: Option<String> = match &registry_uri {
        Value::String(s) => Some(s.clone()),
        Value::Object(_) => match ctx.intrinsics.resolved(&registry_uri)? {
            Value::String(s) => Some(s),
            Value::Object(m) => m.get("Fn::Sub").and_then(Value::as_str).map(str::to_owned),
            _ => None,
        },
        _ => None,
    };
    if let Some(name) = registry_arn.as_deref().and_then(registry_name) {
        statements.push(
            json!({"Action": ["glue:GetRegistry"], "Effect": "Allow", "Resource": registry_uri}),
        );
        statements.push(json!({"Action": ["glue:GetSchemaVersion"], "Effect": "Allow",
            "Resource": [{"Fn::Sub": format!("arn:${{AWS::Partition}}:glue:${{AWS::Region}}:${{AWS::AccountId}}:schema/{name}/*")}]}));
    }
    Ok(Some(statements))
}

/// `get_registry_name`.
fn registry_name(uri: &str) -> Option<String> {
    if !uri.starts_with("arn") {
        return None;
    }
    let parts: Vec<&str> = uri.split(':').collect();
    if parts.len() >= ARN_SEGMENTS_COUNT {
        if let Some(rest) = parts[REGISTRY_SEGMENT_POS_IN_ARN].strip_prefix("registry/") {
            return Some(rest.to_owned());
        }
    }
    None
}

const AUTH_MECHANISM: &[&str] = &[
    "SASL_SCRAM_256_AUTH",
    "SASL_SCRAM_512_AUTH",
    "BASIC_AUTH",
    "CLIENT_CERTIFICATE_TLS_AUTH",
    "OAUTHBEARER_AUTH",
    "IAM_AUTH",
    "IAM_OAUTHBEARER_AUTH",
];
const NON_URI_TYPES: &[&str] = &["IAM_AUTH", "IAM_OAUTHBEARER_AUTH"];
const OAUTH_METADATA_TYPES: &[&str] = &[
    "OAUTHBEARER_SCOPE",
    "OAUTHBEARER_AUDIENCE",
    "OAUTHBEARER_LOGICAL_CLUSTER",
    "OAUTHBEARER_IDENTITY_POOL",
];

/// `SelfManagedKafka.get_policy_statements` + `generate_policy_document`.
fn smk_policy_statements(p: &Parsed, ctx: &mut Ctx<'_>) -> TResult<Option<Vec<Value>>> {
    let id = p.event_id();
    if !p.truthy("KafkaBootstrapServers") {
        return invalid(
            id,
            "No KafkaBootstrapServers provided for self managed kafka as an event source",
        );
    }
    if !p.truthy("Topics") {
        return invalid(
            id,
            "No Topics provided for self managed kafka as an event source",
        );
    }
    let topics_len = match p.get("Topics") {
        Some(Value::Array(a)) => a.len(),
        Some(Value::Object(m)) => m.len(),
        Some(Value::String(s)) => s.chars().count(),
        _ => 0,
    };
    if topics_len != 1 {
        return invalid(
            id,
            "Topics for self managed kafka only supports single configuration entry.",
        );
    }
    let Some(sac) = p.get("SourceAccessConfigurations").filter(|v| truthy(v)) else {
        return invalid(
            id,
            "No SourceAccessConfigurations for self managed kafka event provided.",
        );
    };
    let mut statements = Vec::new();
    let (uri, uri2, has_vpc) = smk_secret_key(id, sac)?;
    if let Some(u) = uri.filter(truthy) {
        statements.push(secret_statement(&u));
    }
    if let Some(u) = uri2.filter(truthy) {
        statements.push(secret_statement(&u));
    }
    if has_vpc {
        statements.push(vpc_permission());
    }
    if p.truthy("SecretsManagerKmsKeyId") {
        let key = validate_secrets_manager_kms_key_id(p)?;
        statements.push(kms_decrypt_policy(&key));
    }
    if p.truthy("SchemaRegistryConfig") {
        if let Some(s) = schema_registry_permissions(p, ctx)? {
            statements.extend(s);
        }
    }
    if statements.is_empty() {
        return Ok(None);
    }
    Ok(Some(vec![json!({
        "PolicyDocument": {"Statement": statements, "Version": "2012-10-17"},
        "PolicyName": "SelfManagedKafkaExecutionRolePolicy"
    })]))
}

/// `SelfManagedKafka.get_secret_key`.
fn smk_secret_key(id: &str, sac: &Value) -> TResult<(Option<Value>, Option<Value>, bool)> {
    let Value::Array(confs) = sac else {
        return invalid(
            id,
            "SourceAccessConfigurations for self managed kafka event should be a list.",
        );
    };
    let (mut uri, mut uri2) = (None, None);
    let (mut has_subnet, mut has_sg, mut has_auth) = (false, false, false);
    for config in confs {
        // Not `is_sam_event`: reported as a resource property type error.
        expect(
            Some(config),
            At::Resource(id),
            "SourceAccessConfigurations",
            Expected::Map,
            None,
        )?;
        let u = config.get("URI");
        match config.get("Type").and_then(Value::as_str) {
            Some("VPC_SUBNET") => {
                validate_uri(id, u, "VPC_SUBNET")?;
                has_subnet = true;
            }
            Some("VPC_SECURITY_GROUP") => {
                validate_uri(id, u, "VPC_SECURITY_GROUP")?;
                has_sg = true;
            }
            Some(t) if AUTH_MECHANISM.contains(&t) => {
                if has_auth {
                    return invalid(
                        id,
                        "Multiple auth mechanism properties specified in SourceAccessConfigurations for self managed kafka event.",
                    );
                }
                has_auth = true;
                if !NON_URI_TYPES.contains(&t) {
                    validate_uri(id, u, "auth mechanism")?;
                    uri = u.cloned();
                }
            }
            Some("SERVER_ROOT_CA_CERTIFICATE") => {
                validate_uri(id, u, "SERVER_ROOT_CA_CERTIFICATE")?;
                uri2 = u.cloned();
            }
            Some(t) if OAUTH_METADATA_TYPES.contains(&t) => {
                validate_uri(id, u, t)?;
            }
            _ => return invalid(
                id,
                "Invalid SourceAccessConfigurations Type provided for self managed kafka event.",
            ),
        }
    }
    if has_subnet != has_sg {
        return invalid(
            id,
            "VPC_SUBNET and VPC_SECURITY_GROUP in SourceAccessConfigurations for SelfManagedKafka must be both provided.",
        );
    }
    Ok((uri, uri2, has_subnet && has_sg))
}

/// `SelfManagedKafka.validate_uri`.
fn validate_uri(id: &str, uri: Option<&Value>, msg: &str) -> TResult<()> {
    let Some(uri) = uri.filter(|v| truthy(v)) else {
        return invalid(
            id,
            &format!(
                "No {msg} URI property specified in SourceAccessConfigurations for self managed kafka event."
            ),
        );
    };
    if !uri.is_string() && !is_intrinsic(uri) {
        return invalid(
            id,
            &format!(
                "Wrong Type for {msg} URI property specified in SourceAccessConfigurations for self managed kafka event."
            ),
        );
    }
    Ok(())
}
