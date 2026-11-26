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
    /// `overwrite_if_exists`: an existing project dir (or sub dir) is reused, files in it are
    /// overwritten, and it is not deleted on a render error.
    pub overwrite_if_exists: bool,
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

/// Name prefix of every temp dir this port creates. Clean-up deletes nothing else.
pub const OWNED_TEMP_PREFIX: &str = "sam-rs-cc-";

/// The temp dirs this process created with [`owned_tempdir`] (canonical paths) and has not
/// removed yet. [`remove_owned_tempdir`] deletes only a path on this list.
static OWNED_TEMPS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// A fresh, uniquely named temp dir (`<parent or $TMPDIR>/sam-rs-cc-XXXXXX`), registered as
/// owned by this run so that clean-up may later remove it.
fn owned_tempdir(parent: Option<&Path>) -> Result<PathBuf, CcError> {
    let b = {
        let mut b = tempfile::Builder::new();
        b.prefix(OWNED_TEMP_PREFIX);
        match parent {
            Some(p) => b.tempdir_in(p)?,
            None => b.tempdir()?,
        }
    };
    let dir = std::fs::canonicalize(b.keep())?;
    OWNED_TEMPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(dir.clone());
    Ok(dir)
}

/// Deletes `path` only if it is a real directory (not a symlink) that this process created
/// with [`owned_tempdir`]: its canonical path is on the owned list and its name has
/// [`OWNED_TEMP_PREFIX`]. Anything else is refused, so a crafted template location can never
/// steer clean-up at `$TMPDIR`, `$HOME` or any other directory sam-rs did not create.
pub fn remove_owned_tempdir(path: &Path) -> Result<(), CcError> {
    let refuse = |why: &str| {
        Err(CcError::Other(format!(
            "sam-rs refused to delete {}: {why}",
            path.display()
        )))
    };
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
        Ok(m) if !m.file_type().is_dir() => return refuse("it is not a directory"),
        Ok(_) => {}
    }
    let canon = std::fs::canonicalize(path)?;
    if !canon
        .file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with(OWNED_TEMP_PREFIX))
    {
        return refuse("it is not a temp dir sam-rs created");
    }
    let mut owned = OWNED_TEMPS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(i) = owned.iter().position(|p| *p == canon) else {
        return refuse("it is not a temp dir sam-rs created in this run");
    };
    std::fs::remove_dir_all(&canon)?;
    owned.remove(i);
    Ok(())
}

/// A downloaded template: `dir` is the repo dir; `owned`, when set, is the run-owned temp dir
/// holding it, removed (through [`remove_owned_tempdir`]) when this value is dropped.
#[derive(Debug)]
pub struct Fetched {
    pub dir: PathBuf,
    owned: Option<PathBuf>,
}

impl Fetched {
    fn kept(dir: PathBuf) -> Self {
        Fetched { dir, owned: None }
    }
}

impl Drop for Fetched {
    fn drop(&mut self) {
        if let Some(o) = self.owned.take() {
            let _ = remove_owned_tempdir(&o);
        }
    }
}

