//! `sam init`'s EventBridge schema template (`isDynamicTemplate`): upstream
//! `samcli/commands/init/interactive_event_bridge_flow.py` and `samcli/lib/schemas/*`
//! (AWS profile / region choice, registry and schema pickers with CLI pagination, schema
//! metadata, code binding download, generation and merge).

use std::path::Path;

use aws_sdk_schemas::error::{ProvideErrorMetadata, SdkError};
use serde_json::{json, Map, Value};

use crate::commands::prompt::{confirm, echo, Prompt};
use crate::commands::{user, CmdError, CmdResult};

const PAGE_LIMIT: usize = 10;
const DEFAULT_EVENT_SOURCE: &str = "INSERT-YOUR-EVENT-SOURCE";
const DEFAULT_EVENT_DETAIL_TYPE: &str = "INSERT-YOUR-DETAIL-TYPE";
const NOT_AVAILABLE: &str = "EventBridge Schemas are not available in provided region. Please check AWS doc for Schemas supported regions.";

/// botocore's `get_available_regions("schemas")` (botocore's endpoints.json, aws partition).
const SCHEMAS_REGIONS: &[&str] = &[
    "af-south-1",
    "ap-east-1",
    "ap-northeast-1",
    "ap-northeast-2",
    "ap-northeast-3",
    "ap-south-1",
    "ap-southeast-1",
    "ap-southeast-2",
    "ap-southeast-3",
    "ca-central-1",
    "eu-central-1",
    "eu-central-2",
    "eu-north-1",
    "eu-south-1",
    "eu-south-2",
    "eu-west-1",
    "eu-west-2",
    "eu-west-3",
    "me-central-1",
    "me-south-1",
    "sa-east-1",
    "us-east-1",
    "us-east-2",
    "us-west-1",
    "us-west-2",
];

/// `SAM_RUNTIME_TO_SCHEMAS_CODE_LANG_MAPPING`.
fn code_language(runtime: &str) -> Option<&'static str> {
    Some(match runtime {
        r if r.starts_with("java") => "Java8",
        r if r.starts_with("python3.") => "Python36",
        "dotnet6" | "dotnet8" | "dotnet10" => "dotnet6",
        "go1.x" | "provided.al2" => "Go1",
        _ => return None,
    })
}

/// Runs a future to completion from sync code (on the CLI's runtime when there is one).
fn block_on<F: std::future::Future>(f: F) -> F::Output {
    match tokio::runtime::Handle::try_current() {
        Ok(h) => tokio::task::block_in_place(|| h.block_on(f)),
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime")
            .block_on(f),
    }
}

/// A Schemas API failure: botocore's `ClientError` (code, message) or a connection error.
enum ApiError {
    Client { code: String, message: String },
    Connection,
    User(CmdError),
}

impl<E: ProvideErrorMetadata, R> From<SdkError<E, R>> for ApiError {
    fn from(e: SdkError<E, R>) -> Self {
        match &e {
            SdkError::DispatchFailure(_) | SdkError::TimeoutError(_) => ApiError::Connection,
            _ => ApiError::Client {
                code: e.code().unwrap_or("Unknown").to_owned(),
                message: e.message().unwrap_or_default().to_owned(),
            },
        }
    }
}

impl ApiError {
    /// How upstream surfaces it from a step that wraps `ClientError` as `SchemasApiException`.
    fn into_cmd(self, context: &str) -> CmdError {
        match self {
            ApiError::Client { message, .. } => user(format!("{context} {message}")),
            ApiError::Connection => user(NOT_AVAILABLE),
            ApiError::User(e) => e,
        }
    }
}

/// `SchemasApiCaller`.
pub struct Caller {
    client: aws_sdk_schemas::Client,
}

/// boto3 `Session().region_name`: `AWS_DEFAULT_REGION`, else the profile's `region`.
fn session_region(profile: Option<&str>) -> Option<String> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    if let Some(r) = env("AWS_DEFAULT_REGION") {
        return Some(r);
    }
    let profile = profile
        .map(str::to_owned)
        .or_else(|| env("AWS_DEFAULT_PROFILE"))
        .or_else(|| env("AWS_PROFILE"))
        .unwrap_or_else(|| "default".to_owned());
    let file = env("AWS_CONFIG_FILE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(crate::spec::Dflt::home_path(".aws/config")));
    std::fs::read_to_string(file)
        .ok()
        .and_then(|text| crate::params::config_file_region(&text, &profile))
}

