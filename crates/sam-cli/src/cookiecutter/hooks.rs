//! cookiecutter 2.7.1's template hooks (`cookiecutter/hooks.py`) as SAM CLI's PyInstaller
//! bundle runs them (`samcli/lib/utils/template_hooks.py`, `guarded_template_hooks`): a hook
//! that is a Python script is refused with upstream's `UnsupportedTemplateHookError` text,
//! because there is no interpreter to run it; every other hook runs as an executable.
//!
//! - `pre_prompt` runs (unrendered) in a run-owned copy of the repo dir, which the rest of the
//!   generation then uses; a failure is `Pre-Prompt Hook script failed`.
//! - `pre_gen_project` / `post_gen_project` are rendered with the context into a run-owned temp
//!   file and run with the project dir as their working directory; a failure removes the
//!   project dir when this run created it (the caller does that).
//!
//! Confinement: the `hooks` dir and every hook script must resolve inside the template repo
//! (a symlink out of it is refused, as for template files), the rendered script lives in a
//! temp dir this run creates and removes, and the pre_prompt copy follows no symlink out of the
//! repo. A hook is still a program of the template's author: it runs with the user's rights,
//! as upstream.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{
    copy_tree, owned_tempdir, py_os_error, remove_owned_tempdir, render, CcError, Env, Fetched,
};

/// sam-rs divergence: a hook (or the `hooks` dir) that resolves outside the template repo is
/// refused before anything runs; upstream runs it.
fn refuse_outside(root: &Path, p: &Path) -> Result<(), CcError> {
    if std::fs::canonicalize(p).is_ok_and(|c| !c.starts_with(root)) {
        return Err(CcError::Hooks(format!(
            "Cannot run the template hook {}: it is a symlink to a path outside the template; sam-rs refuses to run it",
            p.file_name().unwrap_or_default().to_string_lossy()
        )));
    }
    Ok(())
}

/// `UNSUPPORTED_HOOK_MESSAGE` of `samcli/lib/utils/template_hooks.py`.
fn unsupported(script: &Path) -> CcError {
    let hook = script
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    CcError::Hooks(format!(
        "Cannot run the template hook {hook}: this SAM CLI installation has no Python interpreter available to run it. To unblock, either re-install SAM CLI from pip, or remove the hook from the template."
    ))
}

/// `os.path.splitext(name)[0]` (leading dots are not an extension).
fn stem(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if name[..i].chars().any(|c| c != '.') => &name[..i],
        _ => name,
    }
}

/// `find_hook(hook_name)` with the repo dir as the working directory: the matching scripts of
/// `hooks/`, in `listdir` order, each checked to stay inside the repo.
fn find_hook(root: &Path, repo_dir: &Path, hook_name: &str) -> Result<Vec<PathBuf>, CcError> {
    let dir = std::path::absolute(repo_dir.join("hooks"))?;
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    refuse_outside(root, &dir)?;
    let mut out = Vec::new();
    for e in std::fs::read_dir(&dir)?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if stem(&name) != hook_name || name.ends_with('~') {
            continue;
        }
        let p = dir.join(&name);
        // Neither a file nor a dir symlink may lead out of the repo (Popen fails on a dir
        // anyway, as upstream).
        refuse_outside(root, &p)?;
        out.push(p);
    }
    Ok(out)
}

fn failed(msg: impl Into<String>) -> CcError {
    CcError::Other(msg.into())
}

/// `run_script`: makes `script` executable and runs it in `cwd`.
fn run_script(script: &Path, cwd: &Path) -> Result<(), CcError> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(script)?;
    let mode = meta.permissions().mode();
    std::fs::set_permissions(script, std::fs::Permissions::from_mode(mode | 0o100))?;
    let status = std::process::Command::new(script).current_dir(cwd).status();
    match status {
        // ENOEXEC: no shebang (or an empty file).
        Err(e) if e.raw_os_error() == Some(8) => Err(failed(
            "Hook script failed, might be an empty file or missing a shebang",
        )),
        Err(e) => Err(failed(format!(
            "Hook script failed (error: {}: '{}')",
            py_os_error(&e),
            script.display()
        ))),
        Ok(st) if st.success() => Ok(()),
        Ok(st) => {
            use std::os::unix::process::ExitStatusExt;
            let code = st.code().unwrap_or_else(|| -st.signal().unwrap_or(1));
            Err(failed(format!("Hook script failed (exit status: {code})")))
        }
    }
}

/// `run_pre_prompt_hook`: `None` without a pre_prompt hook; else the run-owned repo copy the
/// hook ran in.
pub(super) fn run_pre_prompt_hook(repo_dir: &Path) -> Result<Option<Fetched>, CcError> {
    let root = std::fs::canonicalize(repo_dir)?;
    let scripts = find_hook(&root, repo_dir, "pre_prompt")?;
    if scripts.is_empty() {
        return Ok(None);
    }
    // guarded_template_hooks checks every pre_prompt script before any runs.
    if let Some(py) = scripts
        .iter()
        .find(|s| s.to_string_lossy().ends_with(".py"))
    {
        return Err(unsupported(py));
    }
    // create_tmp_repo_dir: `<tmp>/<owned dir>/<repo name>`.
    let base = owned_tempdir(None)?;
    let copy = Fetched {
        dir: base.join(root.file_name().unwrap_or_default()),
        owned: Some(base),
    };
    copy_tree(&root, &root, &copy.dir)?;
    let copy_root = std::fs::canonicalize(&copy.dir)?;
    for script in find_hook(&copy_root, &copy.dir, "pre_prompt")? {
        run_script(&script, &copy.dir).map_err(|_| failed("Pre-Prompt Hook script failed"))?;
    }
    Ok(Some(copy))
}

/// `run_hook_from_repo_dir(repo_dir, hook_name, project_dir, context, ...)` without the
/// clean-up, which the caller does.
pub(super) fn run_hook(
    root: &Path,
    repo_dir: &Path,
    hook_name: &str,
    project_dir: &Path,
    env: &Env,
    context: &Value,
) -> Result<(), CcError> {
    for script in find_hook(root, repo_dir, hook_name)? {
        if script.to_string_lossy().ends_with(".py") {
            return Err(unsupported(&script));
        }
        // run_script_with_context: the script rendered into a temp file of the same suffix.
        let contents = std::fs::read(&script)?;
        let contents = String::from_utf8_lossy(&contents).replace("\r\n", "\n");
        let out = render(env, &contents, context)
            .map_err(|e| failed(e.detail().map_or_else(|| e.to_string(), str::to_owned)))?;
        let name = script
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let ext = name.strip_prefix(stem(&name)).unwrap_or("");
        let tmp = owned_tempdir(None)?;
        let temp = tmp.join(format!("hook{ext}"));
        let result = std::fs::write(&temp, out.as_bytes())
            .map_err(CcError::from)
            .and_then(|()| run_script(&temp, project_dir));
        let _ = remove_owned_tempdir(&tmp);
        result?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::stem;

    #[test]
    fn stem_is_splitext() {
        assert_eq!(stem("pre_gen_project.sh"), "pre_gen_project");
        assert_eq!(stem("pre_gen_project"), "pre_gen_project");
        assert_eq!(stem("a.tar.gz"), "a.tar");
        assert_eq!(stem(".bashrc"), ".bashrc");
        assert_eq!(stem("..x"), "..x");
    }
}
