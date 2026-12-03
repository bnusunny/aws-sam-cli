//! Stack, function and layer providers over raw templates.
//!
//! Ports `samcli/lib/providers/{provider.py (Stack, Function, LayerVersion), sam_stack_provider.py,
//! sam_function_provider.py, sam_base_provider.py}` for what `sam local invoke` reads.
//! Each stack's template goes through `Globals` merge, then the CLI intrinsic resolver with the
//! pseudo parameters, template defaults and overrides (`SamBaseProvider.get_template`).
//!
//! Modules (upstream in parentheses):
//! - [`intrinsics`]: CLI-side intrinsic resolver (`samcli/lib/intrinsic_resolver`).
//! - [`globals`]: the `Globals` merge for functions (`GlobalsPlugin`).
//! - [`auth`]: functions exposed without authentication (`samcli/commands/deploy/auth_utils.py`).
//!
//! Shared by `sam local` (sam-local), `sam deploy` / `sam sync` (sam-deploy) and sam-cli.

pub mod auth;
pub mod globals;
pub mod intrinsics;

use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};

/// A template or provider error (upstream `UserException`, exit 1). sam-local turns it into
/// `ProviderError::User`, sam-common into `Error::User`, with the same text.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("{0}")]
    User(String),
}

impl From<ProviderError> for sam_common::Error {
    fn from(e: ProviderError) -> Self {
        match e {
            ProviderError::User(m) => sam_common::Error::User(m),
        }
    }
}

