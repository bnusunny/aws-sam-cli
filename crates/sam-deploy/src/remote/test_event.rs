//! Shareable test events in EventBridge Schemas (upstream
//! `samcli/lib/shared_test_events/lambda_shared_test_event.py` over
//! `samcli/lib/schemas/schemas_api_caller.py`): each function's events are the
//! `components.examples` of the schema `_<function name>-schema` in the
//! `lambda-testevent-schemas` registry.

use serde_json::{json, Map, Value};

use sam_template::pyjson::{self, DumpOptions};

use super::invoke::{
    client_error, err, error_code, Out, Remote, RemoteError, ResourceSummary, Result,
    AWS_LAMBDA_FUNCTION,
};

pub const LAMBDA_TEST_EVENT_REGISTRY: &str = "lambda-testevent-schemas";
const MIN_EVENTS: usize = 1;
const MAX_SCHEMA_VERSIONS: usize = 5;
const MAX_EVENT_SIZE: usize = 6_144_000;
const OPEN_API_TYPE: &str = "OpenApi3";
const SCHEMA_PERMISSIONS_ERROR: &str = "
    You don't have the neccesary permissions to create shareable test events.

    Update your role to have the necessary permissions or change your event sharing settings to private.

    Learn more: https://docs.aws.amazon.com/lambda/latest/dg/testing-functions.html#creating-shareable-events
";
const PARSE_ERROR: &str = "Parse error reading the content from Schemas response. This should not be possible, please raise an issue.";

/// `NoPermissionExceptionWrapper` + botocore's `ClientError` text for a Schemas call.
fn schemas_error<E, R>(op: &str, e: &aws_sdk_schemas::error::SdkError<E, R>) -> RemoteError
where
    E: aws_sdk_schemas::error::ProvideErrorMetadata + std::error::Error + 'static,
    R: std::fmt::Debug,
{
    if error_code(e).as_deref() == Some("ForbiddenException") {
        RemoteError(SCHEMA_PERMISSIONS_ERROR.into())
    } else {
        RemoteError(client_error(op, e))
    }
}

fn dumps(v: &Value) -> String {
    pyjson::dumps(v, &DumpOptions::default())
}

fn parse(s: &str) -> Result<Value> {
    serde_json::from_str(s).map_err(|_| RemoteError(PARSE_ERROR.into()))
}

fn validate_schema(schema: &Value) -> Result<()> {
    if schema.get("components").is_none() {
        return err(format!("Schema {} is not valid", dumps(schema)));
    }
    Ok(())
}

/// `LambdaSharedTestEvent`.
pub struct SharedTestEvents<'a> {
    pub remote: &'a Remote,
}

