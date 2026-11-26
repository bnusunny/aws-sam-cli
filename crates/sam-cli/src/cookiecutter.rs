//! A port of the parts of cookiecutter 2.7.1 (`cookiecutter.main.cookiecutter`) that
//! `sam init` and `sam pipeline init` use. Templates are rendered with minijinja in
//! Jinja2-compatible mode (strict undefined, kept trailing newline, Python string methods
//! through `minijinja_contrib::pycompat`).
//!
//! API: [`cookiecutter`] with [`Options`]; it returns the generated project directory.
//! Errors keep cookiecutter's exception kinds ([`CcError`]) so callers can map them the way
//! samcli does (`RepositoryNotFound` -> non-cookiecutter download, others ->
//! `GenerateProjectFailedError`), and `to_string()` is the exception's `str()`.
//!
//! Covered: template location resolution (`gh:`/`gl:`/`bb:` abbreviations, local dir, local
//! zip, `git+`/`https://`/`git@` repos cloned with the `git` executable into
//! `~/.cookiecutters/`), `cookiecutter.json` context with `extra_context` overwrites
//! (choice lists reordered, dicts merged, booleans parsed like `YesNoPrompt`), rendered
//! defaults, private `_x` (raw) and `__x` (rendered) variables, `_copy_without_render`
//! (fnmatch), dir/file name and content rendering (binary files copied), newline style
//! kept, file modes copied, "directory already exists", the replay file
//! `~/.cookiecutter_replay/<name>.json`, and interactive prompts in rich's plain-text form.
//!
//! shortcut: not covered are template hooks (refused, [`CcError::Hooks`]), http(s) zip
//! URLs (refused: they need an HTTP download), password-protected zips, Mercurial, nested
//! `templates`, replay mode, `~/.cookiecutterrc` / `COOKIECUTTER_CONFIG`, and the
//! jsonify/random/slugify/time/uuid extensions; upgrade when a template needs one.

use std::io::BufRead;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

/// What to generate.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Template location (path, zip, repo URL or abbreviation).
    pub template: String,
    pub output_dir: PathBuf,
    /// Accept every default instead of prompting.
    pub no_input: bool,
    /// Overwrites applied to `cookiecutter.json` (`apply_overwrites_to_context`).
    pub extra_context: Option<Map<String, Value>>,
}

/// cookiecutter's exceptions, by kind. `Display` is the exception's `str()`.
#[derive(Debug)]
pub enum CcError {
    /// `RepositoryNotFound`: no `cookiecutter.json` at the location.
    RepositoryNotFound(String),
    /// `UnknownRepoType`.
    UnknownRepoType,
    /// Any other `CookiecutterException` (or `OSError` / `ValueError`), by message.
    Other(String),
    /// The template has hooks, which sam-rs cannot run (no Python interpreter).
    Hooks(String),
    /// A location form this port does not support.
    Unsupported(String),
    /// End of input at a prompt (click/rich `Abort`).
    Aborted,
}

impl std::fmt::Display for CcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CcError::RepositoryNotFound(m) | CcError::Other(m) | CcError::Hooks(m) => {
                f.write_str(m)
            }
            CcError::UnknownRepoType => f.write_str(""),
            CcError::Unsupported(m) => write!(f, "{m} is not implemented yet in sam-rs"),
            CcError::Aborted => f.write_str("Aborted!"),
        }
    }
}

impl From<std::io::Error> for CcError {
    fn from(e: std::io::Error) -> Self {
        CcError::Other(py_os_error(&e))
    }
}

