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
//! `~/.cookiecutter_replay/<name>.json`, interactive prompts in rich's plain-text form,
//! template hooks (`hooks`), nested templates (`templates` / `template`), the default Jinja2
//! extensions and `_extensions` checks ([`ext`]), `_jinja2_env_vars`, Mercurial (`hg`
//! executable), http(s) zip URLs, and Python's `json` decode error text ([`pyjson_err`]).
//!
//! Hooks: like SAM CLI's PyInstaller bundle (`samcli/lib/utils/template_hooks.py`), which has
//! no Python interpreter either, a `.py` hook is refused with upstream's
//! `UnsupportedTemplateHookError` text ([`CcError::Hooks`]); any other hook (shell scripts)
//! runs, as upstream.
//!
//! shortcut: not covered are password-protected zips, replay mode and `~/.cookiecutterrc` /
//! `COOKIECUTTER_CONFIG` (sam never passes them); upgrade when a caller needs one.

use crate::commands::common::abspath;
use std::io::BufRead;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

pub mod ext;
mod hooks;
pub mod pyjson_err;
mod slug_tables;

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
    /// End of input at a prompt (click/rich `Abort`).
    Aborted,
    /// A template's own Python Jinja2 extension: sam-rs has no Python runtime by design, so
    /// it fails like a failed extension load upstream (`UnknownExtension`, exit 1).
    PythonExtension(String),
    /// A Python `TypeError` (e.g. a bad `_jinja2_env_vars` key), which `sam init` swallows.
    TypeError(String),
}

impl std::fmt::Display for CcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CcError::RepositoryNotFound(m)
            | CcError::Other(m)
            | CcError::Hooks(m)
            | CcError::PythonExtension(m)
            | CcError::TypeError(m) => f.write_str(m),
            CcError::UnknownRepoType => f.write_str(""),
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
/// with `owned_tempdir`: its canonical path is on the owned list and its name has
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

    /// `<fresh run-owned temp dir>/<sub>` (created), removed with the temp dir when dropped.
    pub fn temp_with(sub: &str) -> Result<Self, CcError> {
        let base = owned_tempdir(None)?;
        let f = Fetched {
            dir: base.join(sub),
            owned: Some(base),
        };
        std::fs::create_dir_all(&f.dir)?;
        Ok(f)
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
    repo_dir_name(url, "git")
}

/// [`clone_dir_name`] for a repo type: git strips the `host:` part and `.git`; hg keeps the
/// last path segment as it is.
fn repo_dir_name(url: &str, repo_type: &str) -> Result<String, CcError> {
    let url = url.trim_end_matches('/');
    let last = url.rsplit('/').next().unwrap_or(url);
    let name = if repo_type == "hg" {
        last
    } else {
        let last = last.rsplit(':').next().unwrap_or(last);
        last.split(".git").next().unwrap_or(last)
    };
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
    if which(repo_type).is_none() {
        return Err(CcError::Other(format!("'{repo_type}' is not installed.")));
    }
    let url = url.trim_end_matches('/').to_owned();
    let name = repo_dir_name(&url, repo_type)?;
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
        // `--` for git, so the URL is never read as an option (r24 F20). Not for hg: Mercurial
        // takes it too, but upstream runs `hg clone <url>` and the M2 fake hg expects that argv.
        let mut clone = std::process::Command::new(repo_type);
        clone.arg("clone");
        if repo_type == "git" {
            clone.arg("--");
        }
        let out = clone
            .arg(&url)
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
                "Command '['{repo_type}', 'clone', '{url}']' returned non-zero exit status {}.",
                out.status.code().unwrap_or(1)
            )));
        }
    }
    Ok(fetched)
}