/// The clone dir name `vcs.clone` derives from a repo URL (its last path segment without
/// `.git`). sam-rs divergence: a name that is empty, `.`, `..` or not a single path
/// component is refused. Upstream cookiecutter joins it as-is, so `https://github.com/..`
/// names `~/.cookiecutters/..` = `$HOME`, which it then deletes (`prompt_and_delete`).
pub fn clone_dir_name(url: &str) -> Result<String, CcError> {
    let url = url.trim_end_matches('/');
    let last = url.rsplit('/').next().unwrap_or(url);
    let last = last.rsplit(':').next().unwrap_or(last);
    let name = last.split(".git").next().unwrap_or(last);
    let single = matches!(
        Path::new(name).components().collect::<Vec<_>>().as_slice(),
        [std::path::Component::Normal(_)]
    );
    if !single || name.contains(['/', '\\', '\0']) {
        return Err(CcError::Other(format!(
            "The repository URL {url} does not end in a usable directory name ('{name}'); sam-rs refuses to clone it"
        )));
    }
    Ok(name.to_owned())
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

/// `vcs.clone`: clones a git repo into `clone_to_dir/<name>` and returns the repo dir.
///
/// sam-rs divergence (never delete what this run did not create): when `clone_to_dir/<name>`
/// already exists, upstream deletes it and clones again in its place (without asking when
/// `no_input`, else after `prompt_and_delete`'s question). sam-rs asks the same question but
/// leaves the existing dir untouched: "re-download" clones into a run-owned temp dir under
/// `clone_to_dir`, which is removed after the run. The repo name is checked first
/// ([`clone_dir_name`]).
pub fn vcs_clone(repo_url: &str, clone_to_dir: &Path, no_input: bool) -> Result<Fetched, CcError> {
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
    let name = clone_dir_name(&url)?;
    let repo_dir = clone_to_dir.join(&name);
    let mut fetched = Fetched::kept(repo_dir.clone());
    let clone_in = if repo_dir.symlink_metadata().is_ok() {
        if !prompt_redownload(&repo_dir, no_input)? {
            return Ok(fetched);
        }
        let tmp = owned_tempdir(Some(clone_to_dir))?;
        fetched = Fetched {
            dir: tmp.join(&name),
            owned: Some(tmp.clone()),
        };
        tmp
    } else {
        clone_to_dir.to_path_buf()
    };
    {
        let out = std::process::Command::new("git")
            .args(["clone", &url])
            .current_dir(&clone_in)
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
    Ok(fetched)
}

fn which(exe: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p)
            .map(|d| d.join(exe))
            .find(|c| c.is_file())
    })
}

/// `prompt_and_delete`'s questions: `true` = download again, `false` = re-use `path`.
/// Nothing is deleted here (see [`vcs_clone`]).
fn prompt_redownload(path: &Path, no_input: bool) -> Result<bool, CcError> {
    let ok = no_input
        || read_yes_no(
            &format!(
                "You've downloaded {} before. Is it okay to delete and re-download it?",
                path.display()
            ),
            true,
        )?;
    if ok {
        return Ok(true);
    }
    if read_yes_no("Do you want to re-use the existing version?", true)? {
        return Ok(false);
    }
    std::process::exit(0);
}

/// Python `ZipFile._extract_member`'s name sanitising: drops empty, `.` and `..` components
/// (so leading `/` and `../` go). `None` when nothing is left (the entry is the base itself).
fn sanitize_zip_name(name: &str) -> Option<PathBuf> {
    let kept: PathBuf = name
        .split('/')
        .filter(|c| !c.is_empty() && *c != "." && *c != "..")
        .collect();
    (!kept.as_os_str().is_empty()).then_some(kept)
}

/// `ZipFile.extractall(base)`: every entry under its sanitised name, inside `base` only. Like
/// Python, no file modes or symlinks are restored (a symlink entry becomes a file holding the
/// link text). The archive is trusted no further than that: a name is joined only after
/// sanitising, and every parent is created by this function.
fn extract_all<R: std::io::Read + std::io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    base: &Path,
) -> Result<(), CcError> {
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| CcError::Other(e.to_string()))?;
        let raw = entry.name().to_owned();
        let Some(rel) = sanitize_zip_name(&raw) else {
            continue;
        };
        let target = base.join(&rel);
        if raw.ends_with('/') {
            std::fs::create_dir_all(&target)?;
            continue;
        }
        if let Some(p) = target.parent() {
            std::fs::create_dir_all(p)?;
        }
        // No symlink can be in the way: this function never creates one.
        let mut out = std::fs::File::create(&target)?;
        std::io::copy(&mut entry, &mut out).map_err(|e| CcError::Other(e.to_string()))?;
    }
    Ok(())
}

/// `zipfile.unzip` for a local zip: extracts into a run-owned temp dir and returns the
/// top-level dir (`<base>/<first entry>`) with `base` as the owned dir to clean up.
pub fn unzip(zip_uri: &str) -> Result<Fetched, CcError> {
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
    // Python's `str(FileNotFoundError)` names the file.
    let file = std::fs::File::open(&zip_path)
        .map_err(|e| CcError::Other(format!("{}: '{}'", py_os_error(&e), zip_path.display())))?;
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
    let base = owned_tempdir(None)?;
    // From here on `fetched` owns `base`: an error below still removes it.
    let mut fetched = Fetched {
        dir: base.clone(),
        owned: Some(base.clone()),
    };
    extract_all(&mut archive, &base)?;
    // `os.path.join(unzip_base, first[:-1])`, sanitised like the entries: `./` (or `/`) is
    // `base` itself, never its parent.
    if let Some(rel) = sanitize_zip_name(&first) {
        fetched.dir = base.join(rel);
    }
    Ok(fetched)
}

