//! `samconfig.{toml,yaml,yml}`: discovery, read, `get_all` with the `global` section,
//! `put` with global de-duplication, and comment-preserving write-back.
//!
//! Port of `samcli/lib/config/{samconfig.py,file_manager.py,version.py}`. Layout:
//!
//! ```toml
//! version = 0.1
//! [default.deploy.parameters]
//! stack_name = "app"
//! [default.global.parameters]
//! region = "us-east-1"
//! ```
//!
//! i.e. `<env>.<cmd_key>.<section>.<key>`, where `cmd_key` is the command path joined by `_`
//! with `-` and spaces turned into `_` (`local_start_api`), and `global` sits under every
//! command. Values are exposed as `serde_json::Value` so callers can coerce them per option.
//!
//! TOML documents are kept as a `toml_edit` document, so comments, ordering and formatting
//! survive a `put` + `flush` (upstream uses `tomlkit`). YAML files are read and written by
//! [`yaml`] on `saphyr-parser` with ruamel's YAML 1.2 resolution; shortcut: YAML writes do
//! not keep comments (upstream's `ruamel.yaml` does), upgrade once a comment-preserving YAML
//! emitter is chosen for the workspace.

mod schema;
mod tomlkit;
mod yaml;

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use toml_edit::{DocumentMut, Item, Table};

pub use schema::validate as validate_schema;

use crate::{Error, Result};

/// Base name of the default config file.
pub const DEFAULT_CONFIG_FILE: &str = "samconfig";
/// Default config file name (`--config-file` default).
pub const DEFAULT_CONFIG_FILE_NAME: &str = "samconfig.toml";
/// Default environment (`--config-env` default).
pub const DEFAULT_ENV: &str = "default";
/// Command key whose sections apply to every command.
pub const DEFAULT_GLOBAL_CMDNAME: &str = "global";
/// Section holding command parameters.
pub const PARAMETERS_SECTION: &str = "parameters";
/// Top-level version key.
pub const VERSION_KEY: &str = "version";
/// Version written to new files.
pub const SAM_CONFIG_VERSION: f64 = 0.1;
/// Supported extensions, highest discovery priority first (upstream `FILE_MANAGER_MAPPER`).
pub const SUPPORTED_EXTENSIONS: [&str; 3] = [".toml", ".yaml", ".yml"];

/// `SamConfig.to_key`: `["local", "start-api"]` -> `local_start_api`.
pub fn to_key<S: AsRef<str>>(cmd_names: &[S]) -> String {
    cmd_names
        .iter()
        .map(|c| c.as_ref().replace(['-', ' '], "_"))
        .collect::<Vec<_>>()
        .join("_")
}

/// `SamConfig.get_default_file`: the highest-priority `samconfig.<ext>` present in
/// `config_dir`, else `samconfig.toml`.
pub fn get_default_file(config_dir: &Path) -> String {
    let found: Vec<String> = SUPPORTED_EXTENSIONS
        .iter()
        .map(|ext| format!("{DEFAULT_CONFIG_FILE}{ext}"))
        .filter(|name| config_dir.join(name).exists())
        .collect();
    if found.len() > 1 {
        tracing::info!(
            "More than one samconfig file found; using {}. To use another config file, please \
             specify it using the '--config-file' flag.",
            found[0]
        );
    }
    found
        .into_iter()
        .next()
        .unwrap_or_else(|| DEFAULT_CONFIG_FILE_NAME.to_owned())
}

#[derive(Debug, Clone)]
enum Doc {
    Toml(DocumentMut),
    Yaml(Map<String, Value>),
}

/// One samconfig file.
#[derive(Debug, Clone)]
pub struct SamConfig {
    filepath: PathBuf,
    doc: Doc,
    /// Comments to emit at the top of the file (`put_comment` on an empty document).
    header_comments: Vec<String>,
}