impl SharedTestEvents<'_> {
    async fn registry_exists(&self, registry: &str) -> Result<bool> {
        match self
            .remote
            .schemas
            .describe_registry()
            .registry_name(registry)
            .send()
            .await
        {
            Ok(_) => Ok(true),
            Err(e) if error_code(&e).as_deref() == Some("NotFoundException") => Ok(false),
            Err(e) => Err(schemas_error("DescribeRegistry", &e)),
        }
    }

    async fn create_registry(&self, registry: &str) -> Result<()> {
        match self
            .remote
            .schemas
            .create_registry()
            .registry_name(registry)
            .send()
            .await
        {
            Ok(_) => Ok(()),
            Err(e) if error_code(&e).as_deref() == Some("ConflictException") => Ok(()),
            Err(e) => Err(schemas_error("CreateRegistry", &e)),
        }
    }

    /// `get_schema`: the content, or `""` when the schema does not exist.
    async fn get_schema(&self, registry: &str, schema: &str) -> Result<String> {
        match self
            .remote
            .schemas
            .describe_schema()
            .registry_name(registry)
            .schema_name(schema)
            .send()
            .await
        {
            Ok(r) => Ok(r.content().unwrap_or("None").to_owned()),
            Err(e) if error_code(&e).as_deref() == Some("NotFoundException") => Ok(String::new()),
            Err(e) => Err(schemas_error("DescribeSchema", &e)),
        }
    }

    async fn update_schema(&self, content: &str, registry: &str, schema: &str) -> Result<()> {
        self.remote
            .schemas
            .update_schema()
            .content(content)
            .registry_name(registry)
            .schema_name(schema)
            .r#type(OPEN_API_TYPE.into())
            .send()
            .await
            .map(|_| ())
            .map_err(|e| schemas_error("UpdateSchema", &e))
    }

    async fn create_schema(&self, content: &str, registry: &str, schema: &str) -> Result<()> {
        self.remote
            .schemas
            .create_schema()
            .content(content)
            .registry_name(registry)
            .schema_name(schema)
            .r#type(OPEN_API_TYPE.into())
            .send()
            .await
            .map(|_| ())
            .map_err(|e| schemas_error("CreateSchema", &e))
    }

    async fn delete_schema(&self, registry: &str, schema: &str) -> Result<()> {
        match self
            .remote
            .schemas
            .delete_schema()
            .registry_name(registry)
            .schema_name(schema)
            .send()
            .await
        {
            Ok(_) => Ok(()),
            Err(e) if error_code(&e).as_deref() == Some("NotFoundException") => Ok(()),
            Err(e) => Err(schemas_error("DeleteSchema", &e)),
        }
    }

    async fn discover_schema(&self, event: &str) -> Result<String> {
        self.remote
            .schemas
            .get_discovered_schema()
            .events(event)
            .r#type(OPEN_API_TYPE.into())
            .send()
            .await
            .map(|r| r.content().unwrap_or("None").to_owned())
            .map_err(|e| schemas_error("GetDiscoveredSchema", &e))
    }

    /// `limit_versions`: drops the oldest version once there are `MAX_SCHEMA_VERSIONS`.
    async fn limit_versions(&self, schema: &str, registry: &str) -> Result<()> {
        let mut versions: Vec<String> = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let page = self
                .remote
                .schemas
                .list_schema_versions()
                .registry_name(registry)
                .schema_name(schema)
                .set_next_token(token.clone())
                .send()
                .await
                .map_err(|e| schemas_error("ListSchemaVersions", &e))?;
            versions.extend(
                page.schema_versions()
                    .iter()
                    .filter_map(|v| v.schema_version().map(str::to_owned)),
            );
            token = page.next_token().map(str::to_owned);
            if token.is_none() {
                break;
            }
        }
        versions.sort_by_key(|v| v.parse::<i64>().unwrap_or(0));
        if versions.len() >= MAX_SCHEMA_VERSIONS {
            let oldest = &versions[0];
            match self
                .remote
                .schemas
                .delete_schema_version()
                .registry_name(registry)
                .schema_name(schema)
                .schema_version(oldest)
                .send()
                .await
            {
                Ok(_) => {}
                Err(e) if error_code(&e).as_deref() == Some("NotFoundException") => {}
                Err(e) => return Err(schemas_error("DeleteSchemaVersion", &e)),
            }
        }
        Ok(())
    }

    /// `_get_schema_name`.
    async fn schema_name(&self, f: &ResourceSummary) -> Result<String> {
        if f.resource_type != AWS_LAMBDA_FUNCTION {
            return err(format!(
                "Resource type {} is not supported for remote test events.",
                f.resource_type
            ));
        }
        let mut name = f.physical_id.clone();
        if name.starts_with("arn:") {
            match self
                .remote
                .lambda
                .get_function_configuration()
                .function_name(&name)
                .send()
                .await
            {
                Ok(c) => name = c.function_name().unwrap_or_default().to_owned(),
                Err(e) if error_code(&e).as_deref() == Some("ResourceNotFoundException") => {
                    return err(format!(
                        "Function not found when trying to read events: {name}"
                    ))
                }
                Err(e) => return err(client_error("GetFunctionConfiguration", &e)),
            }
        }
        Ok(format!("_{name}-schema"))
    }

    /// `create_event`.
    pub async fn create_event(
        &self,
        event_name: &str,
        f: &ResourceSummary,
        event_data: &str,
        invocation_type: Option<&str>,
        force: bool,
        log: &mut dyn FnMut(Out),
    ) -> Result<String> {
        let registry = LAMBDA_TEST_EVENT_REGISTRY;
        if !self.registry_exists(registry).await? {
            self.create_registry(registry).await?;
        }
        let schema_name = self.schema_name(f).await?;
        let original = self.get_schema(registry, &schema_name).await?;
        let metadata = json!({"invocationType": invocation_type});
        if !original.is_empty() {
            log(Out::Debug(format!(
                "Schema {schema_name} already exists, adding event {event_name}"
            )));
            self.limit_versions(&schema_name, registry).await?;
            let schema = add_event(&original, event_data, event_name, &metadata, force)?;
            self.update_schema(&schema, registry, &schema_name).await?;
            Ok(schema)
        } else {
            log(Out::Debug(format!(
                "Schema {schema_name} does not already exist, creating new"
            )));
            let discovered = self.discover_schema(event_data).await?;
            let schema = add_event(&discovered, event_data, event_name, &metadata, false)?;
            self.create_schema(&schema, registry, &schema_name).await?;
            Ok(schema)
        }
    }

    /// `delete_event`.
    pub async fn delete_event(&self, event_name: &str, f: &ResourceSummary) -> Result<()> {
        let registry = LAMBDA_TEST_EVENT_REGISTRY;
        if !self.registry_exists(registry).await? {
            return err(format!(
                "{registry} registry not found. There are no saved events."
            ));
        }
        let schema_name = self.schema_name(f).await?;
        let schema = self.get_schema(registry, &schema_name).await?;
        if schema.is_empty() {
            return err(format!("No events found for function {}", f.logical_id));
        }
        let updated = remove_event(&schema, event_name)?;
        if updated.is_empty() {
            self.delete_schema(registry, &schema_name).await
        } else {
            self.limit_versions(&schema_name, registry).await?;
            self.update_schema(&updated, registry, &schema_name).await
        }
    }

    /// `get_event`: `(json, metadata)`.
    pub async fn get_event(
        &self,
        event_name: &str,
        f: &ResourceSummary,
    ) -> Result<(String, Value)> {
        let registry = LAMBDA_TEST_EVENT_REGISTRY;
        if !self.registry_exists(registry).await? {
            return err(format!(
                "{registry} registry not found. There are no saved events."
            ));
        }
        let schema_name = self.schema_name(f).await?;
        let schema = self.get_schema(registry, &schema_name).await?;
        if schema.is_empty() {
            return err(format!("No events found for function {}", f.logical_id));
        }
        let dict = parse(&schema)?;
        validate_schema(&dict)?;
        let event = &dict["components"]["examples"][event_name];
        if event.get("value").is_none() {
            return err(format!("Event {event_name} not found"));
        }
        let metadata = event
            .get("x-metadata")
            .cloned()
            .unwrap_or_else(|| json!({}));
        Ok((dumps(&event["value"]), metadata))
    }

    /// `list_events`: the event names, one per line.
    pub async fn list_events(
        &self,
        f: &ResourceSummary,
        log: &mut dyn FnMut(Out),
    ) -> Result<String> {
        let registry = LAMBDA_TEST_EVENT_REGISTRY;
        if !self.registry_exists(registry).await? {
            log(Out::Info(format!(
                "{registry} registry not found. There are no saved events."
            )));
            return Ok(String::new());
        }
        let schema_name = self.schema_name(f).await?;
        let schema = self.get_schema(registry, &schema_name).await?;
        if schema.is_empty() {
            log(Out::Info(format!(
                "No events found for function {}",
                f.logical_id
            )));
            return Ok(String::new());
        }
        let dict = parse(&schema)?;
        let names: Vec<&str> = dict["components"]["examples"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, _)| k.as_str())
            .collect();
        Ok(names.join("\n"))
    }
}