/// `determine_repo_dir`: the repo dir (and, for a zip, the run-owned temp dir to clean up).
pub fn determine_repo_dir(template: &str, no_input: bool) -> Result<Fetched, CcError> {
    let template = expand_abbreviations(template);
    let clone_to = home().join(".cookiecutters");
    let candidates = if is_zip_file(&template) {
        std::fs::create_dir_all(&clone_to)?;
        vec![unzip(&template)?]
    } else if is_repo_url(&template) {
        vec![vcs_clone(&template, &clone_to, no_input)?]
    } else {
        vec![
            Fetched::kept(PathBuf::from(&template)),
            Fetched::kept(clone_to.join(&template)),
        ]
    };
    let list: Vec<String> = candidates
        .iter()
        .map(|c| c.dir.display().to_string())
        .collect();
    for c in candidates {
        if c.dir.is_dir() && c.dir.join("cookiecutter.json").is_file() {
            return Ok(c);
        }
    }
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
    // Jinja2 prints a value with Python's `str()`: `['a', 'b']`, `{'k': 1}`, `True`, `None`.
    // shortcut: a tuple (`|dictsort` items) prints as a list here; upgrade if a template
    // renders one directly.
    env.set_formatter(|out, state, value| {
        use minijinja::value::ValueKind;
        match value.kind() {
            ValueKind::Seq | ValueKind::Map | ValueKind::Bool | ValueKind::None => {
                let v = serde_json::to_value(value).unwrap_or(Value::Null);
                out.write_str(&py_repr(&v))?;
                Ok(())
            }
            _ => minijinja::escape_formatter(out, state, value),
        }
    });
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

/// A template entry, classified without following a symlink out of the template.
enum Entry {
    Dir,
    /// A symlink to a directory: `os.walk` (followlinks=False) lists it with the dirs but
    /// does not descend into it.
    LinkedDir,
    File,
}

/// Errors unless `p` resolves inside `root` (the canonical repo dir).
fn check_inside(root: &Path, p: &Path) -> Result<(), CcError> {
    match std::fs::canonicalize(p) {
        Ok(c) if c.starts_with(root) => Ok(()),
        // A broken link: reading it fails later with the OS error, as in Python.
        Err(_) => Ok(()),
        Ok(_) => Err(CcError::Other(format!(
            "sam-rs does not copy {}: it is a symlink to a path outside the template",
            p.display()
        ))),
    }
}

/// sam-rs divergence: a symlinked file whose target is outside the template is refused
/// (Python reads through it, so a template could copy e.g. `~/.ssh/id_rsa` into the project).
fn classify(root: &Path, p: &Path) -> Result<Entry, CcError> {
    let ft = std::fs::symlink_metadata(p)?.file_type();
    if ft.is_dir() {
        return Ok(Entry::Dir);
    }
    if ft.is_symlink() {
        if std::fs::metadata(p).is_ok_and(|m| m.is_dir()) {
            return Ok(Entry::LinkedDir);
        }
        check_inside(root, p)?;
    }
    Ok(Entry::File)
}

/// `shutil.copytree(src, dst)` (symlinks=False: links are copied as what they point to),
/// refusing any link that leads outside the template.
fn copy_tree(root: &Path, from: &Path, to: &Path) -> Result<(), CcError> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let t = to.join(e.file_name());
        match classify(root, &e.path())? {
            Entry::Dir => copy_tree(root, &e.path(), &t)?,
            Entry::LinkedDir => {
                check_inside(root, &e.path())?;
                copy_tree(root, &e.path(), &t)?;
            }
            Entry::File => {
                std::fs::copy(e.path(), &t)?;
            }
        }
    }
    Ok(())
}