/// `shutil.which`: an executable regular file on PATH.
fn which(exe: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p).map(|d| d.join(exe)).find(|c| {
            std::fs::metadata(c).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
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
pub(crate) fn sanitize_zip_name(name: &str) -> Option<PathBuf> {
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
        let raw = sam_common::zip_name::decode(entry.name_raw(), entry.flags().as_u16());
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

/// `requests.get(url, timeout=100)`'s body: redirects followed (up to 30, as requests), the
/// status not checked (as upstream). http and https (rustls, native roots).
fn http_get(url: &str) -> Result<Vec<u8>, CcError> {
    use http_body_util::BodyExt;
    let fail = |e: String| CcError::Other(format!("Unable to download {url}: {e}"));
    let fut = async {
        let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_provider_and_native_roots(provider)
            .map_err(|e| e.to_string())?
            .https_or_http()
            .enable_http1()
            .build();
        let client: hyper_util::client::legacy::Client<_, http_body_util::Empty<bytes::Bytes>> =
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .build(https);
        let mut target = url.to_owned();
        for _ in 0..=30 {
            let uri: hyper::Uri = target
                .parse()
                .map_err(|e: hyper::http::uri::InvalidUri| e.to_string())?;
            let resp = client.get(uri.clone()).await.map_err(|e| {
                let mut msg = e.to_string();
                let mut src = std::error::Error::source(&e);
                while let Some(s) = src {
                    msg = format!("{msg}: {s}");
                    src = s.source();
                }
                msg
            })?;
            if resp.status().is_redirection() {
                if let Some(loc) = resp.headers().get(hyper::header::LOCATION) {
                    let loc = loc.to_str().map_err(|e| e.to_string())?;
                    target = if loc.contains("://") {
                        loc.to_owned()
                    } else {
                        let base = format!(
                            "{}://{}",
                            uri.scheme_str().unwrap_or("http"),
                            uri.authority().map_or("", |a| a.as_str())
                        );
                        format!("{base}{loc}")
                    };
                    continue;
                }
            }
            let body = resp
                .into_body()
                .collect()
                .await
                .map_err(|e| e.to_string())?;
            return Ok(body.to_bytes().to_vec());
        }
        Err("Exceeded 30 redirects.".to_owned())
    };
    let timed = async {
        tokio::time::timeout(std::time::Duration::from_secs(100), fut)
            .await
            .map_err(|_| "Read timed out. (read timeout=100)".to_owned())?
    };
    // Upstream lets requests' ConnectionError escape with a traceback; sam-rs reports it.
    match tokio::runtime::Handle::try_current() {
        Ok(h) => tokio::task::block_in_place(|| h.block_on(timed)),
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(timed),
    }
    .map_err(fail)
}

/// The zip a URL names, downloaded as `zipfile.unzip` does to `clone_to/<last segment>`.
/// sam-rs divergence (never delete what this run did not create, as in [`vcs_clone`]): an
/// earlier download is kept; "re-download" writes into a run-owned temp dir instead.
fn download_zip(
    url: &str,
    clone_to: &Path,
    no_input: bool,
) -> Result<(PathBuf, Option<PathBuf>), CcError> {
    let identifier = url.rsplit_once('/').map_or(url, |(_, i)| i);
    let single = matches!(
        Path::new(identifier)
            .components()
            .collect::<Vec<_>>()
            .as_slice(),
        [std::path::Component::Normal(_)]
    );
    if !single {
        return Err(CcError::Other(format!(
            "The zip URL {url} does not end in a usable file name ('{identifier}'); sam-rs refuses to download it"
        )));
    }
    std::fs::create_dir_all(clone_to).map_err(|_| unable_to_create(clone_to))?;
    let zip_path = clone_to.join(identifier);
    let (target, owned) = if zip_path.symlink_metadata().is_ok() {
        if !prompt_redownload(&zip_path, no_input)? {
            return Ok((zip_path, None));
        }
        let tmp = owned_tempdir(Some(clone_to))?;
        (tmp.join(identifier), Some(tmp))
    } else {
        (zip_path, None)
    };
    let body = http_get(url);
    let body = match body {
        Ok(b) => b,
        Err(e) => {
            if let Some(o) = &owned {
                let _ = remove_owned_tempdir(o);
            }
            return Err(e);
        }
    };
    std::fs::write(&target, body)?;
    Ok((target, owned))
}

/// `zipfile.unzip`: extracts a local zip, or one downloaded from an http(s) URL into
/// `clone_to`, into a run-owned temp dir and returns the top-level dir (`<base>/<first
/// entry>`) with `base` as the owned dir to clean up.
pub fn unzip_from(zip_uri: &str, clone_to: &Path, no_input: bool) -> Result<Fetched, CcError> {
    let (zip_path, download_dir) = if is_repo_url(zip_uri) {
        download_zip(zip_uri, clone_to, no_input)?
    } else {
        (std::path::absolute(zip_uri)?, None)
    };
    // A re-download's temp dir goes when this value is dropped.
    let _download = download_dir.map(|d| Fetched {
        dir: d.clone(),
        owned: Some(d),
    });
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
    let first = archive
        .by_index_data(0)
        .map(|e| sam_common::zip_name::decode(e.name_raw(), e.flags().as_u16()))
        .unwrap_or_default();
    if !first.ends_with('/') {
        return Err(CcError::Other(format!(
            "Zip repository {zip_uri} does not include a top-level directory"
        )));
    }
    // sam-rs divergence: a top-level dir that is not a plain relative path (`./`, `../top/`,
    // `/top/`) is refused; upstream fails on it with an OS error or a traceback.
    let top = &first[..first.len() - 1];
    if sanitize_zip_name(&first).is_none_or(|s| s != Path::new(top)) {
        return Err(CcError::Other(format!(
            "Zip repository {zip_uri} has an unusable top-level directory '{first}'; sam-rs refuses to extract it"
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
        vec![unzip_from(&template, &clone_to, no_input)?]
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

/// `_jinja2_env_vars` (keyword arguments of `StrictEnvironment`), as minijinja settings.
/// Keys Jinja2 rejects make Python raise `TypeError` ([`CcError::TypeError`]).
fn apply_env_vars(
    env: &mut minijinja::Environment<'static>,
    cc: &Map<String, Value>,
) -> Result<(), CcError> {
    let Some(vars) = cc.get("_jinja2_env_vars").and_then(Value::as_object) else {
        return Ok(());
    };
    let mut syntax = minijinja::syntax::SyntaxConfig::builder();
    let mut custom = false;
    let s = |v: &Value| py_str(v);
    for (k, v) in vars {
        match k.as_str() {
            "block_start_string" | "block_end_string" | "variable_start_string"
            | "variable_end_string" | "comment_start_string" | "comment_end_string" => {
                custom = true;
            }
            "line_statement_prefix" => {
                custom = true;
                syntax.line_statement_prefix(s(v));
            }
            "line_comment_prefix" => {
                custom = true;
                syntax.line_comment_prefix(s(v));
            }
            "trim_blocks" => env.set_trim_blocks(truthy(v)),
            "lstrip_blocks" => env.set_lstrip_blocks(truthy(v)),
            "autoescape" => {
                let on = truthy(v);
                env.set_auto_escape_callback(move |_| {
                    if on {
                        minijinja::AutoEscape::Html
                    } else {
                        minijinja::AutoEscape::None
                    }
                });
            }
            // Cache and optimizer switches change nothing in the output.
            "optimized" | "cache_size" | "auto_reload" | "newline_sequence" | "enable_async" => {}
            "keep_trailing_newline" => {
                return Err(CcError::TypeError(
                    "jinja2.environment.Environment() got multiple values for keyword argument 'keep_trailing_newline'".into(),
                ))
            }
            "extensions" => {
                return Err(CcError::TypeError(
                    "jinja2.environment.Environment() got multiple values for keyword argument 'extensions'".into(),
                ))
            }
            // These take Python objects; from JSON they are strings, which Jinja2 fails on with
            // a TypeError (swallowed by `sam init`).
            "undefined" | "finalize" | "loader" | "bytecode_cache" => {
                return Err(CcError::TypeError(format!(
                    "'str' object is not callable (`_jinja2_env_vars` key `{k}`)"
                )))
            }
            other => {
                return Err(CcError::TypeError(format!(
                    "Environment.__init__() got an unexpected keyword argument '{other}'"
                )))
            }
        }
    }
    if custom {
        let get = |k: &str, d: &str| vars.get(k).map_or_else(|| d.to_owned(), s);
        syntax.block_delimiters(
            get("block_start_string", "{%"),
            get("block_end_string", "%}"),
        );
        syntax.variable_delimiters(
            get("variable_start_string", "{{"),
            get("variable_end_string", "}}"),
        );
        syntax.comment_delimiters(
            get("comment_start_string", "{#"),
            get("comment_end_string", "#}"),
        );
        let cfg = syntax
            .build()
            .map_err(|e| CcError::Other(format!("Invalid _jinja2_env_vars: {e}")))?;
        env.set_syntax(cfg);
    }
    Ok(())
}

/// Python truthiness of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

/// `newline_sequence` from `_jinja2_env_vars` (`\n` by default).
fn newline_sequence(cc: &Map<String, Value>) -> Option<String> {
    cc.get("_jinja2_env_vars")?
        .get("newline_sequence")?
        .as_str()
        .filter(|s| *s != "\n")
        .map(str::to_owned)
}

/// The `_extensions` list of the context, as `str()`s.
fn extensions_of(cc: &Map<String, Value>) -> Vec<String> {
    cc.get("_extensions")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(py_str).collect())
        .unwrap_or_default()
}

/// `create_env_with_context`: the Jinja2 environment cookiecutter uses (`StrictEnvironment`,
/// keep_trailing_newline, the default extensions, `_extensions` checked, `_jinja2_env_vars`
/// applied). `cc` is `context['cookiecutter']`.
fn environment(
    template_dir: Option<PathBuf>,
    cc: &Map<String, Value>,
    repo_dir: &Path,
) -> Result<Env, CcError> {
    ext::check_extensions(&extensions_of(cc), repo_dir)?;
    let mut env = minijinja::Environment::new();
    env.set_undefined_behavior(minijinja::UndefinedBehavior::Strict);
    env.set_keep_trailing_newline(true);
    env.set_unknown_method_callback(minijinja_contrib::pycompat::unknown_method_callback);
    ext::install(&mut env);
    apply_env_vars(&mut env, cc)?;
    let newline = newline_sequence(cc);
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
        // FileSystemLoader(['.', '../templates']) relative to the template dir. Jinja2's
        // `split_template_path` refuses `..`; sam-rs also refuses a file that resolves
        // (through a symlink) outside the repo dir, the same rule as H3.
        let root = std::fs::canonicalize(repo_dir)?;
        env.set_loader(move |name| {
            let not_found =
                || minijinja::Error::new(minijinja::ErrorKind::TemplateNotFound, name.to_owned());
            let mut pieces = Vec::new();
            for p in name.split('/') {
                if p == ".." || p.contains(std::path::MAIN_SEPARATOR) {
                    return Err(not_found());
                }
                if !p.is_empty() && p != "." {
                    pieces.push(p);
                }
            }
            for base in [dir.clone(), dir.join("../templates")] {
                let path = pieces.iter().fold(base, |b, p| b.join(p));
                if !std::fs::canonicalize(&path).is_ok_and(|c| c.starts_with(&root)) {
                    continue;
                }
                if let Ok(t) = std::fs::read_to_string(&path) {
                    let t = t.replace("\r\n", "\n");
                    return Ok(Some(ext::rewrite_now_tags(&t).into_owned()));
                }
            }
            Err(not_found())
        });
    }
    Ok(Env { j: env, newline })
}

/// A cookiecutter Jinja2 environment.
pub(crate) struct Env {
    j: minijinja::Environment<'static>,
    /// `newline_sequence` other than `\n`.
    /// shortcut: Jinja2 rewrites only the template's own newlines; this rewrites every
    /// newline of the output, values included.
    newline: Option<String>,
}

fn render(env: &Env, src: &str, ctx: &Value) -> Result<String, minijinja::Error> {
    let out = env.j.render_str(&ext::rewrite_now_tags(src), ctx)?;
    Ok(match &env.newline {
        Some(nl) => out.replace('\n', nl),
        None => out,
    })
}

fn render_err(what: &str, e: minijinja::Error) -> CcError {
    // Jinja2's `TemplateNotFound` is not caught by `generate_file`: its text is the name.
    // minijinja words it `tried to include non-existing template "<name>"`.
    if e.kind() == minijinja::ErrorKind::TemplateNotFound {
        let d = e.detail().unwrap_or_default();
        let name = match (d.find('"'), d.rfind('"')) {
            (Some(a), Some(b)) if a < b => &d[a + 1..b],
            _ => d,
        };
        return CcError::Other(name.to_owned());
    }
    CcError::Other(format!(
        "{what}. Error message: {}",
        e.detail().unwrap_or(&e.to_string())
    ))
}

/// `render_variable`.
fn render_variable(
    env: &Env,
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
    env: &Env,
    context: &mut Map<String, Value>,
    no_input: bool,
) -> Result<Map<String, Value>, CcError> {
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
            let v = render_variable(env, raw, &cc).map_err(|e| err(key, e))?;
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
                    .map(|o| render_variable(env, o, &cc))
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
                let v = render_variable(env, raw, &cc).map_err(|e| err(key, e))?;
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
            let v = render_variable(env, raw, &cc).map_err(|e| err(key, e))?;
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
/// `generate_files` may delete, since it created `project` in this run. Both sides get the
/// same `os.path.abspath` fold (no symlink resolution, as upstream's `abspath(project_dir)`),
/// so a `..` in either one (e.g. `-o a/../b`) cannot make the check miss.
fn strictly_inside(project: &Path, path: &Path) -> bool {
    let (project, path) = (abspath(project), abspath(path));
    path != project && path.starts_with(&project)
}

/// `%(asctime)s` as the root logger prints it.
/// shortcut: UTC (Python's asctime is local time; the same on UTC hosts), as `sam` itself.
fn log_time() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or_default();
    sam_deploy::deployer::strftime(now)
}

/// The environment's `variable_start_string` / `variable_end_string`.
fn variable_delimiters(cc: &Map<String, Value>) -> (String, String) {
    let vars = cc.get("_jinja2_env_vars");
    let get = |k: &str, d: &str| {
        vars.and_then(|v| v.get(k))
            .map_or_else(|| d.to_owned(), py_str)
    };
    (
        get("variable_start_string", "{{"),
        get("variable_end_string", "}}"),
    )
}

/// `find_template`: the first entry of the repo dir (in `listdir` order) whose name holds
/// `cookiecutter`, `{{` and `}}`.
fn find_template(repo_dir: &Path, delims: &(String, String)) -> Result<PathBuf, CcError> {
    for e in std::fs::read_dir(repo_dir)?.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if n.contains("cookiecutter") && n.contains(&delims.0) && n.contains(&delims.1) {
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
    let cc = context["cookiecutter"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    // Symlinks may not lead out of the repo dir (H3); the template dir itself included.
    let root = std::fs::canonicalize(repo_dir)?;
    let delims = variable_delimiters(&cc);
    let template_dir = find_template(repo_dir, &delims)?;
    check_inside(&root, &template_dir)?;
    let env = environment(Some(template_dir.clone()), &cc, repo_dir)?;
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
    // sam-rs divergence: the project dir must be one plain name inside the output dir
    // (pipeline init's `.` renders into its own temp dir). Upstream joins `x/..` as-is, and its
    // clean-up then deletes the output dir (the user's cwd); refuse before creating anything.
    let mut parts = Path::new(&rendered).components();
    let single = matches!(
        (parts.next(), parts.next()),
        (Some(std::path::Component::Normal(_)), None)
    );
    if !single && !(overwrite && rendered == ".") {
        return Err(CcError::Other(format!(
            "The project directory name '{rendered}' is not a single directory name; sam-rs refuses to create it"
        )));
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
    // `project_dir = os.path.abspath(project_dir)`: lexically normalised, `..` folded.
    let project = abspath(&project);
    // `run_hook_from_repo_dir` logs a failed hook (not the bundle's `.py` refusal, which
    // `_DropRefusalTraceback` filters) with the root logger's `%(asctime)s %(message)s`.
    let hook = |name: &str| {
        hooks::run_hook(&root, repo_dir, name, &project, &env, context).inspect_err(|e| {
            if !matches!(e, CcError::Hooks(_)) {
                eprintln!(
                    "{} Stopping generation because {name} hook script didn't exit successfully",
                    log_time()
                );
            }
        })
    };
    let result = hook("pre_gen_project")
        .and_then(|()| {
            walk(
                &env,
                &root,
                &template_dir,
                Path::new(""),
                &project,
                context,
                &cc,
                overwrite,
            )
        })
        .and_then(|()| hook("post_gen_project"));
    // `delete_project_on_failure`: only a project dir this run created. remove_dir_all does
    // not follow a symlink a hook may have left in its place.
    // The project must also lie strictly inside the output dir.
    if result.is_err() && !existed && strictly_inside(output_dir, &project) {
        let _ = std::fs::remove_dir_all(&project);
    }
    result?;
    Ok(project)
}

#[allow(clippy::too_many_arguments)]
fn walk(
    env: &Env,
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
    // `run_pre_prompt_hook`: with a pre_prompt hook, the rest runs on a run-owned copy.
    let copy = hooks::run_pre_prompt_hook(&fetched.dir)?;
    let repo_dir = copy.as_ref().map_or(&fetched.dir, |c| &c.dir);
    // Dropping `fetched` and `copy` removes their run-owned temp dirs, and nothing else.
    generate(opts, repo_dir)
}

/// `generate_context`'s `json.load` of `cookiecutter.json`, with Python's error texts.
fn load_context(context_file: &Path) -> Result<Map<String, Value>, CcError> {
    let bytes = std::fs::read(context_file)?;
    let shown = || std::path::absolute(context_file).unwrap_or_else(|_| context_file.to_path_buf());
    let fail = |details: String| {
        CcError::Other(format!(
            "JSON decoding error while loading '{}'. Decoding error details: '{details}'",
            shown().display()
        ))
    };
    let text = std::str::from_utf8(&bytes).map_err(|e| fail(pyjson_err::utf8_error(&bytes, &e)))?;
    // Python's universal newlines: `\r\n` and `\r` read as `\n` (positions count after it).
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    if let Some(msg) = pyjson_err::decode_error(&text) {
        return Err(fail(msg));
    }
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Ok(Map::new()),
        Err(e) => Err(fail(e.to_string())),
    }
}

/// `choose_nested_template`: the absolute path of the nested template to run instead.
fn choose_nested_template(
    env: &Env,
    cc: &mut Map<String, Value>,
    repo_dir: &Path,
    no_input: bool,
) -> Result<PathBuf, CcError> {
    let prompts = cc
        .remove("__prompts__")
        .unwrap_or_else(|| Value::Object(Map::new()));
    let illegal = || CcError::Other("Illegal template path".into());
    let template = match cc.get("templates").filter(|v| truthy(v)) {
        Some(Value::Object(config)) => {
            let opts: Vec<Value> = config.keys().map(|k| Value::String(k.clone())).collect();
            // `_prompts_from_options`.
            let mut labels = Map::new();
            labels.insert(
                "__prompt__".into(),
                Value::String("Select a template".into()),
            );
            for (k, v) in config {
                let title = v.get("title").map_or_else(|| k.clone(), py_str);
                let description = v.get("description").map_or_else(|| k.clone(), py_str);
                let label = if title == description {
                    title
                } else {
                    format!("{title} ({description})")
                };
                labels.insert(k.clone(), Value::String(label));
            }
            let val = if no_input {
                opts.first().cloned().ok_or_else(illegal)?
            } else {
                let p = serde_json::json!({ "templates": labels });
                read_user_choice("templates", &opts, &p, "")?
            };
            config
                .get(val.as_str().unwrap_or_default())
                .and_then(|c| c.get("path"))
                .map(py_str)
                .unwrap_or_default()
        }
        _ => {
            let options: Vec<Value> = cc
                .get("template")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let empty = Map::new();
            let rendered: Vec<Value> = options
                .iter()
                .map(|o| render_variable(env, o, &empty))
                .collect::<Result<_, _>>()
                .map_err(|e| render_err("Unable to render variable 'template'", e))?;
            let val = if no_input {
                rendered
                    .first()
                    .cloned()
                    .ok_or_else(|| CcError::Other("The list of choices is empty".into()))?
            } else {
                read_user_choice("template", &rendered, &prompts, "")?
            };
            let re = regex::Regex::new(r"\((.+)\)").expect("static regex");
            let val = py_str(&val);
            match re.captures(&val) {
                Some(c) => c[1].to_owned(),
                None => {
                    return Err(CcError::Other(format!(
                        "'NoneType' object has no attribute 'group' (template choice {val:?} has no '(path)')"
                    )))
                }
            }
        }
    };
    let rel = Path::new(&template);
    if template.is_empty() || rel.is_absolute() {
        return Err(illegal());
    }
    let root = std::fs::canonicalize(repo_dir)?;
    // A path that does not exist is folded lexically like `root`'s side, so `../x` cannot pass
    // the check below as `<root>/../x`.
    let path = std::fs::canonicalize(root.join(rel)).unwrap_or_else(|_| abspath(&root.join(rel)));
    // sam-rs divergence: a nested template must stay inside the template repo (upstream
    // resolves `../` and symlinks anywhere).
    if !path.starts_with(&root) || path == root {
        return Err(CcError::Other(format!(
            "sam-rs does not use the nested template {template}: it is outside the template repository, or the repository itself"
        )));
    }
    Ok(path)
}

fn generate(opts: &Options, repo_dir: &Path) -> Result<PathBuf, CcError> {
    let mut obj = load_context(&repo_dir.join("cookiecutter.json"))?;
    if let Some(extra) = &opts.extra_context {
        apply_overwrites(&mut obj, extra, false)?;
    }
    if obj.contains_key("template") || obj.contains_key("templates") {
        let env = environment(None, &obj, repo_dir)?;
        let nested = choose_nested_template(&env, &mut obj, repo_dir, opts.no_input)?;
        return cookiecutter(&Options {
            template: nested.display().to_string(),
            ..opts.clone()
        });
    }
    let private: Map<String, Value> = obj
        .iter()
        .filter(|(k, _)| !k.starts_with('_'))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mut cc = obj.clone();
    // The environment (and so `_extensions` / `_jinja2_env_vars`) is checked even when
    // there is nothing to prompt for: generate_files creates one too.
    let env = environment(None, &obj, repo_dir)?;
    if !obj.is_empty() {
        let answered = prompt_for_config(&env, &mut obj, opts.no_input)?;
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

    #[test]
    fn strictly_inside_folds_dotdot_on_both_sides() {
        let p = |s: &str| Path::new(s).to_path_buf();
        assert!(strictly_inside(&p("/a/b/../c"), &p("/a/c/proj")));
        assert!(strictly_inside(&p("/a/c"), &p("/a/b/../c/proj")));
        assert!(strictly_inside(&p("/a/./c"), &p("/a/c/proj/x")));
        assert!(!strictly_inside(&p("/a/b/../c"), &p("/a/c")));
        assert!(!strictly_inside(&p("/a/c"), &p("/a/c/proj/../..")));
        assert!(!strictly_inside(&p("/a/c"), &p("/a/cd/proj")));
    }
}