/// Python's `str(OSError)`: `[Errno N] <strerror>`.
fn py_os_error(e: &std::io::Error) -> String {
    let msg = e.to_string();
    let msg = msg.split(" (os error").next().unwrap_or(&msg).to_owned();
    match e.raw_os_error() {
        Some(n) => format!("[Errno {n}] {msg}"),
        None => msg,
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// `cookiecutter.repository.is_repo_url`.
pub fn is_repo_url(value: &str) -> bool {
    let re = regex::Regex::new(r"^((((git|hg)\+)?(git|ssh|file|https?):(//)?)|(\w+@[\w\.]+))")
        .expect("static regex");
    re.is_match(value)
}

/// `cookiecutter.repository.is_zip_file`.
pub fn is_zip_file(value: &str) -> bool {
    value.to_lowercase().ends_with(".zip")
}

/// `expand_abbreviations` with cookiecutter's built-in abbreviations.
pub fn expand_abbreviations(template: &str) -> String {
    let abbr = |p: &str| match p {
        "gh" => Some("https://github.com/{0}.git"),
        "gl" => Some("https://gitlab.com/{0}.git"),
        "bb" => Some("https://bitbucket.org/{0}"),
        _ => None,
    };
    if let Some(a) = abbr(template) {
        return a.to_owned();
    }
    if let Some((prefix, rest)) = template.split_once(':') {
        if let Some(a) = abbr(prefix) {
            return a.replace("{0}", rest);
        }
    }
    template.to_owned()
}

/// `vcs.clone`: clones a git repo into `clone_to_dir` (replacing an earlier clone without
/// asking when `no_input`, else prompting like `prompt_and_delete`). Returns the repo dir.
pub fn vcs_clone(repo_url: &str, clone_to_dir: &Path, no_input: bool) -> Result<PathBuf, CcError> {
    std::fs::create_dir_all(clone_to_dir).map_err(|_| {
        CcError::Other(format!(
            "Unable to create directory at {}",
            clone_to_dir.display()
        ))
    })?;
    let parts: Vec<&str> = repo_url.split('+').collect();
    let (repo_type, url) = if parts.len() == 2 {
        match parts[0] {
            "git" | "hg" => (parts[0], parts[1].to_owned()),
            _ => return Err(CcError::UnknownRepoType),
        }
    } else if repo_url.contains("git") {
        ("git", repo_url.to_owned())
    } else if repo_url.contains("bitbucket") {
        ("hg", repo_url.to_owned())
    } else {
        return Err(CcError::UnknownRepoType);
    };
    if repo_type == "hg" {
        return Err(CcError::Unsupported("Mercurial template locations".into()));
    }
    if which("git").is_none() {
        return Err(CcError::Other("'git' is not installed.".into()));
    }
    let url = url.trim_end_matches('/').to_owned();
    let last = url.rsplit('/').next().unwrap_or(&url);
    let last = last.rsplit(':').next().unwrap_or(last);
    let name = last.split(".git").next().unwrap_or(last);
    let repo_dir = clone_to_dir.join(name);
    let clone = if repo_dir.is_dir() {
        prompt_and_delete(&repo_dir, no_input)?
    } else {
        true
    };
    if clone {
        let out = std::process::Command::new("git")
            .args(["clone", &url])
            .current_dir(clone_to_dir)
            .stdin(std::process::Stdio::null())
            .output()?;
        if !out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr);
            if text.to_lowercase().contains("not found") {
                return Err(CcError::RepositoryNotFound(format!(
                    "The repository {url} could not be found, have you made a typo?"
                )));
            }
            return Err(CcError::Other(format!(
                "Command '['git', 'clone', '{url}']' returned non-zero exit status {}.",
                out.status.code().unwrap_or(1)
            )));
        }
    }
    Ok(repo_dir)
}

fn which(exe: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p)
            .map(|d| d.join(exe))
            .find(|c| c.is_file())
    })
}

/// `prompt_and_delete`.
fn prompt_and_delete(path: &Path, no_input: bool) -> Result<bool, CcError> {
    let ok = no_input
        || read_yes_no(
            &format!(
                "You've downloaded {} before. Is it okay to delete and re-download it?",
                path.display()
            ),
            true,
        )?;
    if ok {
        if path.is_dir() {
            std::fs::remove_dir_all(path)?;
        } else {
            std::fs::remove_file(path)?;
        }
        return Ok(true);
    }
    if read_yes_no("Do you want to re-use the existing version?", true)? {
        return Ok(false);
    }
    std::process::exit(0);
}