impl SamConfig {
    /// Opens `config_dir/filename` (or the discovered default file). A missing file is an
    /// empty document; an unsupported extension, a parse error or a bad `version` is an error.
    pub fn new(config_dir: impl AsRef<Path>, filename: Option<&str>) -> Result<Self> {
        let config_dir = config_dir.as_ref();
        let filename = filename
            .map(str::to_owned)
            .unwrap_or_else(|| get_default_file(config_dir));
        let filepath = config_dir.join(filename);
        let ext = filepath
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        let doc = match ext.as_str() {
            ".toml" => Doc::Toml(read_toml(&filepath)?),
            ".yaml" | ".yml" => Doc::Yaml(read_yaml(&filepath)?),
            _ => {
                tracing::warn!(
                    "The config file extension '{ext}' is not supported. Supported formats are: [{}]",
                    SUPPORTED_EXTENSIONS.join("|")
                );
                return Err(config_error(
                    &filepath,
                    format!(
                        "The config file {} uses an unsupported extension, and cannot be read.",
                        filepath.display()
                    ),
                ));
            }
        };
        let config = Self {
            filepath,
            doc,
            header_comments: Vec::new(),
        };
        config.sanity_check()?;
        Ok(config)
    }

    pub fn path(&self) -> &Path {
        &self.filepath
    }

    pub fn exists(&self) -> bool {
        self.filepath.exists()
    }

    /// Whole document as JSON (what upstream validates against `schema/samcli.json`).
    pub fn document(&self) -> Value {
        match &self.doc {
            Doc::Toml(d) => table_to_json(d.as_table()),
            Doc::Yaml(m) => Value::Object(m.clone()),
        }
    }

    fn is_empty(&self) -> bool {
        match &self.doc {
            Doc::Toml(d) => d.as_table().is_empty(),
            Doc::Yaml(m) => m.is_empty(),
        }
    }

    /// `version` as written in the file, if any.
    pub fn version(&self) -> Option<Value> {
        self.document().get(VERSION_KEY).cloned()
    }

    /// `_version_sanity_check`: a non-empty document must carry a float `version`.
    pub fn sanity_check(&self) -> Result<()> {
        if self.is_empty() {
            return Ok(());
        }
        match self.version() {
            Some(Value::Number(n)) if n.is_f64() => Ok(()),
            _ => Err(config_error(
                &self.filepath,
                format!("'{VERSION_KEY}' key is not present or is in unrecognized format. "),
            )),
        }
    }

    /// Environments defined in the file (top-level tables), in file order.
    pub fn get_stage_configuration_names(&self) -> Vec<String> {
        match self.document() {
            Value::Object(m) => m
                .into_iter()
                .filter(|(_, v)| v.is_object())
                .map(|(k, _)| k)
                .collect(),
            _ => Vec::new(),
        }
    }

    /// `get_all`: `[env.<cmd>.<section>]` laid over `[env.global.<section>]`.
    pub fn get_all<S: AsRef<str>>(
        &self,
        cmd_names: &[S],
        section: &str,
        env: &str,
    ) -> Map<String, Value> {
        let env = if env.is_empty() { DEFAULT_ENV } else { env };
        let doc = self.document();
        let section_of = |cmd: &str| -> Map<String, Value> {
            doc.get(env)
                .and_then(|e| e.get(cmd))
                .and_then(|c| c.get(section))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default()
        };
        let mut params = section_of(DEFAULT_GLOBAL_CMDNAME);
        params.extend(section_of(&to_key(cmd_names)));
        params
    }