/// `get_schemas_api_caller()`: the profile / region choice, then a Schemas client.
pub fn api_caller() -> CmdResult<Caller> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let profile_name = env("AWS_DEFAULT_PROFILE")
        .or_else(|| env("AWS_PROFILE"))
        .unwrap_or_else(|| "default".to_owned());
    let region = session_region(None);
    let needs_edit = match &region {
        None => true,
        Some(r) => !confirm(
            &format!(
                "\nDo you want to use the default AWS profile [{profile_name}] and region [{r}]?"
            ),
            true,
        )?,
    };
    let (profile, region) = if needs_edit {
        let profiles = super::super::pipeline_bootstrap::available_profiles();
        if profiles.is_empty() {
            return Err(user("No configured AWS profile found."));
        }
        echo("\nWhich AWS profile do you want to use?");
        for (i, p) in profiles.iter().enumerate() {
            echo(&format!("\t{} - {p}", i + 1));
        }
        let choices: Vec<String> = (1..=profiles.len()).map(|i| i.to_string()).collect();
        let pick = Prompt::new("Profile")
            .choices(&choices)
            .hide_choices()
            .ask()?;
        let profile = profiles[pick.parse::<usize>().unwrap_or(1) - 1].clone();
        let current = session_region(Some(&profile));
        // `_get_aws_region_choice`: regions grouped by prefix, then a free-text answer.
        let mut groups: Vec<(String, String)> = Vec::new();
        for r in SCHEMAS_REGIONS {
            let prefix = r.rsplit_once('-').map_or(*r, |(p, _)| p).to_owned();
            match groups.iter_mut().find(|(p, _)| *p == prefix) {
                Some((_, list)) => {
                    list.push(',');
                    list.push_str(r);
                }
                None => groups.push((prefix, (*r).to_owned())),
            }
        }
        echo("\nWhich region do you want to use for your schema registry?");
        echo("# Partial list of AWS regions");
        echo("#");
        for (_, list) in &groups {
            echo(&format!("# {list}"));
        }
        let shown = format!("Region [{}]", current.as_deref().unwrap_or("None"));
        let region = Prompt::new(&shown).ask()?;
        (Some(profile), region)
    } else {
        (None, region.unwrap_or_default())
    };
    let cfg = block_on(sam_deploy::sdk::load_config(Some(region), profile));
    Ok(Caller {
        client: aws_sdk_schemas::Client::new(&cfg),
    })
}

/// One CLI page of registries or schemas: `{index: [names]}`.
type Pages = Vec<Vec<String>>;

/// A list call: one page of names from a continuation token, and the next token.
type Fetch<'a> = &'a dyn Fn(Option<String>) -> Result<(Vec<String>, Option<String>), ApiError>;

impl Caller {
    fn list_registries(
        &self,
        next_token: Option<String>,
    ) -> Result<(Vec<String>, Option<String>), ApiError> {
        let out = block_on(
            self.client
                .list_registries()
                .limit(PAGE_LIMIT as i32)
                .set_next_token(next_token)
                .send(),
        )?;
        let names: Vec<String> = out
            .registries()
            .iter()
            .filter_map(|r| r.registry_name().map(str::to_owned))
            .collect();
        if names.is_empty() {
            return Err(ApiError::User(user(
                "No Registries found. This should not be possible, please raise an issue.",
            )));
        }
        Ok((names, out.next_token().map(str::to_owned)))
    }

    fn list_schemas(
        &self,
        registry: &str,
        next_token: Option<String>,
    ) -> Result<(Vec<String>, Option<String>), ApiError> {
        let out = block_on(
            self.client
                .list_schemas()
                .registry_name(registry)
                .limit(PAGE_LIMIT as i32)
                .set_next_token(next_token)
                .send(),
        )?;
        let names: Vec<String> = out
            .schemas()
            .iter()
            .filter_map(|s| s.schema_name().map(str::to_owned))
            .collect();
        if names.is_empty() {
            return Err(ApiError::User(user(format!(
                "No Schemas found for registry {registry}"
            ))));
        }
        Ok((names, out.next_token().map(str::to_owned)))
    }