/// `zipfile.unzip` for a local zip: extracts into a temp dir; returns the top-level dir.
pub fn unzip(zip_uri: &str) -> Result<PathBuf, CcError> {
    if is_repo_url(zip_uri) {
        return Err(CcError::Unsupported(format!(
            "Downloading a zip template from a URL ({zip_uri})"
        )));
    }
    let zip_path = std::path::absolute(zip_uri)?;
    let bad = || {
        CcError::Other(format!(
            "Zip repository {zip_uri} is not a valid zip archive:"
        ))
    };
    let file = std::fs::File::open(&zip_path)?;
    let mut archive = zip::ZipArchive::new(file).map_err(|_| bad())?;
    if archive.is_empty() {
        return Err(CcError::Other(format!("Zip repository {zip_uri} is empty")));
    }
    let first = archive.name_for_index(0).unwrap_or_default().to_owned();
    if !first.ends_with('/') {
        return Err(CcError::Other(format!(
            "Zip repository {zip_uri} does not include a top-level directory"
        )));
    }
    let base = tempfile::Builder::new().prefix("tmp").tempdir()?.keep();
    archive
        .extract(&base)
        .map_err(|e| CcError::Other(e.to_string()))?;
    Ok(base.join(first.trim_end_matches('/')))
}

/// `determine_repo_dir`: `(repo_dir, cleanup)`.
pub fn determine_repo_dir(template: &str, no_input: bool) -> Result<(PathBuf, bool), CcError> {
    let template = expand_abbreviations(template);
    let clone_to = home().join(".cookiecutters");
    let (candidates, cleanup) = if is_zip_file(&template) {
        std::fs::create_dir_all(&clone_to)?;
        (vec![unzip(&template)?], true)
    } else if is_repo_url(&template) {
        (vec![vcs_clone(&template, &clone_to, no_input)?], false)
    } else {
        (
            vec![PathBuf::from(&template), clone_to.join(&template)],
            false,
        )
    };
    for c in &candidates {
        if c.is_dir() && c.join("cookiecutter.json").is_file() {
            return Ok((c.clone(), cleanup));
        }
    }
    let list: Vec<String> = candidates.iter().map(|c| c.display().to_string()).collect();
    Err(CcError::RepositoryNotFound(format!(
        "A valid repository for \"{template}\" could not be found in the following locations:\n{}",
        list.join("\n")
    )))
}

/// `apply_overwrites_to_context`.
fn apply_overwrites(
    context: &mut Map<String, Value>,
    overwrite: &Map<String, Value>,
    in_dict: bool,
) -> Result<(), CcError> {
    for (var, ow) in overwrite {
        if !context.contains_key(var) {
            if !in_dict {
                continue;
            }
            context.insert(var.clone(), ow.clone());
        }
        let cur = context.get_mut(var).expect("present");
        match (cur.clone(), ow) {
            (Value::Array(_), _) if in_dict => *cur = ow.clone(),
            (Value::Array(choices), Value::Array(o)) => {
                if o.iter().all(|x| choices.contains(x)) {
                    *cur = ow.clone();
                } else {
                    return Err(CcError::Other(format!(
                        "{} provided for multi-choice variable {var}, but valid choices are {}",
                        py_repr(ow),
                        py_repr(cur)
                    )));
                }
            }
            (Value::Array(mut choices), _) => {
                if let Some(i) = choices.iter().position(|x| x == ow) {
                    let v = choices.remove(i);
                    choices.insert(0, v);
                    *cur = Value::Array(choices);
                } else {
                    return Err(CcError::Other(format!(
                        "{} provided for choice variable {var}, but the choices are {}.",
                        py_str(ow),
                        py_repr(cur)
                    )));
                }
            }
            (Value::Object(mut m), Value::Object(o)) => {
                apply_overwrites(&mut m, o, true)?;
                *cur = Value::Object(m);
            }
            (Value::Bool(_), Value::String(s)) => {
                *cur = Value::Bool(yes_no(s).ok_or_else(|| {
                    CcError::Other(format!(
                        "{s} provided for variable {var} could not be converted to a boolean."
                    ))
                })?);
            }
            _ => *cur = ow.clone(),
        }
    }
    Ok(())
}