    /// `put`: set `[env.<cmd>.<section>] key = value` in memory; `flush` writes it. A value
    /// equal to the one already in `[env.global.<section>]` is kept only there.
    pub fn put<S: AsRef<str>>(
        &mut self,
        cmd_names: &[S],
        section: &str,
        key: &str,
        value: Value,
        env: &str,
    ) {
        let cmd_key = to_key(cmd_names);
        match &mut self.doc {
            Doc::Toml(d) => {
                let params = toml_section(d.as_table_mut(), env, &cmd_key, section);
                let mut new = json_to_toml(&value);
                match params.get_mut(key) {
                    // Overwrite in place so the key's leading comment and the value's trailing
                    // comment survive, as with tomlkit.
                    Some(old) => {
                        if let (Some(o), Some(n)) = (old.as_value(), new.as_value_mut()) {
                            *n.decor_mut() = o.decor().clone();
                        }
                        *old = new;
                    }
                    None => {
                        params.insert(key, new);
                    }
                }
            }
            Doc::Yaml(m) => {
                let env_m = object_entry(m, env);
                let cmd_m = object_entry(env_m, &cmd_key);
                object_entry(cmd_m, section).insert(key.to_owned(), value);
            }
        }
        self.deduplicate_global_parameters(&cmd_key, section, key, env);
    }

    fn deduplicate_global_parameters(
        &mut self,
        cmd_key: &str,
        section: &str,
        key: &str,
        env: &str,
    ) {
        if cmd_key == DEFAULT_GLOBAL_CMDNAME {
            return;
        }
        let doc = self.document();
        let get = |cmd: &str| doc.get(env)?.get(cmd)?.get(section)?.get(key).cloned();
        let (Some(global), Some(command)) = (get(DEFAULT_GLOBAL_CMDNAME), get(cmd_key)) else {
            return;
        };
        if !truthy(&global) || global != command {
            return;
        }
        let command = match &command {
            Value::String(s) => s.clone(),
            Value::Bool(true) => "True".into(),
            Value::Bool(false) => "False".into(),
            other => other.to_string(),
        };
        tracing::info!(
            "\n\tParameter \"{key}={command}\" in [{env}.{cmd_key}.{section}] is defined as a global \
             parameter [{env}.{DEFAULT_GLOBAL_CMDNAME}.{section}].\n\tThis parameter will be only \
             saved under [{env}.{DEFAULT_GLOBAL_CMDNAME}.{section}] in {}.",
            self.filepath.display()
        );
        match &mut self.doc {
            Doc::Toml(d) => {
                if let Some(t) = d
                    .get_mut(env)
                    .and_then(|e| e.get_mut(cmd_key))
                    .and_then(|c| c.get_mut(section))
                    .and_then(Item::as_table_like_mut)
                {
                    t.remove(key);
                }
            }
            Doc::Yaml(m) => {
                if let Some(Value::Object(t)) = m
                    .get_mut(env)
                    .and_then(|e| e.get_mut(cmd_key))
                    .and_then(|c| c.get_mut(section))
                {
                    t.remove(key);
                }
            }
        }
    }

    /// `put_comment`: a comment line written with the document (at the top when the
    /// document is still empty, else at the end, matching tomlkit's `add`).
    pub fn put_comment(&mut self, comment: &str) {
        if self.is_empty() {
            self.header_comments.push(comment.to_owned());
            return;
        }
        match &mut self.doc {
            Doc::Toml(d) => {
                let trailing = d.trailing().as_str().unwrap_or("").to_owned();
                d.set_trailing(format!("{trailing}# {comment}\n"));
            }
            Doc::Yaml(_) => self.header_comments.push(comment.to_owned()),
        }
    }

    /// `flush`: write the document back, adding `version = 0.1` when absent. Writes nothing
    /// (and creates no file) for an empty document.
    pub fn flush(&mut self) -> Result<()> {
        if self.is_empty() {
            return Ok(());
        }
        if self.version().is_none() {
            match &mut self.doc {
                Doc::Toml(d) => {
                    d.insert(VERSION_KEY, toml_edit::value(SAM_CONFIG_VERSION));
                }
                // `document.update({VERSION_KEY: ...})`: appended after the environments.
                Doc::Yaml(m) => {
                    m.insert(VERSION_KEY.to_owned(), Value::from(SAM_CONFIG_VERSION));
                }
            }
        }
        let header: String = self
            .header_comments
            .iter()
            .map(|c| format!("# {c}\n"))
            .collect();
        let body = match &self.doc {
            Doc::Toml(d) => d.to_string(),
            Doc::Yaml(m) => emit_yaml(m),
        };
        if let Some(dir) = self.filepath.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }
        std::fs::write(&self.filepath, format!("{header}{body}"))?;
        self.header_comments.clear();
        Ok(())
    }
}