    fn latest_schema_version(&self, registry: &str, schema: &str) -> Result<String, ApiError> {
        let mut versions: Vec<String> = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let out = block_on(
                self.client
                    .list_schema_versions()
                    .registry_name(registry)
                    .schema_name(schema)
                    .set_next_token(token.clone())
                    .send(),
            )?;
            versions.extend(
                out.schema_versions()
                    .iter()
                    .filter_map(|v| v.schema_version().map(str::to_owned)),
            );
            token = out.next_token().map(str::to_owned);
            if token.is_none() {
                break;
            }
        }
        versions.sort_by_key(|v| v.parse::<i64>().unwrap_or(0));
        versions
            .pop()
            .ok_or_else(|| ApiError::User(user("list index out of range")))
    }

    fn schema_metadata(
        &self,
        registry: &str,
        schema: &str,
    ) -> Result<Map<String, Value>, ApiError> {
        let out = block_on(
            self.client
                .describe_schema()
                .registry_name(registry)
                .schema_name(schema)
                .send(),
        )?;
        let parse_err = || {
            ApiError::User(user(
                "Parse error reading the content from Schemas response. This should not be possible, please raise an issue.",
            ))
        };
        let content: Value =
            serde_json::from_str(out.content().unwrap_or_default()).map_err(|_| parse_err())?;
        let schemas = content["components"]["schemas"]
            .as_object()
            .ok_or_else(parse_err)?;
        let mut event_source = DEFAULT_EVENT_SOURCE.to_owned();
        let mut detail_type = DEFAULT_EVENT_DETAIL_TYPE.to_owned();
        let mut root = sanitize_name(schemas.keys().next().map_or("", String::as_str));
        if let Some(ev) = schemas.get("AWSEvent") {
            if let Some(s) = ev["x-amazon-events-source"].as_str() {
                event_source = s.to_owned();
            }
            if let Some(s) = ev["x-amazon-events-detail-type"].as_str() {
                detail_type = s.to_owned();
            }
            let r = ev["properties"]["detail"]["$ref"]
                .as_str()
                .ok_or_else(parse_err)?;
            root = sanitize_name(r.get("#/components/schemas/".len()..).unwrap_or(""));
        }
        let mut m = Map::new();
        m.insert("event_source".into(), json!(event_source));
        m.insert("event_source_detail_type".into(), json!(detail_type));
        m.insert("schema_root_name".into(), json!(root));
        m.insert(
            "schemas_package_hierarchy".into(),
            json!(package_hierarchy(schema)),
        );
        Ok(m)
    }
}

/// `sanitize_name`.
fn sanitize_name(name: &str) -> String {
    let re = regex::Regex::new("[^a-zA-Z0-9_@]").expect("static regex");
    re.replace_all(name, "_").replace('@', ".")
}

/// `get_package_hierarchy`.
fn package_hierarchy(schema: &str) -> String {
    let path = "schema";
    if let Some(tail) = schema.strip_prefix("aws.partner-") {
        return format!("{path}.aws.partner.{}", sanitize_name(tail)).to_lowercase();
    }
    if schema.starts_with("aws.") {
        let mut p = path.to_owned();
        for part in schema.split('.') {
            p.push('.');
            p.push_str(&sanitize_name(part));
        }
        return p.to_lowercase();
    }
    format!("{path}.{}", sanitize_name(schema)).to_lowercase()
}

/// `construct_cli_page`.
fn pages_of(items: &[String]) -> Pages {
    items.chunks(PAGE_LIMIT).map(<[String]>::to_vec).collect()
}

/// The four page messages of `construct_cli_display_message_for_*`.
fn messages(single: &str, page: usize, last: Option<usize>) -> [String; 4] {
    let last = last.map_or_else(|| "many".to_owned(), |n| n.to_string());
    [
        single.to_owned(),
        format!("{single} [Page {page}/{last}] (Enter N for next page)"),
        format!("{single} [Page {page}/{last}] (Enter N/P for next/previous page)"),
        format!("{single} [Page {page}/{last}] (Enter P for previous page)"),
    ]
}