fn yes_no(s: &str) -> Option<bool> {
    match s.trim().to_lowercase().as_str() {
        "1" | "true" | "t" | "yes" | "y" | "on" => Some(true),
        "0" | "false" | "f" | "no" | "n" | "off" => Some(false),
        _ => None,
    }
}

/// Python `str()` of a JSON-ish value.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// Python `repr()` of a JSON-ish value.
pub fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            if s.contains('\'') && !s.contains('"') {
                format!("\"{s}\"")
            } else {
                format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
            }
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

/// The Jinja2 environment cookiecutter uses (`StrictEnvironment`, keep_trailing_newline).
fn environment(template_dir: Option<PathBuf>) -> minijinja::Environment<'static> {
    let mut env = minijinja::Environment::new();
    env.set_undefined_behavior(minijinja::UndefinedBehavior::Strict);
    env.set_keep_trailing_newline(true);
    env.set_unknown_method_callback(minijinja_contrib::pycompat::unknown_method_callback);
    if let Some(dir) = template_dir {
        // FileSystemLoader(['.', '../templates']) relative to the template dir.
        env.set_loader(move |name| {
            for base in [dir.clone(), dir.join("../templates")] {
                if let Ok(t) = std::fs::read_to_string(base.join(name)) {
                    return Ok(Some(t.replace("\r\n", "\n")));
                }
            }
            Ok(None)
        });
    }
    env
}

fn render(
    env: &minijinja::Environment,
    src: &str,
    ctx: &Value,
) -> Result<String, minijinja::Error> {
    env.render_str(src, ctx)
}

fn render_err(what: &str, e: minijinja::Error) -> CcError {
    CcError::Other(format!(
        "{what}. Error message: {}",
        e.detail().unwrap_or(&e.to_string())
    ))
}