/// `path` lexically inside `project` (and not `project` itself): the only places
/// `generate_files` may delete, since it created `project` in this run.
fn strictly_inside(project: &Path, path: &Path) -> bool {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out != project && out.starts_with(project)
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

/// `make_sure_path_exists`'s `OSError`.
fn unable_to_create(p: &Path) -> CcError {
    CcError::Other(format!("Unable to create directory at {}", p.display()))
}

/// `generate_files`: renders the template dir of `repo_dir` into `output_dir`.
fn generate_files(
    repo_dir: &Path,
    context: &Value,
    output_dir: &Path,
    overwrite: bool,
) -> Result<PathBuf, CcError> {
    let template_dir = find_template(repo_dir)?;
    // Symlinks may not lead out of the repo dir (H3); the template dir itself included.
    let root = std::fs::canonicalize(repo_dir)?;
    check_inside(&root, &template_dir)?;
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
    let existed = project.exists();
    if existed && !overwrite {
        return Err(CcError::Other(format!(
            "Error: \"{}\" directory already exists",
            project.display()
        )));
    }
    std::fs::create_dir_all(&project).map_err(|_| unable_to_create(&project))?;
    let project = std::path::absolute(&project)?;
    let result = walk(
        &env,
        &root,
        &template_dir,
        Path::new(""),
        &project,
        context,
        &cc,
        overwrite,
    );
    // `delete_project_on_failure`: only a project dir this run created.
    if result.is_err() && !existed {
        let _ = std::fs::remove_dir_all(&project);
    }
    result?;
    Ok(project)
}

#[allow(clippy::too_many_arguments)]
fn walk(
    env: &minijinja::Environment,
    root: &Path,
    template_dir: &Path,
    rel: &Path,
    project: &Path,
    context: &Value,
    cc: &Map<String, Value>,
    overwrite: bool,
) -> Result<(), CcError> {
    let mut dirs = Vec::new();
    let mut linked = std::collections::HashSet::new();
    let mut files = Vec::new();
    for e in std::fs::read_dir(template_dir.join(rel))?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        match classify(root, &e.path())? {
            Entry::Dir => dirs.push(name),
            Entry::LinkedDir => {
                linked.insert(name.clone());
                dirs.push(name);
            }
            Entry::File => files.push(name),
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
                // Only ever inside the project dir this run created.
                if !strictly_inside(project, &out) {
                    return Err(CcError::Other(format!(
                        "sam-rs refused to replace {}: it is outside the generated project",
                        out.display()
                    )));
                }
                std::fs::remove_dir_all(&out)?;
            }
            let indir = template_dir.join(&r);
            if linked.contains(d) {
                check_inside(root, &indir)?;
            }
            copy_tree(root, &indir, &out)?;
            continue;
        }
        let out = render(env, &project.join(&r).to_string_lossy(), context)
            .map_err(|e| render_err(&format!("Unable to create directory '{r}'"), e))?;
        let out = PathBuf::from(out);
        if out.exists() && !overwrite {
            return Err(CcError::Other(format!(
                "Error: \"{}\" directory already exists",
                out.display()
            )));
        }
        std::fs::create_dir_all(&out).map_err(|_| unable_to_create(&out))?;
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
        // os.walk(followlinks=False): a linked dir is created above, never descended into.
        if !copy_only(&r, cc) && !linked.contains(d) {
            walk(
                env,
                root,
                template_dir,
                &rel.join(d),
                project,
                context,
                cc,
                overwrite,
            )?;
        }
    }
    Ok(())
}

/// `cookiecutter.main.cookiecutter`: returns the generated project directory.
pub fn cookiecutter(opts: &Options) -> Result<PathBuf, CcError> {
    let fetched = determine_repo_dir(&opts.template, opts.no_input)?;
    // Dropping `fetched` removes a zip's run-owned temp dir, and nothing else.
    generate(opts, &fetched.dir)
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
    // `_extensions` load Python Jinja2 extensions (StrictEnvironment): refused loudly rather
    // than ignored (listed in `commands::REFUSED_MODES`).
    if obj
        .get("_extensions")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return Err(CcError::Unsupported(
            "Jinja2 extensions in a template's `_extensions`".into(),
        ));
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
    generate_files(
        repo_dir,
        &context,
        &opts.output_dir,
        opts.overwrite_if_exists,
    )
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
}