/// `do_paginate_cli`: `Ok(Some(choice))`, or `Ok(None)` with the page to render next.
fn paginate(
    pages: &Pages,
    page: usize,
    is_last_page: bool,
    msg: &[String; 4],
) -> CmdResult<Result<String, usize>> {
    let options = &pages[page];
    let mut choices: Vec<String> = Vec::new();
    for (n, o) in (page * PAGE_LIMIT + 1..).zip(options.iter()) {
        echo(&format!("\t{n} - {o}"));
        choices.push(n.to_string());
    }
    let message = if pages.len() == 1 && is_last_page {
        &msg[0]
    } else if page == 0 {
        choices.extend(["N".into(), "n".into()]);
        &msg[1]
    } else if is_last_page && page == pages.len() - 1 {
        choices.extend(["P".into(), "p".into()]);
        &msg[3]
    } else {
        choices.extend(["N".into(), "n".into(), "P".into(), "p".into()]);
        &msg[2]
    };
    let choice = Prompt::new(message)
        .choices(&choices)
        .hide_choices()
        .ask()?;
    Ok(match choice.as_str() {
        "N" | "n" => Err(page + 1),
        "P" | "p" => Err(page.saturating_sub(1)),
        c => {
            let i = c.parse::<usize>().unwrap_or(1) % PAGE_LIMIT;
            let i = if i > 0 { i - 1 } else { PAGE_LIMIT - 1 };
            Ok(options[i].clone())
        }
    })
}

/// The registry or schema picker (`_get_registry_cli_choice` / `_get_schema_cli_choice`).
fn pick(single: &str, header: &str, fetch: Fetch<'_>, sort: bool) -> Result<String, ApiError> {
    let add = |pages: &mut Pages, mut names: Vec<String>| {
        if sort {
            names.sort();
        }
        pages.extend(pages_of(&names));
    };
    let (names, mut next) = fetch(None)?;
    let mut pages: Pages = Vec::new();
    add(&mut pages, names);
    if pages.len() == 1 && pages[0].len() == 1 {
        return Ok(pages[0][0].clone());
    }
    echo(header);
    let mut page = 0;
    let mut is_last = next.is_none();
    let mut last: Option<usize> = None;
    loop {
        let msg = messages(single, page + 1, last);
        match paginate(&pages, page, is_last, &msg).map_err(ApiError::User)? {
            Ok(choice) => return Ok(choice),
            Err(to) => {
                page = to;
                if pages.get(page).is_none() {
                    let (names, n) = fetch(next.clone())?;
                    add(&mut pages, names);
                    next = n;
                    is_last = next.is_none();
                }
                if is_last && last.is_none() {
                    last = Some(page + 1);
                }
            }
        }
    }
}

/// `get_schema_template_details`.
pub struct Details {
    registry: String,
    schema: String,
    version: String,
    meta: Map<String, Value>,
}

pub fn template_details(caller: &Caller) -> CmdResult<Details> {
    let ctx = "Exception occurs while getting Schemas template parameter.";
    let run = || -> Result<Details, ApiError> {
        let registry = pick(
            "Schema Registry",
            "Which Schema Registry would you like to use?",
            &|t| caller.list_registries(t),
            true,
        )?;
        let schema = pick(
            "Event Schemas",
            "\nWhich Schema would you like to use?",
            &|t| caller.list_schemas(&registry, t),
            false,
        )?;
        let version = caller.latest_schema_version(&registry, &schema)?;
        let meta = caller.schema_metadata(&registry, &schema)?;
        Ok(Details {
            registry,
            schema,
            version,
            meta,
        })
    };
    run().map_err(|e| e.into_cmd(ctx))
}

/// `get_schemas_template_parameter`.
pub fn template_parameter(d: &Details) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("AWS_Schema_registry".into(), json!(d.registry));
    m.insert("AWS_Schema_name".into(), d.meta["schema_root_name"].clone());
    m.insert("AWS_Schema_source".into(), d.meta["event_source"].clone());
    m.insert(
        "AWS_Schema_detail_type".into(),
        d.meta["event_source_detail_type"].clone(),
    );
    m.insert(
        "AWS_Schema_root".into(),
        d.meta["schemas_package_hierarchy"].clone(),
    );
    m
}