/// `render_variable`.
fn render_variable(
    env: &minijinja::Environment,
    raw: &Value,
    cc: &Map<String, Value>,
) -> Result<Value, minijinja::Error> {
    Ok(match raw {
        Value::Null | Value::Bool(_) => raw.clone(),
        Value::Object(m) => {
            let mut out = Map::new();
            for (k, v) in m {
                let k = render(env, k, &serde_json::json!({"cookiecutter": cc}))?;
                out.insert(k, render_variable(env, v, cc)?);
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(
            a.iter()
                .map(|v| render_variable(env, v, cc))
                .collect::<Result<_, _>>()?,
        ),
        other => Value::String(render(
            env,
            &py_str(other),
            &serde_json::json!({"cookiecutter": cc}),
        )?),
    })
}

/// `prompt_for_config`.
fn prompt_for_config(
    context: &mut Map<String, Value>,
    no_input: bool,
) -> Result<Map<String, Value>, CcError> {
    let env = environment(None);
    let prompts = context.remove("__prompts__").unwrap_or(Value::Null);
    let mut cc = Map::new();
    let size = context.keys().filter(|k| !k.starts_with('_')).count();
    let mut count = 0;
    let err =
        |k: &str, e: minijinja::Error| render_err(&format!("Unable to render variable '{k}'"), e);
    for (key, raw) in context.iter() {
        if key.starts_with('_') && !key.starts_with("__") {
            cc.insert(key.clone(), raw.clone());
            continue;
        }
        if key.starts_with("__") {
            let v = render_variable(&env, raw, &cc).map_err(|e| err(key, e))?;
            cc.insert(key.clone(), v);
            continue;
        }
        if raw.is_object() {
            continue;
        }
        count += 1;
        let prefix = format!("  [{count}/{size}] ");
        let question = prompts
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(key)
            .to_owned();
        let val = match raw {
            Value::Array(options) => {
                let rendered: Vec<Value> = options
                    .iter()
                    .map(|o| render_variable(&env, o, &cc))
                    .collect::<Result<_, _>>()
                    .map_err(|e| err(key, e))?;
                if no_input {
                    rendered
                        .first()
                        .cloned()
                        .ok_or_else(|| CcError::Other("The list of choices is empty".into()))?
                } else {
                    read_user_choice(key, &rendered, &prompts, &prefix)?
                }
            }
            Value::Bool(b) => {
                if no_input {
                    raw.clone()
                } else {
                    Value::Bool(read_yes_no(&format!("{prefix}{question}"), *b)?)
                }
            }
            _ => {
                let v = render_variable(&env, raw, &cc).map_err(|e| err(key, e))?;
                if no_input {
                    v
                } else {
                    Value::String(read_variable(&format!("{prefix}{question}"), &py_str(&v))?)
                }
            }
        };
        cc.insert(key.clone(), val);
    }
    for (key, raw) in context.iter() {
        if key.starts_with('_') && !key.starts_with("__") {
            continue;
        }
        if let Value::Object(_) = raw {
            count += 1;
            let prefix = format!("  [{count}/{size}] ");
            let v = render_variable(&env, raw, &cc).map_err(|e| err(key, e))?;
            let v = if !no_input && !key.starts_with("__") {
                read_user_dict(&format!("{prefix}{key}"), v)?
            } else {
                v
            };
            cc.insert(key.clone(), v);
        }
    }
    Ok(cc)
}

/// One line from stdin; `None` at end of input.
fn read_line() -> Result<Option<String>, CcError> {
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line)? == 0 {
        return Ok(None);
    }
    Ok(Some(line.trim_end_matches(['\n', '\r']).to_owned()))
}

fn ask(prompt: &str) -> Result<String, CcError> {
    use std::io::Write;
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    read_line()?.ok_or(CcError::Aborted)
}

/// rich `Prompt.ask(question, default=d)`.
fn read_variable(question: &str, default: &str) -> Result<String, CcError> {
    let a = ask(&format!("{question} ({default}): "))?;
    Ok(if a.is_empty() { default.to_owned() } else { a })
}

/// `YesNoPrompt.ask`.
fn read_yes_no(question: &str, default: bool) -> Result<bool, CcError> {
    loop {
        let d = if default { "y" } else { "n" };
        let a = ask(&format!("{question} [y/n] ({d}): "))?;
        if a.is_empty() {
            return Ok(default);
        }
        match yes_no(&a) {
            Some(b) => return Ok(b),
            None => println!("Please enter Y or N"),
        }
    }
}

/// `read_user_choice`.
fn read_user_choice(
    var: &str,
    options: &[Value],
    prompts: &Value,
    prefix: &str,
) -> Result<Value, CcError> {
    let mut question = format!("Select {var}");
    let mut labels: Vec<String> = options.iter().map(py_str).collect();
    match prompts.get(var) {
        Some(Value::String(s)) => question = s.clone(),
        Some(Value::Object(m)) => {
            if let Some(q) = m.get("__prompt__").and_then(Value::as_str) {
                question = q.to_owned();
            }
            labels = options
                .iter()
                .map(|o| m.get(&py_str(o)).map(py_str).unwrap_or_else(|| py_str(o)))
                .collect();
        }
        _ => {}
    }
    let lines: Vec<String> = labels
        .iter()
        .enumerate()
        .map(|(i, l)| format!("    {} - {l}", i + 1))
        .collect();
    let choices: Vec<String> = (1..=options.len()).map(|i| i.to_string()).collect();
    let prompt = format!(
        "{prefix}{question}\n{}\n    Choose from [{}] (1): ",
        lines.join("\n"),
        choices.join("/")
    );
    loop {
        let a = ask(&prompt)?;
        let a = if a.is_empty() { "1".to_owned() } else { a };
        if let Some(i) = choices.iter().position(|c| *c == a.trim()) {
            return Ok(options[i].clone());
        }
        println!("Please select one of the available options");
    }
}

/// `read_user_dict`.
fn read_user_dict(question: &str, default: Value) -> Result<Value, CcError> {
    loop {
        let a = ask(&format!("{question} (default): "))?;
        if a.is_empty() {
            return Ok(default);
        }
        match serde_json::from_str::<Value>(&a) {
            Ok(v @ Value::Object(_)) => return Ok(v),
            _ => println!("Please enter a valid JSON string"),
        }
    }
}

/// `fnmatch.fnmatch` (POSIX: case-sensitive, `*` crosses `/`).
pub fn fnmatch(name: &str, pat: &str) -> bool {
    let mut re = String::from("^");
    let chars: Vec<char> = pat.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '*' => re.push_str(".*"),
            '?' => re.push('.'),
            '[' => {
                if let Some(end) = chars[i + 1..].iter().position(|&x| x == ']') {
                    let body: String = chars[i + 1..i + 1 + end].iter().collect();
                    let body = body
                        .strip_prefix('!')
                        .map(|b| format!("^{b}"))
                        .unwrap_or(body);
                    re.push('[');
                    re.push_str(&body.replace('\\', "\\\\"));
                    re.push(']');
                    i += end + 1;
                } else {
                    re.push_str("\\[");
                }
            }
            c => re.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    re.push('$');
    regex::Regex::new(&format!("(?s){re}")).is_ok_and(|r| r.is_match(name))
}

fn copy_only(path: &str, cc: &Map<String, Value>) -> bool {
    cc.get("_copy_without_render")
        .and_then(Value::as_array)
        .is_some_and(|ps| {
            ps.iter()
                .filter_map(Value::as_str)
                .any(|p| fnmatch(path, p))
        })
}

/// binaryornot-like check: a NUL byte or invalid UTF-8 in the first 1024 bytes.
fn is_binary(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(1024)];
    if head.contains(&0) {
        return true;
    }
    match std::str::from_utf8(head) {
        Ok(_) => false,
        // A multi-byte character cut at the 1024 boundary is still text.
        Err(e) => e.error_len().is_some(),
    }
}