fn config_error(path: &Path, message: String) -> Error {
    Error::Config {
        path: path.display().to_string(),
        message,
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

// ---- TOML ----

/// `FileManager.read`'s `filepath.read_text()`: an `OSError` is logged at debug level and
/// the file treated as empty; a file that is not UTF-8 raises `UnicodeDecodeError` (never
/// read as empty, so a later write cannot replace it).
fn read_text(path: &Path) -> Result<Option<String>> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            tracing::debug!("could not read {}: {e}", path.display());
            return Ok(None);
        }
    };
    let text = String::from_utf8(bytes)
        .map_err(|e| config_error(path, unicode_decode_error(e.as_bytes(), e.utf8_error())))?;
    // `read_text()` reads with universal newlines: `\r\n` and a lone `\r` become `\n`.
    Ok(Some(if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text
    }))
}

/// CPython's `UnicodeDecodeError` text for a UTF-8 decode error.
fn unicode_decode_error(bytes: &[u8], e: std::str::Utf8Error) -> String {
    let start = e.valid_up_to();
    let first = bytes[start];
    let (len, reason) = match e.error_len() {
        None => (bytes.len() - start, "unexpected end of data"),
        Some(n) if (0x80..=0xc1).contains(&first) || first >= 0xf5 => (n, "invalid start byte"),
        Some(n) => (n, "invalid continuation byte"),
    };
    if len == 1 {
        format!("'utf-8' codec can't decode byte 0x{first:02x} in position {start}: {reason}")
    } else {
        format!(
            "'utf-8' codec can't decode bytes in position {start}-{}: {reason}",
            start + len - 1
        )
    }
}

/// `FILE_MANAGER_MAPPER[suffix].read(path)` for a `--parameter-overrides file://` file
/// (`.toml`, `.yaml`, `.yml`; `None` for any other suffix): the document as JSON, `{}` when
/// it cannot be read (`OSError`), an error when it does not parse (`FileParseException`).
pub fn read_parameter_file(path: &Path) -> Option<Result<Value>> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    match ext {
        "toml" => Some(read_toml(path).map(|d| table_to_json(d.as_table()))),
        "yaml" | "yml" => Some(read_text(path).and_then(|t| {
            match t {
                None => Ok(Value::Object(Map::new())),
                Some(t) => yaml::load(&t)
                    .map(|v| v.unwrap_or(Value::Null))
                    .map_err(|e| config_error(path, e)),
            }
        })),
        _ => None,
    }
}

fn read_toml(path: &Path) -> Result<DocumentMut> {
    let Some(text) = read_text(path)? else {
        return Ok(DocumentMut::new());
    };
    tomlkit::check(&text).map_err(|e| config_error(path, e))?;
    text.parse::<DocumentMut>()
        .map_err(|e| config_error(path, e.to_string()))
}

/// `[env.cmd.section]`, creating `env` and `env.cmd` as implicit (header-less) tables so a
/// new section renders as `[default.deploy.parameters]`, like tomlkit.
fn toml_section<'a>(root: &'a mut Table, env: &str, cmd: &str, section: &str) -> &'a mut Table {
    fn child<'t>(parent: &'t mut Table, key: &str, implicit: bool) -> &'t mut Table {
        let item = parent.entry(key).or_insert_with(|| {
            let mut t = Table::new();
            t.set_implicit(implicit);
            if !implicit {
                t.decor_mut().set_prefix("\n");
            }
            Item::Table(t)
        });
        if !item.is_table() {
            // A scalar or inline table where a section belongs: replace it, as dict.update would.
            let mut t = item
                .as_inline_table()
                .map(|i| i.clone().into_table())
                .unwrap_or_default();
            t.set_implicit(implicit);
            *item = Item::Table(t);
        }
        item.as_table_mut().expect("just made a table")
    }
    let env_t = child(root, env, true);
    let cmd_t = child(env_t, cmd, true);
    child(cmd_t, section, false)
}