/// Python `repr()` of a JSON value, for messages upstream builds with `str(obj)`.
pub fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => sam_template::pyjson::number_repr(n),
        Value::String(s) => {
            // `repr(str)`: single quotes unless the text has a single quote and no double
            // quote; backslash, the quote and control characters escaped.
            let q = if s.contains('\'') && !s.contains('"') {
                '"'
            } else {
                '\''
            };
            let mut out = String::with_capacity(s.len() + 2);
            out.push(q);
            for c in s.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c == q => {
                        out.push('\\');
                        out.push(c);
                    }
                    c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                        out.push_str(&format!("\\x{:02x}", c as u32))
                    }
                    c => out.push(c),
                }
            }
            out.push(q);
            out
        }
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, v)| format!("{}: {}", py_repr(&Value::String(k.clone())), py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

pub const AWS_SERVERLESS_FUNCTION: &str = "AWS::Serverless::Function";
pub const AWS_LAMBDA_FUNCTION: &str = "AWS::Lambda::Function";
pub const AWS_SERVERLESS_LAYERVERSION: &str = "AWS::Serverless::LayerVersion";
pub const AWS_LAMBDA_LAYERVERSION: &str = "AWS::Lambda::LayerVersion";
pub const AWS_SERVERLESS_APPLICATION: &str = "AWS::Serverless::Application";
pub const AWS_CLOUDFORMATION_STACK: &str = "AWS::CloudFormation::Stack";
pub const ZIP: &str = "Zip";
pub const IMAGE: &str = "Image";
const DEFAULT_CODEURI: &str = ".";

/// One (root or nested) stack (`provider.Stack`).
#[derive(Debug, Clone)]
pub struct Stack {
    pub parent_stack_path: String,
    pub name: String,
    /// Template file path (`""` for an in-memory template).
    pub location: String,
    pub parameters: Map<String, Value>,
    pub template: Value,
    /// `original_template_dict`: the `Fn::ForEach` form, set only when the template was
    /// expanded for Language Extensions (`sam build` writes it back).
    pub original_template: Option<Value>,
    pub metadata: Map<String, Value>,
}

impl Stack {
    pub fn stack_id(&self) -> String {
        match self.metadata.get("SamResourceId") {
            Some(Value::String(s)) => s.clone(),
            _ => self.name.clone(),
        }
    }

    /// `posixpath.join(parent_stack_path, stack_id)`; `""` for the root stack.
    pub fn stack_path(&self) -> String {
        posix_join(&self.parent_stack_path, &self.stack_id())
    }

    pub fn is_root(&self) -> bool {
        self.stack_path().is_empty()
    }

    /// Resources after Globals + intrinsic resolution (`Stack.resources`).
    pub fn resources(&self) -> Map<String, Value> {
        let t = processed_template(&self.template, &self.parameters);
        match t.get("Resources") {
            Some(Value::Object(m)) => m.clone(),
            _ => Map::new(),
        }
    }
}

fn posix_join(a: &str, b: &str) -> String {
    if a.is_empty() || b.starts_with('/') {
        b.to_string()
    } else if a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// `get_full_path`.
pub fn full_path(stack_path: &str, resource_id: &str) -> String {
    if stack_path.is_empty() {
        resource_id.to_string()
    } else {
        posix_join(stack_path, resource_id)
    }
}

/// A layer referenced by a function (`LayerVersion`).
#[derive(Debug, Clone, PartialEq)]
pub struct LayerVersion {
    /// ARN, or the logical id of a layer defined in the template.
    pub arn: String,
    /// Local content path; `None` for layers referenced by ARN.
    pub codeuri: Option<String>,
    pub compatible_runtimes: Option<Value>,
    pub metadata: Option<Value>,
    pub stack_path: String,
}

impl LayerVersion {
    pub fn is_defined_within_template(&self) -> bool {
        self.codeuri.is_some()
    }
}

/// A function to invoke (`provider.Function`, the fields `local invoke` uses).
#[derive(Debug, Clone, PartialEq)]
pub struct Function {
    pub stack_path: String,
    pub function_id: String,
    /// Logical id.
    pub name: String,
    pub functionname: String,
    pub runtime: Option<String>,
    pub memory: Option<i64>,
    pub timeout: Option<i64>,
    pub handler: Option<String>,
    pub imageuri: Option<String>,
    pub packagetype: String,
    pub imageconfig: Option<Value>,
    pub codeuri: Option<String>,
    pub environment: Option<Value>,
    pub layers: Vec<LayerVersion>,
    pub metadata: Option<Value>,
    pub inlinecode: Option<Value>,
    pub architectures: Option<Vec<String>>,
    pub runtime_config: Option<Value>,
    pub logging_config: Option<Value>,
    pub capacity_provider_config: Option<Value>,
    pub tenancy_config: Option<Value>,
    /// `DurableConfig` (a durable function): invoked through the durable emulator
    /// (`sam_local::durable::invoke`).
    pub durable_config: Option<Value>,
    /// `CodeSigningConfigArn` (`codesign_config_arn`; `sam deploy --guided` asks for
    /// signing profiles of functions that have one).
    pub codesign_config_arn: Option<Value>,
}

impl Function {
    pub fn full_path(&self) -> String {
        full_path(&self.stack_path, &self.function_id)
    }

    /// `Function.architecture`: the single entry of `Architectures`, default `x86_64`.
    pub fn architecture(&self) -> Result<String, ProviderError> {
        match self.architectures.as_deref() {
            None | Some([]) => Ok("x86_64".into()),
            Some([a]) if a == "x86_64" || a == "arm64" => Ok(a.clone()),
            Some(_) => Err(ProviderError::User(format!(
                "Function {} property Architectures should be a list of length 1",
                self.name
            ))),
        }
    }
}

/// `SamBaseProvider._get_parameter_values`: pseudo params < template defaults < overrides.
pub fn parameter_values(template: &Value, overrides: &Map<String, Value>) -> Map<String, Value> {
    let mut out = intrinsics::SymbolTable::default_pseudo_params();
    if let Some(Value::Object(params)) = template.get("Parameters") {
        for (k, p) in params {
            if let Some(d) = p.get("Default") {
                out.insert(k.clone(), d.clone());
            }
        }
    }
    out.extend(overrides.clone());
    out
}

/// `SamBaseProvider.get_template`: Globals, then intrinsics with `ignore_errors=True`.
pub fn processed_template(template: &Value, overrides: &Map<String, Value>) -> Value {
    let params = parameter_values(template, overrides);
    let mut t = template.clone();
    globals::apply(&mut t);
    intrinsics::resolve_template(&t, &params, true)
}

/// Load a template file (JSON or YAML, CLI loader semantics).
pub fn load_template(path: &Path) -> Result<Value, ProviderError> {
    // `get_template_data`: `TemplateNotFoundException` when the path does not exist,
    // `TemplateFailedParsingException` on a parse error.
    if !path.exists() {
        return Err(ProviderError::User(format!(
            "Template file not found at {}",
            path.display()
        )));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| ProviderError::User(format!("{}: {e}", path.display())))?;
    sam_template::yaml::load_template(&text, sam_template::yaml::LoadMode::Cli)
        .map_err(|e| ProviderError::User(format!("Failed to parse template: {e}")))
}

fn is_remote_url(url: &str) -> bool {
    ["s3://", "http://", "https://"]
        .iter()
        .any(|p| url.starts_with(p))
}

/// `os.path.normpath` on a relative or absolute path, lexically.
pub fn normpath(p: &Path) -> PathBuf {
    let mut out: Vec<Component> = Vec::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.last() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) => {}
                _ => out.push(c),
            },
            _ => out.push(c),
        }
    }
    if out.is_empty() {
        PathBuf::from(".")
    } else {
        out.iter().collect()
    }
}