fn copy_mode(from: &Path, to: &Path) -> std::io::Result<()> {
    let perm = std::fs::metadata(from)?.permissions();
    std::fs::set_permissions(to, perm)
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let t = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_tree(&e.path(), &t)?;
        } else {
            std::fs::copy(e.path(), &t)?;
        }
    }
    Ok(())
}

/// `find_template`: the first entry of the repo dir (in `listdir` order) whose name holds
/// `cookiecutter`, `{{` and `}}`.
fn find_template(repo_dir: &Path) -> Result<PathBuf, CcError> {
    for e in std::fs::read_dir(repo_dir)?.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if n.contains("cookiecutter") && n.contains("{{") && n.contains("}}") {
            return Ok(repo_dir.join(n));
        }
    }
    Err(CcError::Other(String::new()))
}

/// `generate_files`: renders the template dir of `repo_dir` into `output_dir`.
fn generate_files(repo_dir: &Path, context: &Value, output_dir: &Path) -> Result<PathBuf, CcError> {
    let template_dir = find_template(repo_dir)?;
    let env = environment(Some(template_dir.clone()));
    let cc = context["cookiecutter"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let unrendered = template_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let rendered = render(&env, &unrendered, context).map_err(|e| {
        render_err(
            &format!("Unable to create project directory '{unrendered}'"),
            e,
        )
    })?;
    if rendered.is_empty() {
        return Err(CcError::Other("Error: directory name is empty".into()));
    }
    // os.path.normpath(os.path.join(output_dir, dir_name)), as upstream prints it.
    let project: PathBuf = output_dir
        .join(&rendered)
        .components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .collect();
    if project.exists() {
        return Err(CcError::Other(format!(
            "Error: \"{}\" directory already exists",
            project.display()
        )));
    }
    std::fs::create_dir_all(&project)?;
    let project = std::path::absolute(&project)?;
    let result = walk(&env, &template_dir, Path::new(""), &project, context, &cc);
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&project);
    }
    result?;
    Ok(project)
}