/// `add_event_to_schema`.
fn add_event(
    schema: &str,
    event: &str,
    event_name: &str,
    metadata: &Value,
    replace_if_exists: bool,
) -> Result<String> {
    if event.len() > MAX_EVENT_SIZE {
        return err("Event is bigger than the accepted Lambda invocation payload size. Learn more at https://docs.aws.amazon.com/lambda/latest/dg/gettingstarted-limits.html#function-configuration-deployment-and-execution");
    }
    let mut dict = parse(schema)?;
    validate_schema(&dict)?;
    let event_value = parse(event)?;
    let components = &mut dict["components"];
    if components.get("examples").is_none() {
        components["examples"] = Value::Object(Map::new());
    }
    let examples = &mut components["examples"];
    if examples.get(event_name).is_some() && !replace_if_exists {
        return err(format!(
            "Event {event_name} already exists. You can replace it with `--force`."
        ));
    }
    let mut entry = json!({"value": event_value});
    if metadata.as_object().is_some_and(|m| !m.is_empty()) {
        entry["x-metadata"] = metadata.clone();
    }
    examples[event_name] = entry;
    Ok(dumps(&dict))
}

/// `remove_event`: the updated schema, or `""` when the last event goes.
fn remove_event(schema: &str, event_name: &str) -> Result<String> {
    let mut dict = parse(schema)?;
    validate_schema(&dict)?;
    let Some(examples) = dict["components"]
        .get_mut("examples")
        .and_then(Value::as_object_mut)
        .filter(|e| e.contains_key(event_name))
    else {
        return err(format!("Event {event_name} not found"));
    };
    if examples.len() <= MIN_EVENTS {
        return Ok(String::new());
    }
    examples.shift_remove(event_name);
    Ok(dumps(&dict))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_and_remove_events_like_upstream() {
        let s = add_event(
            r#"{"components": {"schemas": {}}}"#,
            r#"{"a": 1.5}"#,
            "e1",
            &json!({"invocationType": null}),
            false,
        )
        .unwrap();
        assert_eq!(
            s,
            r#"{"components": {"schemas": {}, "examples": {"e1": {"value": {"a": 1.5}, "x-metadata": {"invocationType": null}}}}}"#
        );
        assert!(add_event(&s, "{}", "e1", &json!({}), false).is_err());
        assert_eq!(remove_event(&s, "e1").unwrap(), "");
        assert_eq!(
            remove_event(&s, "nope").unwrap_err().0,
            "Event nope not found"
        );
    }
}
