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

/// `json.dumps(v)`, with the integers [`loads_exact`] kept as text written back exactly.
pub fn dumps(v: &Value) -> String {
    let text = pyjson::dumps(v, &DumpOptions::default());
    if !text.contains(BIG_INT_ESCAPED) {
        return text;
    }
    let re = regex::Regex::new(&format!(
        r#""{}(-?[0-9]+)""#,
        regex::escape(BIG_INT_ESCAPED)
    ))
    .expect("static regex");
    re.replace_all(&text, "$1").into_owned()
}

/// `json.loads(s)`. Python's `int` has no size limit, while `serde_json` reads an integer
/// beyond 64 bits as a float, so such integers are carried through as tagged strings
/// (see [`protect_big_ints`]) and [`dumps`] writes their digits back: re-saving a schema
/// never rewrites another saved event's numbers.
fn parse(s: &str) -> Result<Value> {
    loads_exact(s).map_err(|_| RemoteError(PARSE_ERROR.into()))
}

/// `json.loads(s)` keeping integers beyond 64 bits for [`dumps`].
pub fn loads_exact(s: &str) -> serde_json::Result<Value> {
    serde_json::from_str(&protect_big_ints(s))
}

/// The tag of an integer too big for 64 bits (a noncharacter, then a marker).
const BIG_INT_TAG: &str = "\u{10FFFF}sam-rs-bigint:";
/// [`BIG_INT_TAG`] as `json.dumps` (ensure_ascii) writes it.
const BIG_INT_ESCAPED: &str = "\\udbff\\udfffsam-rs-bigint:";

/// JSON text with every integer literal that fits neither `i64` nor `u64` replaced by the
/// string `BIG_INT_TAG + digits`. Text inside strings is left alone; invalid JSON is
/// returned for `serde_json` to refuse.
fn protect_big_ints(s: &str) -> std::borrow::Cow<'_, str> {
    let b = s.as_bytes();
    let mut out: Option<String> = None;
    let mut last = 0;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                i += 1;
                while i < b.len() && matches!(b[i], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
                {
                    i += 1;
                }
                let tok = &s[start..i];
                let integer = tok.bytes().skip(1).all(|c| c.is_ascii_digit())
                    && tok.bytes().any(|c| c.is_ascii_digit());
                if integer && tok.parse::<i64>().is_err() && tok.parse::<u64>().is_err() {
                    let o = out.get_or_insert_with(String::new);
                    o.push_str(&s[last..start]);
                    o.push('"');
                    o.push_str(BIG_INT_TAG);
                    o.push_str(tok);
                    o.push('"');
                    last = i;
                }
            }
            _ => i += 1,
        }
    }
    match out {
        None => std::borrow::Cow::Borrowed(s),
        Some(mut o) => {
            o.push_str(&s[last..]);
            std::borrow::Cow::Owned(o)
        }
    }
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
        // `list_schema_versions` sorts by `int` whatever the API order (the
        // `version-order` case lists them out of order).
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
    // Upstream assigns into `components` / `examples` and dies with a `TypeError` when one
    // is not a dict; here that is a "not valid" error.
    let invalid = |dict: &Value| format!("Schema {} is not valid", dumps(dict));
    let Some(components) = dict["components"].as_object_mut() else {
        return err(invalid(&dict));
    };
    let examples = components
        .entry("examples")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(examples) = examples.as_object_mut() else {
        return err(invalid(&dict));
    };
    if examples.contains_key(event_name) && !replace_if_exists {
        return err(format!(
            "Event {event_name} already exists. You can replace it with `--force`."
        ));
    }
    let mut entry = json!({"value": event_value});
    if metadata.as_object().is_some_and(|m| !m.is_empty()) {
        entry["x-metadata"] = metadata.clone();
    }
    examples.insert(event_name.to_owned(), entry);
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

    #[test]
    fn components_or_examples_not_an_object_is_an_error() {
        for schema in [
            r#"{"components": []}"#,
            r#"{"components": "x"}"#,
            r#"{"components": {"examples": [1]}}"#,
        ] {
            let e = add_event(schema, "{}", "e1", &json!({}), false).unwrap_err();
            assert!(e.0.starts_with("Schema {"), "{schema}: {}", e.0);
        }
    }

    #[test]
    fn integers_beyond_64_bits_stay_exact() {
        let schema = r#"{"components": {"examples": {"old": {"value": {"id": 123456789012345678901234567890, "n": [-99999999999999999999, 18446744073709551615, 1.5, 1e+30, -1]}}}}}"#;
        let s = add_event(
            schema,
            r#"{"s": "123456789012345678901234567890", "big": 340282366920938463463374607431768211456}"#,
            "new",
            &json!({}),
            false,
        )
        .unwrap();
        assert_eq!(
            s,
            r#"{"components": {"examples": {"old": {"value": {"id": 123456789012345678901234567890, "n": [-99999999999999999999, 18446744073709551615, 1.5, 1e+30, -1]}}, "new": {"value": {"s": "123456789012345678901234567890", "big": 340282366920938463463374607431768211456}}}}}"#
        );
        assert_eq!(
            dumps(&parse(&remove_event(&s, "new").unwrap()).unwrap()),
            schema
        );
    }
}