/// `SamLocalStackProvider.normalize_resource_path`: a path from a (nested) template made
/// relative to the root, as `normpath(join(dirname(stack_file), path))`.
pub fn normalize_resource_path(stack_file_path: &str, path: &str) -> String {
    if Path::new(path).is_absolute() {
        return path.to_string();
    }
    let mut stack = PathBuf::from(stack_file_path);
    if stack.is_symlink() {
        if let Ok(real) = std::fs::canonicalize(&stack) {
            stack = real;
        }
    }
    let dir = stack.parent().map(Path::to_path_buf).unwrap_or_default();
    normpath(&dir.join(path)).to_string_lossy().into_owned()
}

fn file_url_path(url: &str) -> Option<String> {
    let rest = url.strip_prefix("file://")?;
    // urlparse(...).path: drop an authority if present, then percent-decode.
    let path = match rest.find('/') {
        Some(0) => rest,
        Some(i) => &rest[i..],
        None => "",
    };
    Some(percent_decode(path))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Inputs for [`get_stacks`].
#[derive(Debug, Clone, Default)]
pub struct StackOptions {
    pub parameter_overrides: Map<String, Value>,
    /// `--region` lands here as `AWS::Region`, applied to every stack.
    pub global_parameter_overrides: Map<String, Value>,
}

fn merge_params(a: &Map<String, Value>, b: &Map<String, Value>) -> Map<String, Value> {
    let mut m = a.clone();
    m.extend(b.clone());
    m
}

/// `SamLocalStackProvider.get_stacks`: the root stack plus every nested
/// `AWS::Serverless::Application` / `AWS::CloudFormation::Stack` with a local location.
/// Returns the stacks and the full paths of remote child stacks (skipped).
pub fn get_stacks(
    template_file: &Path,
    opts: &StackOptions,
) -> Result<(Vec<Stack>, Vec<String>), ProviderError> {
    get_stacks_with_language_extensions(template_file, opts, false)
}

/// [`get_stacks`] with `language_extensions_enabled` (`--language-extensions` /
/// `SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS`, resolved by the caller): every stack template
/// that declares `AWS::LanguageExtensions` is expanded (`Fn::ForEach`, `Fn::Length`, ...)
/// with `{**DEFAULT_PSEUDO_PARAM_VALUES, **merged parameters}` before its resources are
/// read, as upstream. An expansion error is upstream's `InvalidSamDocumentException`
/// text.
pub fn get_stacks_with_language_extensions(
    template_file: &Path,
    opts: &StackOptions,
    language_extensions: bool,
) -> Result<(Vec<Stack>, Vec<String>), ProviderError> {
    let template = load_template(template_file)?;
    let mut stacks = Vec::new();
    let mut remote = Vec::new();
    collect_stacks(
        template_file.to_string_lossy().into_owned(),
        template,
        String::new(),
        String::new(),
        opts.parameter_overrides.clone(),
        Map::new(),
        &opts.global_parameter_overrides,
        &mut stacks,
        &mut remote,
        0,
        language_extensions,
    )?;
    Ok((stacks, remote))
}

#[allow(clippy::too_many_arguments)]
fn collect_stacks(
    location: String,
    template: Value,
    parent_stack_path: String,
    name: String,
    parameters: Map<String, Value>,
    metadata: Map<String, Value>,
    global: &Map<String, Value>,
    out: &mut Vec<Stack>,
    remote: &mut Vec<String>,
    depth: usize,
    language_extensions: bool,
) -> Result<(), ProviderError> {
    // shortcut: a fixed depth cap instead of cycle detection; upstream recurses unbounded.
    if depth > 32 {
        return Err(ProviderError::User(format!(
            "Nested stack depth exceeds 32 at {location}; is there a cycle?"
        )));
    }
    let merged = merge_params(&parameters, global);
    let (template, original_template) = match template {
        Value::Object(t) if language_extensions => {
            let r = cfn_language_extensions::sam_integration::expand_for_sam_cli(&t, &merged, true)
                .map_err(|e| ProviderError::User(e.to_string()))?;
            // `sam_stack_provider.py:288`: the original is kept only when expanded.
            let original = r
                .had_language_extensions
                .then(|| Value::Object(r.original_template));
            (Value::Object(r.expanded_template), original)
        }
        other => (other, None),
    };
    let stack = Stack {
        parent_stack_path,
        name,
        location: location.clone(),
        parameters: merged.clone(),
        template,
        original_template,
        metadata,
    };
    let stack_path = stack.stack_path();
    let resources = stack.resources();
    out.push(stack);
    for (child_name, res) in resources {
        let ty = res.get("Type").and_then(Value::as_str).unwrap_or("");
        let props = res.get("Properties").cloned().unwrap_or(Value::Null);
        let key = match ty {
            AWS_SERVERLESS_APPLICATION => "Location",
            AWS_CLOUDFORMATION_STACK => "TemplateURL",
            _ => continue,
        };
        let loc = match props.get(key) {
            Some(Value::String(s)) if !is_remote_url(s) => s.clone(),
            _ => {
                remote.push(full_path(&stack_path, &child_name));
                continue;
            }
        };
        let child_loc =
            file_url_path(&loc).unwrap_or_else(|| normalize_resource_path(&location, &loc));
        let child_template = load_template(Path::new(&child_loc))?;
        let child_params = match props.get("Parameters") {
            Some(Value::Object(m)) => m.clone(),
            _ => Map::new(),
        };
        let child_meta = match res.get("Metadata") {
            Some(Value::Object(m)) => m.clone(),
            _ => Map::new(),
        };
        collect_stacks(
            child_loc,
            child_template,
            stack_path.clone(),
            child_name,
            child_params,
            child_meta,
            global,
            out,
            remote,
            depth + 1,
            language_extensions,
        )?;
    }
    Ok(())
}

fn str_prop(p: &Map<String, Value>, k: &str) -> Option<String> {
    match p.get(k) {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn int_prop(p: &Map<String, Value>, k: &str, fname: &str) -> Result<Option<i64>, ProviderError> {
    match p.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => Ok(n.as_i64().or_else(|| n.as_f64().map(|f| f as i64))),
        Some(Value::String(s)) => s.trim().parse::<i64>().map(Some).map_err(|_| {
            ProviderError::User(format!("Invalid Number for {k}: {s} (function {fname})"))
        }),
        Some(other) => Err(ProviderError::User(format!(
            "Invalid Number for {k}: {} (function {fname})",
            py_repr(other)
        ))),
    }
}

fn is_s3_location(v: Option<&Value>) -> bool {
    match v {
        Some(Value::String(s)) => s.starts_with("s3://"),
        Some(Value::Object(m)) => m.contains_key("S3Bucket") || m.contains_key("Bucket"),
        _ => false,
    }
}

fn is_ecr_uri(v: Option<&Value>) -> bool {
    match v {
        Some(Value::String(s)) => {
            // `is_ecr_url` (`samcli/lib/package/ecr_utils.py`): an ECR host, or a local
            // registry on `localhost[:port]` / `127.0.0.1[:port]`, then a repository path.
            static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
            let re = RE.get_or_init(|| {
                let ecr = r"(?:[a-zA-Z0-9][\w-]*)\.dkr\.ecr\.(?:[a-zA-Z0-9][\w-]*)\.amazonaws\.com(\.cn)?";
                let local = r"localhost(?::\d{1,5})?";
                let lo = r"127\.0\.0\.1(?::\d{1,5})?";
                regex::Regex::new(&format!(
                    r"^(?:{ecr}|{local}|{lo})/(?:[a-z0-9]+(?:[._-][a-z0-9]+)*/)*[a-z0-9]+(?:[._-][a-z0-9]+)*"
                ))
                .expect("static regex")
            });
            !s.is_empty() && re.is_match(s)
        }
        _ => false,
    }
}

fn extract_codeuri(p: &Map<String, Value>, key: &str) -> String {
    match p.get(key) {
        Some(Value::String(s)) => s.clone(),
        _ => DEFAULT_CODEURI.into(),
    }
}

/// `SamFunctionProvider`: every function in every stack, keyed by full path, in template order.
#[derive(Debug, Clone, Default)]
pub struct FunctionProvider {
    pub functions: Vec<Function>,
    pub stacks: Vec<Stack>,
}

impl FunctionProvider {
    pub fn new(stacks: Vec<Stack>) -> Result<Self, ProviderError> {
        Self::with_raw_codeuri(stacks, false)
    }

    /// `SamFunctionProvider(stacks, use_raw_codeuri)`: with `use_raw_codeuri` (upstream sets it
    /// when `sam build --base-dir` is given) `CodeUri`, layer `ContentUri` and
    /// `Metadata.DockerContext` stay as written, so the caller resolves them against its base
    /// dir instead of the template's directory.
    pub fn with_raw_codeuri(
        stacks: Vec<Stack>,
        use_raw_codeuri: bool,
    ) -> Result<Self, ProviderError> {
        let mut functions: Vec<Function> = Vec::new();
        for stack in &stacks {
            let resources = stack.resources();
            for (name, res) in &resources {
                if let Some(f) = extract_function(stack, &resources, name, res, use_raw_codeuri)? {
                    if let Some(i) = functions
                        .iter()
                        .position(|g| g.full_path() == f.full_path())
                    {
                        functions[i] = f;
                    } else {
                        functions.push(f);
                    }
                }
            }
        }
        Ok(FunctionProvider { functions, stacks })
    }

    /// `SamFunctionProvider.get`: by full path, else by function id / logical id / function
    /// name; on several matches the first by lower-cased full path wins (upstream warns).
    pub fn get(&self, name: &str) -> Option<&Function> {
        if let Some(f) = self.functions.iter().find(|f| f.full_path() == name) {
            return Some(f);
        }
        let mut found: Vec<&Function> = self
            .functions
            .iter()
            .filter(|f| name == f.function_id || name == f.name || name == f.functionname)
            .collect();
        if found.len() > 1 {
            found.sort_by_key(|f| f.full_path().to_lowercase());
            // `LOG.warning(Colored().yellow(..))` per line, written directly (the tracing
            // formatter escapes ANSI codes).
            eprintln!(
                "\x1b[33mMultiple functions found with keyword {name}! Function {} will be invoked! If it's not the function you are going to invoke, please choose one of them from below:\x1b[0m",
                found[0].full_path()
            );
            for f in &found {
                eprintln!("\x1b[33m{}\x1b[0m", f.full_path());
            }
        }
        found.first().copied()
    }

    pub fn get_all(&self) -> &[Function] {
        &self.functions
    }
}

fn extract_function(
    stack: &Stack,
    resources: &Map<String, Value>,
    name: &str,
    res: &Value,
    use_raw_codeuri: bool,
) -> Result<Option<Function>, ProviderError> {
    let ty = res.get("Type").and_then(Value::as_str).unwrap_or("");
    if ty != AWS_SERVERLESS_FUNCTION && ty != AWS_LAMBDA_FUNCTION {
        return Ok(None);
    }
    let mut props = match res.get("Properties") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    let metadata = res.get("Metadata").cloned().filter(|m| !m.is_null());
    if let Some(m) = &metadata {
        props.insert("Metadata".into(), m.clone());
    }
    let sam = ty == AWS_SERVERLESS_FUNCTION;
    let code_key = if sam { "CodeUri" } else { "Code" };
    let image_key = if sam { "ImageUri" } else { "Code" };
    let packagetype = str_prop(&props, "PackageType").unwrap_or_else(|| ZIP.into());
    if packagetype == ZIP && is_s3_location(props.get(code_key)) {
        tracing::warn!(
            "The resource {ty} '{name}' has specified S3 location for {code_key}. It will not be built and SAM CLI does not support invoking it locally."
        );
        return Ok(None);
    }
    let image_val = if sam {
        props.get(image_key).cloned()
    } else {
        props.get("Code").and_then(|c| c.get("ImageUri")).cloned()
    };
    let has_docker_context = metadata
        .as_ref()
        .and_then(|m| m.get("DockerContext"))
        .is_some_and(|v| !v.is_null() && v != "");
    if packagetype == IMAGE && is_ecr_uri(image_val.as_ref()) && !has_docker_context {
        tracing::warn!(
            "The resource {ty} '{name}' has specified ECR registry image for {image_key}. It will not be built and SAM CLI does not support invoking it locally."
        );
        return Ok(None);
    }

    let function_id = match metadata.as_ref().and_then(|m| m.get("SamResourceId")) {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => name.to_string(),
    };
    let mut codeuri: Option<String> = Some(DEFAULT_CODEURI.into());
    let mut inlinecode = None;
    let mut imageuri: Option<String> = None;
    if packagetype == ZIP {
        if sam {
            if let Some(ic) = props.get("InlineCode").filter(|v| !v.is_null()) {
                inlinecode = Some(ic.clone());
                codeuri = None;
            } else {
                codeuri = Some(extract_codeuri(&props, "CodeUri"));
            }
        } else if let Some(z) = props
            .get("Code")
            .and_then(|c| c.get("ZipFile"))
            .filter(|z| !z.is_null() && *z != "")
        {
            inlinecode = Some(z.clone());
            codeuri = None;
        } else {
            codeuri = Some(extract_codeuri(&props, "Code"));
        }
    } else if packagetype == IMAGE {
        imageuri = image_val.and_then(|v| v.as_str().map(str::to_string));
    }

    let mut metadata = metadata;
    if let Some(Value::Object(m)) = metadata.as_mut().filter(|_| !use_raw_codeuri) {
        if let Some(Value::String(dc)) = m.get("DockerContext").cloned() {
            m.insert(
                "DockerContext".into(),
                Value::String(normalize_resource_path(&stack.location, &dc)),
            );
        }
    }
    if let Some(c) = codeuri.as_mut().filter(|_| !use_raw_codeuri) {
        *c = normalize_resource_path(&stack.location, c);
    }
    if let Some(i) = imageuri.as_ref() {
        // `check_path_valid_type`: a local image archive next to the template.
        let n = normalize_resource_path(&stack.location, i);
        if codeuri.as_deref() != Some(".") && Path::new(&n).is_file() {
            imageuri = Some(n);
        }
    }
    if packagetype == ZIP && str_prop(&props, "Handler").is_none() {
        return Err(ProviderError::User(format!(
            "Could not find handler for function: {name}"
        )));
    }
    let layers = parse_layers(stack, resources, props.get("Layers"), use_raw_codeuri)?;
    let architectures = match props.get("Architectures") {
        Some(Value::Array(a)) => Some(
            a.iter()
                .map(|v| v.as_str().unwrap_or_default().to_string())
                .collect(),
        ),
        _ => None,
    };
    Ok(Some(Function {
        stack_path: stack.stack_path(),
        function_id,
        name: name.to_string(),
        functionname: str_prop(&props, "FunctionName").unwrap_or_else(|| name.to_string()),
        runtime: str_prop(&props, "Runtime"),
        memory: int_prop(&props, "MemorySize", name)?,
        timeout: int_prop(&props, "Timeout", name)?,
        handler: str_prop(&props, "Handler"),
        imageuri: imageuri.or_else(|| str_prop(&props, "ImageUri")),
        packagetype,
        imageconfig: props.get("ImageConfig").cloned(),
        codeuri,
        environment: props.get("Environment").cloned(),
        layers,
        metadata,
        inlinecode,
        architectures,
        runtime_config: props.get("RuntimeConfig").cloned(),
        logging_config: props.get("LoggingConfig").cloned(),
        capacity_provider_config: props.get("CapacityProviderConfig").cloned(),
        tenancy_config: props.get("TenancyConfig").cloned(),
        durable_config: props.get("DurableConfig").cloned(),
        codesign_config_arn: props
            .get("CodeSigningConfigArn")
            .filter(|v| !v.is_null())
            .cloned(),
    }))
}

/// `_parse_layer_info` (without the build-only nested-layer lookup).
fn parse_layers(
    stack: &Stack,
    resources: &Map<String, Value>,
    layers: Option<&Value>,
    use_raw_codeuri: bool,
) -> Result<Vec<LayerVersion>, ProviderError> {
    let Some(Value::Array(list)) = layers else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for layer in list {
        match layer {
            Value::String(s) if s == "arn:aws:lambda:::awslayer:AmazonLinux1803" => continue,
            Value::String(s) if s == "arn:aws:lambda:::awslayer:AmazonLinux1703" => {
                return Err(ProviderError::User(
                    "Building and invoking locally only supports AmazonLinux1803. See https://aws.amazon.com/blogs/compute/upcoming-updates-to-the-aws-lambda-execution-environment/ for more detials.".into(),
                ))
            }
            Value::String(s) => out.push(LayerVersion {
                arn: s.clone(),
                codeuri: None,
                compatible_runtimes: None,
                metadata: None,
                stack_path: stack.stack_path(),
            }),
            Value::Object(m) if m.get("Ref").is_some_and(|r| !r.is_null()) => {
                let id = m["Ref"].as_str().unwrap_or_default().to_string();
                let res = resources.get(&id);
                let ty = res
                    .and_then(|r| r.get("Type"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if ty != AWS_SERVERLESS_LAYERVERSION && ty != AWS_LAMBDA_LAYERVERSION {
                    return Err(ProviderError::User(
                        "Layer References need to be of type 'AWS::Serverless::LayerVersion' or 'AWS::Lambda::LayerVersion'".into(),
                    ));
                }
                let res = res.cloned().unwrap_or(Value::Null);
                let lp = match res.get("Properties") {
                    Some(Value::Object(p)) => p.clone(),
                    _ => Map::new(),
                };
                let key = if ty == AWS_SERVERLESS_LAYERVERSION {
                    "ContentUri"
                } else {
                    "Content"
                };
                if is_s3_location(lp.get(key)) {
                    tracing::warn!("The resource {ty} '{id}' has specified S3 location for {key}. It will not be built and SAM CLI does not support invoking it locally.");
                    continue;
                }
                let mut codeuri = extract_codeuri(&lp, key);
                if !use_raw_codeuri {
                    codeuri = normalize_resource_path(&stack.location, &codeuri);
                }
                out.push(LayerVersion {
                    arn: id,
                    codeuri: Some(codeuri),
                    compatible_runtimes: lp.get("CompatibleRuntimes").cloned(),
                    metadata: res.get("Metadata").cloned(),
                    stack_path: stack.stack_path(),
                });
            }
            other => tracing::debug!(
                "layer \"{}\" is not recognizable, it might be using intrinsic functions that we don't support yet. Skipping.",
                py_repr(other)
            ),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn py_repr_escapes_like_python() {
        let r = |s: &str| py_repr(&Value::String(s.into()));
        assert_eq!(r("a\nb"), "'a\\nb'");
        assert_eq!(r("it's"), "\"it's\"");
        assert_eq!(r("it's \"x\""), "'it\\'s \"x\"'");
        assert_eq!(r("t\tb\\"), "'t\\tb\\\\'");
        assert_eq!(r("\u{1}"), "'\\x01'");
    }

    fn write(dir: &Path, rel: &str, text: &str) -> PathBuf {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, text).unwrap();
        p
    }

    #[test]
    fn normalize_paths() {
        assert_eq!(normalize_resource_path("template.yaml", "src"), "src");
        assert_eq!(
            normalize_resource_path("folder/template.yaml", "src"),
            "folder/src"
        );
        assert_eq!(normalize_resource_path("a/b/t.yaml", "../c/./d"), "a/c/d");
        assert_eq!(normalize_resource_path("t.yaml", "/abs/x"), "/abs/x");
        assert_eq!(normalize_resource_path("", "."), ".");
        assert_eq!(full_path("", "F"), "F");
        assert_eq!(full_path("A/B", "F"), "A/B/F");
        assert_eq!(
            file_url_path("file:///tmp/a%20b.yaml").unwrap(),
            "/tmp/a b.yaml"
        );
    }

    #[test]
    fn language_extensions_expand_only_when_enabled() {
        let d = tempfile::tempdir().unwrap();
        let root = write(
            d.path(),
            "template.yaml",
            r#"
Transform: [AWS::LanguageExtensions, AWS::Serverless-2016-10-31]
Parameters:
  Names: {Type: CommaDelimitedList, Default: "Users, Orders"}
Resources:
  Fn::ForEach::Fns:
    - Name
    - !Ref Names
    - ${Name}Function:
        Type: AWS::Serverless::Function
        Properties: {CodeUri: "./${Name}", Handler: app.handler, Runtime: python3.13}
"#,
        );
        let (on, _) =
            get_stacks_with_language_extensions(&root, &StackOptions::default(), true).unwrap();
        let ids: Vec<String> = on[0].resources().into_iter().map(|(k, _)| k).collect();
        assert_eq!(ids, ["UsersFunction", "OrdersFunction"]);
        assert_eq!(
            on[0].template["Resources"]["OrdersFunction"]["Properties"]["CodeUri"],
            "./Orders"
        );
        let original = on[0].original_template.as_ref().unwrap();
        assert!(original["Resources"].get("Fn::ForEach::Fns").is_some());
        let (off, _) = get_stacks(&root, &StackOptions::default()).unwrap();
        assert!(off[0].template["Resources"]
            .get("Fn::ForEach::Fns")
            .is_some());
        assert!(off[0].original_template.is_none());
    }

    #[test]
    fn functions_from_nested_stacks_with_globals_and_params() {
        let d = tempfile::tempdir().unwrap();
        let root = write(
            d.path(),
            "template.yaml",
            r#"
Transform: AWS::Serverless-2016-10-31
Parameters:
  Mem: {Type: Number, Default: 256}
Globals:
  Function:
    Runtime: python3.13
    Timeout: 7
    Environment: {Variables: {G: global}}
Resources:
  Hello:
    Type: AWS::Serverless::Function
    Properties:
      CodeUri: hello/
      Handler: app.handler
      MemorySize: !Ref Mem
      Environment: {Variables: {R: !Ref AWS::Region, S: !Sub "${AWS::AccountId}-x"}}
      Layers: [!Ref Lib, "arn:aws:lambda:us-east-1:123456789012:layer:x:1"]
  Lib:
    Type: AWS::Serverless::LayerVersion
    Properties: {ContentUri: lib/}
  Raw:
    Type: AWS::Lambda::Function
    Properties: {Code: raw/, Handler: index.h, Runtime: nodejs22.x, FunctionName: raw-fn}
  S3Fn:
    Type: AWS::Serverless::Function
    Properties: {CodeUri: s3://b/k.zip, Handler: a.b, Runtime: python3.13}
  Img:
    Type: AWS::Serverless::Function
    Properties: {PackageType: Image, ImageUri: myimg:latest}
  Child:
    Type: AWS::Serverless::Application
    Properties:
      Location: child/template.yaml
      Parameters: {P: from-parent}
  Remote:
    Type: AWS::Serverless::Application
    Properties: {Location: https://example.com/t.yaml}
"#,
        );
        write(
            d.path(),
            "child/template.yaml",
            r#"
Parameters: {P: {Type: String}}
Resources:
  Inner:
    Type: AWS::Serverless::Function
    Properties:
      CodeUri: src
      Handler: h.h
      Runtime: ruby3.4
      Timeout: "9"
      Environment: {Variables: {P: !Ref P}}
"#,
        );
        let mut g = Map::new();
        g.insert("AWS::Region".into(), json!("eu-west-1"));
        let (stacks, remote) = get_stacks(
            &root,
            &StackOptions {
                global_parameter_overrides: g,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(stacks.len(), 2);
        assert_eq!(remote, ["Remote"]);
        assert_eq!(stacks[1].stack_path(), "Child");
        let p = FunctionProvider::new(stacks).unwrap();
        let names: Vec<_> = p.get_all().iter().map(Function::full_path).collect();
        assert_eq!(names, ["Hello", "Raw", "Img", "Child/Inner"]);

        let root_dir = d.path().to_string_lossy();
        let h = p.get("Hello").unwrap();
        assert_eq!(h.runtime.as_deref(), Some("python3.13"));
        assert_eq!(h.timeout, Some(7));
        assert_eq!(h.memory, Some(256));
        assert_eq!(h.codeuri.as_deref(), Some(&*format!("{root_dir}/hello")));
        assert_eq!(
            h.environment.as_ref().unwrap()["Variables"],
            json!({"G": "global", "R": "eu-west-1", "S": "123456789012-x"})
        );
        assert_eq!(h.layers.len(), 2);
        assert_eq!(h.layers[0].arn, "Lib");
        assert_eq!(
            h.layers[0].codeuri.as_deref(),
            Some(&*format!("{root_dir}/lib"))
        );
        assert!(!h.layers[1].is_defined_within_template());

        assert_eq!(p.get("raw-fn").unwrap().name, "Raw");
        let img = p.get("Img").unwrap();
        assert_eq!(img.packagetype, IMAGE);
        assert_eq!(img.imageuri.as_deref(), Some("myimg:latest"));

        let inner = p.get("Inner").unwrap();
        assert_eq!(inner.full_path(), "Child/Inner");
        assert_eq!(inner.timeout, Some(9));
        assert_eq!(
            inner.codeuri.as_deref(),
            Some(&*format!("{root_dir}/child/src"))
        );
        assert_eq!(
            inner.environment.as_ref().unwrap()["Variables"]["P"],
            "from-parent"
        );
        assert!(p.get("S3Fn").is_none());
        assert!(p.get("Child/Inner").is_some());
    }

    #[test]
    fn missing_handler_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let t = write(
            d.path(),
            "t.yaml",
            "Resources:\n  F:\n    Type: AWS::Serverless::Function\n    Properties: {Runtime: python3.13}\n",
        );
        let (stacks, _) = get_stacks(&t, &StackOptions::default()).unwrap();
        let e = FunctionProvider::new(stacks).unwrap_err();
        assert_eq!(e.to_string(), "Could not find handler for function: F");
    }

    #[test]
    fn raw_codeuri_keeps_codeuri_contenturi_and_docker_context_as_written() {
        let d = tempfile::tempdir().unwrap();
        let t = write(
            d.path(),
            "tmpl/t.yaml",
            r#"
Resources:
  F:
    Type: AWS::Serverless::Function
    Properties: {CodeUri: Alpha/, Handler: m.h, Runtime: python3.12, Layers: [!Ref L]}
    Metadata: {DockerContext: ctx}
  L:
    Type: AWS::Serverless::LayerVersion
    Properties: {ContentUri: lib/}
"#,
        );
        let tmpl_dir = d.path().join("tmpl");
        let get = |raw| {
            let (stacks, _) = get_stacks(&t, &StackOptions::default()).unwrap();
            let p = FunctionProvider::with_raw_codeuri(stacks, raw).unwrap();
            let f = p.get("F").unwrap().clone();
            let dc = f.metadata.as_ref().unwrap()["DockerContext"].clone();
            (f.codeuri.unwrap(), f.layers[0].codeuri.clone().unwrap(), dc)
        };
        assert_eq!(get(true), ("Alpha/".into(), "lib/".into(), json!("ctx")));
        let (code, layer, dc) = get(false);
        assert!(Path::new(&code).starts_with(&tmpl_dir), "{code}");
        assert!(Path::new(&layer).starts_with(&tmpl_dir), "{layer}");
        assert!(Path::new(dc.as_str().unwrap()).starts_with(&tmpl_dir));
    }
}