fn table_to_json(t: &Table) -> Value {
    Value::Object(
        t.iter()
            .map(|(k, v)| (k.to_owned(), item_to_json(v)))
            .collect(),
    )
}

fn item_to_json(item: &Item) -> Value {
    match item {
        Item::None => Value::Null,
        Item::Value(v) => toml_value_to_json(v),
        Item::Table(t) => table_to_json(t),
        Item::ArrayOfTables(a) => Value::Array(a.iter().map(table_to_json).collect()),
    }
}

fn toml_value_to_json(v: &toml_edit::Value) -> Value {
    use toml_edit::Value as V;
    match v {
        V::String(s) => Value::String(s.value().clone()),
        V::Integer(i) => Value::from(*i.value()),
        V::Float(f) => serde_json::Number::from_f64(*f.value())
            .map(Value::Number)
            .unwrap_or(Value::Null),
        V::Boolean(b) => Value::Bool(*b.value()),
        V::Datetime(d) => Value::String(d.value().to_string()),
        V::Array(a) => Value::Array(a.iter().map(toml_value_to_json).collect()),
        V::InlineTable(t) => Value::Object(
            t.iter()
                .map(|(k, v)| (k.to_owned(), toml_value_to_json(v)))
                .collect(),
        ),
    }
}

fn json_to_toml_value(v: &Value) -> toml_edit::Value {
    match v {
        Value::Null => toml_edit::Value::from(""),
        Value::Bool(b) => (*b).into(),
        Value::Number(n) => match n.as_i64() {
            Some(i) => i.into(),
            None => n.as_f64().unwrap_or_default().into(),
        },
        Value::String(s) => tomlkit_string(s),
        Value::Array(a) => toml_edit::Value::Array(
            a.iter()
                .map(json_to_toml_value)
                .collect::<toml_edit::Array>(),
        ),
        Value::Object(o) => {
            let mut t = toml_edit::InlineTable::new();
            for (k, v) in o {
                t.insert(k, json_to_toml_value(v));
            }
            toml_edit::Value::InlineTable(t)
        }
    }
}

/// A string as tomlkit writes it: always a basic (double-quoted) string, escaping `"`, `\\`
/// and control characters (`\b \t \n \f \r \e`, else `\uXXXX`). toml_edit would pick
/// a literal `'...'` string for text with double quotes.
fn tomlkit_string(s: &str) -> toml_edit::Value {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            '\u{1b}' => out.push_str("\\e"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    match out.parse::<toml_edit::Value>() {
        Ok(mut v) => {
            v.decor_mut().clear();
            v
        }
        Err(_) => s.into(),
    }
}

fn json_to_toml(v: &Value) -> Item {
    Item::Value(json_to_toml_value(v))
}

// ---- YAML ----

fn read_yaml(path: &Path) -> Result<Map<String, Value>> {
    let Some(text) = read_text(path)? else {
        return Ok(Map::new());
    };
    match yaml::load(&text).map_err(|e| config_error(path, e))? {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(m)) => Ok(m),
        Some(_) => Err(config_error(path, "top level must be a mapping".into())),
    }
}

fn emit_yaml(m: &Map<String, Value>) -> String {
    yaml::emit(m)
}

fn object_entry<'a>(m: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let v = m
        .entry(key.to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    if !v.is_object() {
        *v = Value::Object(Map::new());
    }
    v.as_object_mut().expect("just made an object")
}

#[cfg(test)]
mod tests;