/// `_package_schemas_code`: downloads (generating first when missing) the code binding and
/// unzips it into `<output_dir>/<name>/<function_name>`.
pub fn package_code(
    runtime: &str,
    caller: &Caller,
    d: &Details,
    output_dir: &str,
    name: &str,
    location: &Path,
) -> CmdResult<()> {
    let ctx = "Exception occurs while packaging Schemas code.";
    echo("Trying to get package schema code");
    let lang = code_language(runtime);
    echo(&format!(
        "Event code binding Registry: {} and Schema: {}",
        d.registry, d.schema
    ));
    echo("Generating code bindings...");
    let download = || -> Result<Vec<u8>, ApiError> {
        let out = block_on(
            caller
                .client
                .get_code_binding_source()
                .set_language(lang.map(str::to_owned))
                .registry_name(&d.registry)
                .schema_name(&d.schema)
                .schema_version(&d.version)
                .send(),
        )?;
        Ok(out.body().map(|b| b.as_ref().to_vec()).unwrap_or_default())
    };
    let body = match download() {
        Ok(b) => b,
        Err(ApiError::Client { code, .. }) if code == "NotFoundException" => {
            let put = block_on(
                caller
                    .client
                    .put_code_binding()
                    .set_language(lang.map(str::to_owned))
                    .registry_name(&d.registry)
                    .schema_name(&d.schema)
                    .schema_version(&d.version)
                    .send(),
            );
            match put.map_err(ApiError::from) {
                Ok(_) => {}
                Err(ApiError::Client { code, .. }) if code == "ConflictException" => {}
                Err(e) => return Err(e.into_cmd(ctx)),
            }
            wait_for_binding(caller, lang, d).map_err(|e| e.into_cmd(ctx))?;
            download().map_err(|e| e.into_cmd(ctx))?
        }
        Err(e) => return Err(e.into_cmd(ctx)),
    };
    echo("Merging code bindings...");
    let cc = std::fs::read_to_string(location.join("cookiecutter.json"))?;
    let cc: Value = serde_json::from_str(&cc).map_err(|e| user(e.to_string()))?;
    let function_name = cc["function_name"].as_str().unwrap_or_default();
    let dest = Path::new(output_dir).join(name).join(function_name);
    unzip(&body, &dest)
}

/// The `code_binding_exists` waiter: every 2 s, up to 30 times, until `CREATE_COMPLETE`.
fn wait_for_binding(caller: &Caller, lang: Option<&str>, d: &Details) -> Result<(), ApiError> {
    for attempt in 0..30 {
        let out = block_on(
            caller
                .client
                .describe_code_binding()
                .set_language(lang.map(str::to_owned))
                .registry_name(&d.registry)
                .schema_name(&d.schema)
                .schema_version(&d.version)
                .send(),
        )?;
        match out.status().map(|s| s.as_str()) {
            Some("CREATE_COMPLETE") => return Ok(()),
            Some("CREATE_FAILED") => {
                return Err(ApiError::User(user(
                    "Waiter CodeBindingExists failed: Waiter encountered a terminal failure state: For expression \"Status\" we matched expected path: \"CREATE_FAILED\"",
                )))
            }
            _ => {}
        }
        if attempt < 29 {
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
    }
    Err(ApiError::User(user(
        "Waiter CodeBindingExists failed: Max attempts exceeded",
    )))
}

/// `samcli.local.lambdafn.zip.unzip`: entries under their sanitised names, file modes from the
/// zip's unix attributes; a symlink entry is refused unless its relative target stays inside.
fn unzip(body: &[u8], dest: &Path) -> CmdResult<()> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(body))
        .map_err(|e| user(format!("File is not a zip file ({e})")))?;
    std::fs::create_dir_all(dest)?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| user(e.to_string()))?;
        // `ZipFile.extract`: empty, `.` and `..` pieces dropped (`../x` is `x`), as for
        // cookiecutter zips.
        let Some(rel) = crate::cookiecutter::sanitize_zip_name(entry.name()) else {
            continue;
        };
        let target = dest.join(rel);
        if entry.is_symlink() {
            return Err(user(format!(
                "Failed to extract file from the zip file. The '{}' is a symlink, which sam-rs does not extract from a code binding",
                entry.name()
            )));
        }
        if entry.is_dir() {
            std::fs::create_dir_all(&target)?;
            continue;
        }
        if let Some(p) = target.parent() {
            std::fs::create_dir_all(p)?;
        }
        let mut out = std::fs::File::create(&target)?;
        std::io::copy(&mut entry, &mut out)?;
        if let Some(mode) = entry.unix_mode().filter(|m| m & 0o7777 != 0) {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode & 0o7777))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_hierarchy_like_upstream() {
        assert_eq!(
            package_hierarchy("aws.ec2@EC2InstanceStateChangeNotification"),
            "schema.aws.ec2.ec2instancestatechangenotification"
        );
        assert_eq!(
            package_hierarchy("aws.partner-mongodb.com/1234/x"),
            "schema.aws.partner.mongodb_com_1234_x"
        );
        assert_eq!(package_hierarchy("My-Schema"), "schema.my_schema");
    }
}