fn walk(
    env: &minijinja::Environment,
    template_dir: &Path,
    rel: &Path,
    project: &Path,
    context: &Value,
    cc: &Map<String, Value>,
) -> Result<(), CcError> {
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for e in std::fs::read_dir(template_dir.join(rel))?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if e.path().is_dir() {
            dirs.push(name);
        } else {
            files.push(name);
        }
    }
    dirs.sort();
    files.sort();
    let rel_s = |n: &str| {
        let p = rel.join(n);
        p.to_string_lossy().into_owned()
    };
    for d in &dirs {
        let r = rel_s(d);
        if copy_only(&r, cc) {
            let out = render(env, &project.join(&r).to_string_lossy(), context)
                .map_err(|e| render_err(&format!("Unable to create directory '{r}'"), e))?;
            let out = PathBuf::from(out);
            if out.is_dir() {
                std::fs::remove_dir_all(&out)?;
            }
            copy_tree(&template_dir.join(&r), &out)?;
            continue;
        }
        let out = render(env, &project.join(&r).to_string_lossy(), context)
            .map_err(|e| render_err(&format!("Unable to create directory '{r}'"), e))?;
        let out = PathBuf::from(out);
        if out.exists() {
            return Err(CcError::Other(format!(
                "Error: \"{}\" directory already exists",
                out.display()
            )));
        }
        std::fs::create_dir_all(&out)?;
    }
    for f in &files {
        let r = rel_s(f);
        let infile = template_dir.join(&r);
        let out_name = render(env, &r, context)
            .map_err(|e| render_err(&format!("Unable to create file '{r}'"), e))?;
        let outfile = project.join(&out_name);
        if copy_only(&r, cc) {
            std::fs::copy(&infile, &outfile)?;
            copy_mode(&infile, &outfile)?;
            continue;
        }
        if outfile.is_dir() {
            continue;
        }
        let bytes = std::fs::read(&infile)?;
        if is_binary(&bytes) {
            std::fs::copy(&infile, &outfile)?;
            copy_mode(&infile, &outfile)?;
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let crlf = text
            .find('\n')
            .is_some_and(|i| i > 0 && text.as_bytes()[i - 1] == b'\r');
        let src = text.replace("\r\n", "\n");
        let mut out = render(env, &src, context)
            .map_err(|e| render_err(&format!("Unable to create file '{r}'"), e))?;
        if let Some(nl) = cc.get("_new_lines").and_then(Value::as_str) {
            out = out.replace('\n', nl);
        } else if crlf {
            out = out.replace('\n', "\r\n");
        }
        std::fs::write(&outfile, out)?;
        copy_mode(&infile, &outfile)?;
    }
    for d in &dirs {
        let r = rel_s(d);
        if !copy_only(&r, cc) {
            walk(env, template_dir, &rel.join(d), project, context, cc)?;
        }
    }
    Ok(())
}

/// `cookiecutter.main.cookiecutter`: returns the generated project directory.
pub fn cookiecutter(opts: &Options) -> Result<PathBuf, CcError> {
    let (repo_dir, cleanup) = determine_repo_dir(&opts.template, opts.no_input)?;
    let result = generate(opts, &repo_dir);
    if cleanup {
        if let Some(base) = repo_dir.parent() {
            let _ = std::fs::remove_dir_all(base);
        }
    }
    result
}

fn generate(opts: &Options, repo_dir: &Path) -> Result<PathBuf, CcError> {
    let hooks = repo_dir.join("hooks");
    if let Ok(rd) = std::fs::read_dir(&hooks) {
        if let Some(h) = rd.flatten().find(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            ["pre_prompt", "pre_gen_project", "post_gen_project"]
                .iter()
                .any(|p| n.split('.').next() == Some(p) && !n.ends_with('~'))
        }) {
            return Err(CcError::Hooks(format!(
                "Cannot run the template hook {}: this SAM CLI installation has no Python interpreter available to run it. To unblock, either re-install SAM CLI from pip, or remove the hook from the template.",
                h.file_name().to_string_lossy()
            )));
        }
    }
    let context_file = repo_dir.join("cookiecutter.json");
    let text = std::fs::read_to_string(&context_file)?;
    let mut obj: Map<String, Value> = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(m)) => m,
        Ok(_) => Map::new(),
        Err(e) => {
            return Err(CcError::Other(format!(
                "JSON decoding error while loading '{}'. Decoding error details: '{e}'",
                std::path::absolute(&context_file)?.display()
            )))
        }
    };
    if let Some(extra) = &opts.extra_context {
        apply_overwrites(&mut obj, extra, false)?;
    }
    if obj.contains_key("template") || obj.contains_key("templates") {
        return Err(CcError::Unsupported("Nested cookiecutter templates".into()));
    }
    let private: Map<String, Value> = obj
        .iter()
        .filter(|(k, _)| !k.starts_with('_'))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mut cc = obj.clone();
    if !obj.is_empty() {
        let answered = prompt_for_config(&mut obj, opts.no_input)?;
        cc.remove("__prompts__");
        for (k, v) in answered {
            cc.insert(k, v);
        }
    }
    cc.insert("_template".into(), Value::String(opts.template.clone()));
    cc.insert(
        "_output_dir".into(),
        Value::String(std::path::absolute(&opts.output_dir)?.display().to_string()),
    );
    cc.insert(
        "_repo_dir".into(),
        Value::String(repo_dir.display().to_string()),
    );
    cc.insert("_checkout".into(), Value::Null);
    let context = serde_json::json!({"cookiecutter": cc, "_cookiecutter": private});
    let template_name = std::path::absolute(repo_dir)?
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let replay_dir = home().join(".cookiecutter_replay");
    std::fs::create_dir_all(&replay_dir)?;
    let suffix = if template_name.ends_with(".json") {
        ""
    } else {
        ".json"
    };
    std::fs::write(
        replay_dir.join(format!("{template_name}{suffix}")),
        serde_json::to_string_pretty(&context).unwrap_or_default(),
    )?;
    generate_files(repo_dir, &context, &opts.output_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnmatch_like_python() {
        assert!(fnmatch(".gitignore", ".gitignore"));
        assert!(fnmatch("a/b/c.txt", "*.txt"));
        assert!(fnmatch("x1", "x[0-9]"));
        assert!(!fnmatch("x1", "x[!0-9]"));
        assert!(!fnmatch("ab", "a"));
    }

    #[test]
    fn renders_template_dir_with_copy_only_and_defaults() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("tpl");
        let proj = repo.join("{{cookiecutter.project_name}}");
        std::fs::create_dir_all(proj.join("{{cookiecutter.pkg}}")).unwrap();
        std::fs::write(
            repo.join("cookiecutter.json"),
            r#"{"project_name": "My App", "pkg": "{{ cookiecutter.project_name.lower().replace(' ', '_') }}", "arch": {"value": ["x86_64"]}, "_copy_without_render": ["raw.txt"]}"#,
        )
        .unwrap();
        std::fs::write(
            proj.join("{{cookiecutter.pkg}}/a.txt"),
            "{{ cookiecutter.pkg }}\n{%- for a in cookiecutter.arch.value %}\n- {{a}}{%- endfor %}\n",
        )
        .unwrap();
        std::fs::write(proj.join("raw.txt"), "{{ not rendered }}").unwrap();
        let out = t.path().join("out");
        let mut extra = Map::new();
        extra.insert("project_name".into(), Value::String("Demo Proj".into()));
        let dir = cookiecutter(&Options {
            template: repo.display().to_string(),
            output_dir: out.clone(),
            no_input: true,
            extra_context: Some(extra),
        })
        .unwrap();
        assert_eq!(dir, out.join("Demo Proj"));
        assert_eq!(
            std::fs::read_to_string(dir.join("demo_proj/a.txt")).unwrap(),
            "demo_proj\n- x86_64\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("raw.txt")).unwrap(),
            "{{ not rendered }}"
        );
        let again = cookiecutter(&Options {
            template: repo.display().to_string(),
            output_dir: out.clone(),
            no_input: true,
            extra_context: None,
        });
        assert!(again.is_ok(), "different name: My App");
        let err = cookiecutter(&Options {
            template: repo.display().to_string(),
            output_dir: out,
            no_input: true,
            extra_context: None,
        })
        .unwrap_err();
        assert!(err.to_string().ends_with("directory already exists"));
    }
}
