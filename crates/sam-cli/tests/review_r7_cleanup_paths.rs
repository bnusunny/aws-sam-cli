//! Review r7/cli-init: cookiecutter clean-up paths that can delete outside their own directory.
//!
//! Every test works inside `CARGO_TARGET_TMPDIR/review-r7/` only: the directory that could be
//! wrongly deleted is a sandbox holding a canary file, so a failure deletes nothing else.
//! `HOME` and `TMPDIR` point into the sandbox for the whole binary ([`isolate`], called first
//! by every test), so the replay file and temp dirs never reach the real ones.
//! No git network access: clone URLs point at nonexistent or sandboxed `file://` paths.

use std::io::Write;
use std::path::{Path, PathBuf};

use sam_cli::cookiecutter;

/// `CARGO_TARGET_TMPDIR/review-r7`, lexically folded (`os.path.abspath`), so paths the tests
/// expect compare equal to cookiecutter's folded project dir whatever CARGO_TARGET_DIR spells.
fn base() -> PathBuf {
    let mut out = PathBuf::new();
    for c in Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("review-r7")
        .components()
    {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// The binary-wide `HOME` and `TMPDIR` (`<base>/home`, `<base>/tmproot`), set once before any
/// test touches them.
fn isolate() -> PathBuf {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        for d in ["home", "tmproot"] {
            let _ = std::fs::remove_dir_all(base().join(d));
            std::fs::create_dir_all(base().join(d)).unwrap();
        }
        std::env::set_var("HOME", base().join("home"));
        std::env::set_var("TMPDIR", base().join("tmproot"));
    });
    base().join("tmproot")
}

fn sandbox(name: &str) -> PathBuf {
    isolate();
    let d = base().join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn canary(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let c = dir.join("CANARY");
    std::fs::write(&c, "keep me").unwrap();
    c
}

/// A zip whose first entry is `./` (Python's `zipfile` and cookiecutter accept it: the repo
/// dir is `<mkdtemp>/.`, and cookiecutter's clean-up is `rmtree(<mkdtemp>/.)`).
/// sam-rs cleans up `repo_dir.parent()`, and `Path::new("<tmp>/x/.").parent()` is `<tmp>`:
/// the whole temp root.
#[test]
fn zip_with_dot_top_level_does_not_delete_the_temp_root() {
    let sb = sandbox("zip-dot");
    let tmp_root = isolate();
    let c = canary(&tmp_root);
    let zip_path = sb.join("t.zip");
    {
        let f = std::fs::File::create(&zip_path).unwrap();
        let mut z = zip::ZipWriter::new(f);
        let o = zip::write::SimpleFileOptions::default();
        z.add_directory("./", o).unwrap();
        z.start_file("./cookiecutter.json", o).unwrap();
        z.write_all(br#"{"project_name": "proj"}"#).unwrap();
        z.add_directory("./{{cookiecutter.project_name}}/", o)
            .unwrap();
        z.start_file("./{{cookiecutter.project_name}}/a.txt", o)
            .unwrap();
        z.write_all(b"hello\n").unwrap();
        z.finish().unwrap();
    }
    // tempfile reads TMPDIR at call time: `isolate` pointed it at `tmp_root`.
    let out = sb.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let r = cookiecutter::cookiecutter(&cookiecutter::Options {
        template: zip_path.display().to_string(),
        output_dir: out.clone(),
        no_input: true,
        extra_context: None,
        ..Default::default()
    });
    eprintln!(
        "cookiecutter result: {:?}",
        r.as_ref().map(|p| p.display().to_string())
    );
    assert!(
        c.exists(),
        "the zip clean-up deleted the temp root {} (canary gone)",
        tmp_root.display()
    );
}

/// `vcs_clone` names the clone dir after the URL's last segment. For `.../..` that is
/// `<clone_to>/..`, which exists, so with `no_input` it is removed before cloning. Upstream
/// cookiecutter 2.7.1 `vcs.clone` does the same (`normpath(join(clone_to_dir, '..'))` then
/// `prompt_and_delete`), so this is inherited, but in sam init `<clone_to>` is
/// `~/.cookiecutters` and its parent is `$HOME`.
#[test]
fn clone_url_ending_in_dotdot_does_not_delete_the_parent() {
    let sb = sandbox("clone-dotdot");
    let home = sb.join("home");
    let c = canary(&home);
    let clone_to = home.join(".cookiecutters");
    std::fs::create_dir_all(&clone_to).unwrap();
    let r = cookiecutter::vcs_clone("git+file:///nonexistent-review-r7/..", &clone_to, true);
    eprintln!(
        "vcs_clone result: {:?}",
        r.as_ref().map(|p| p.dir.display().to_string())
    );
    assert!(
        c.exists(),
        "vcs_clone deleted {} (the parent of the clone dir)",
        home.display()
    );
}

/// A template dir holding a directory symlink to a path outside the template. Python
/// cookiecutter (`os.walk`, followlinks=False) creates an empty dir and does not descend;
/// sam-rs follows the link (`walk`: `e.path().is_dir()`), so the outside files are copied
/// (and rendered) into the generated project.
#[test]
fn template_dir_symlink_to_outside_is_not_followed() {
    let sb = sandbox("symlink-out");
    let outside = sb.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("SECRET"), "outside data\n").unwrap();
    let t = sb.join("tmpl");
    let p = t.join("{{cookiecutter.project_name}}");
    std::fs::create_dir_all(&p).unwrap();
    std::fs::write(t.join("cookiecutter.json"), r#"{"project_name": "proj"}"#).unwrap();
    std::fs::write(p.join("a.txt"), "a\n").unwrap();
    std::os::unix::fs::symlink(&outside, p.join("linkdir")).unwrap();
    let out = sb.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let r = cookiecutter::cookiecutter(&cookiecutter::Options {
        template: t.display().to_string(),
        output_dir: out.clone(),
        no_input: true,
        extra_context: None,
        ..Default::default()
    });
    eprintln!(
        "cookiecutter result: {:?}",
        r.as_ref().map(|p| p.display().to_string())
    );
    assert!(
        !out.join("proj/linkdir/SECRET").exists(),
        "files behind a template dir symlink were copied into the project"
    );
}

fn write_zip(path: &Path, entries: &[(&str, Option<&[u8]>)]) {
    let f = std::fs::File::create(path).unwrap();
    let mut z = zip::ZipWriter::new(f);
    let o = zip::write::SimpleFileOptions::default();
    for (name, body) in entries {
        match body {
            None => z.add_directory(*name, o).unwrap(),
            Some(b) => {
                z.start_file(*name, o).unwrap();
                z.write_all(b).unwrap();
            }
        }
    }
    z.finish().unwrap();
}

fn opts(template: &Path, out: &Path) -> cookiecutter::Options {
    cookiecutter::Options {
        template: template.display().to_string(),
        output_dir: out.to_path_buf(),
        no_input: true,
        extra_context: None,
        ..Default::default()
    }
}

/// The same guard for `.`, the empty name and a plain `..` URL: refused before anything is
/// deleted or cloned (sam-rs divergence: upstream would delete `<clone_to>/..`).
#[test]
fn clone_url_names_that_leave_the_clone_dir_are_refused() {
    let sb = sandbox("clone-names");
    let home = sb.join("home");
    let c = canary(&home);
    let clone_to = home.join(".cookiecutters");
    std::fs::create_dir_all(&clone_to).unwrap();
    // Accepted divergence, pinned to sam-rs's own text: upstream would delete
    // `<clone_to>/..` (= `$HOME` for `~/.cookiecutters`) before cloning.
    for (url, shown, name) in [
        (
            "git+file:///nonexistent-review-r7/..",
            "file:///nonexistent-review-r7/..",
            "..",
        ),
        (
            "git+file:///nonexistent-review-r7/.",
            "file:///nonexistent-review-r7/.",
            ".",
        ),
        (
            "git+file:///nonexistent-review-r7/.git",
            "file:///nonexistent-review-r7/.git",
            "",
        ),
        ("https://github.com/..", "https://github.com/..", ".."),
    ] {
        let err = cookiecutter::vcs_clone(url, &clone_to, true).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("The repository URL {shown} does not end in a usable directory name ('{name}'); sam-rs refuses to clone it"),
            "{url}"
        );
    }
    assert!(c.exists() && clone_to.is_dir());
}

/// An earlier clone in `<clone_to>/<name>` is never deleted: "re-download" clones into a
/// run-owned temp dir, which is gone afterwards (sam-rs divergence, see `vcs_clone`).
#[test]
fn redownload_keeps_the_existing_clone() {
    let sb = sandbox("redownload");
    let src = sb.join("src/repo");
    std::fs::create_dir_all(&src).unwrap();
    let git = |args: &[&str], dir: &Path| {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    };
    std::fs::write(src.join("f.txt"), "new\n").unwrap();
    git(&["init", "-q"], &src);
    git(&["add", "."], &src);
    git(
        &[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-qm",
            "x",
        ],
        &src,
    );
    let clone_to = sb.join("clones");
    let old = clone_to.join("repo");
    let c = canary(&old);
    let url = format!("git+file://{}", src.display());
    let got = cookiecutter::vcs_clone(&url, &clone_to, true).unwrap();
    assert_eq!(
        std::fs::read_to_string(got.dir.join("f.txt")).unwrap(),
        "new\n"
    );
    assert_ne!(got.dir, old);
    let owned = got.dir.parent().unwrap().to_path_buf();
    drop(got);
    assert!(c.exists(), "the earlier clone was deleted");
    assert!(!owned.exists(), "the run-owned clone dir was left behind");
}

/// The guard itself: only a dir created by this run under the owned prefix may be removed.
#[test]
fn remove_owned_tempdir_refuses_foreign_dirs() {
    let sb = sandbox("guard");
    let foreign = sb.join(format!("{}fake", cookiecutter::OWNED_TEMP_PREFIX));
    let c = canary(&foreign);
    for p in [foreign.clone(), sb.clone(), foreign.join(".")] {
        assert!(cookiecutter::remove_owned_tempdir(&p).is_err(), "{p:?}");
    }
    assert!(c.exists());
}

/// Python's `extractall` strips `..` and leading `/` from entry names; sam-rs matches it and
/// writes only inside its own extraction dir. A first entry that is `../` itself never
/// makes the repo dir (or its clean-up) leave that dir.
#[test]
fn zip_entry_names_are_sanitised_inside_the_extraction_dir() {
    let sb = sandbox("zip-sanitise");
    let tmp_root = isolate();
    let c = canary(&tmp_root);
    let zip_path = sb.join("t.zip");
    write_zip(
        &zip_path,
        &[
            ("ztmpl/", None),
            (
                "ztmpl/cookiecutter.json",
                Some(br#"{"project_name": "proj"}"#),
            ),
            ("ztmpl/{{cookiecutter.project_name}}/", None),
            ("ztmpl/../../evil.txt", Some(b"evil\n")),
            ("/abs.txt", Some(b"abs\n")),
            ("ztmpl/{{cookiecutter.project_name}}/a.txt", Some(b"a\n")),
        ],
    );
    let out = sb.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let dir = cookiecutter::cookiecutter(&opts(&zip_path, &out)).unwrap();
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "a\n");
    for p in [
        sb.join("evil.txt"),
        tmp_root.join("evil.txt"),
        base().join("evil.txt"),
    ] {
        assert!(!p.exists(), "{p:?} written outside the extraction dir");
    }
    let dotdot = sb.join("dotdot.zip");
    write_zip(
        &dotdot,
        &[
            ("../", None),
            (
                "../cookiecutter.json",
                Some(br#"{"project_name": "proj2"}"#),
            ),
            ("../{{cookiecutter.project_name}}/", None),
        ],
    );
    let _ = cookiecutter::cookiecutter(&opts(&dotdot, &out));
    assert!(c.exists(), "the temp root was deleted");
    let left: Vec<_> = std::fs::read_dir(&tmp_root)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(cookiecutter::OWNED_TEMP_PREFIX)
        })
        .map(|e| e.path())
        .collect();
    assert!(left.is_empty(), "owned temp dirs left behind: {left:?}");
}

/// A symlinked *file* that leads outside the template is refused (sam-rs divergence: Python
/// reads through it); a symlinked file inside the template is followed, as in Python.
#[test]
fn template_file_symlink_to_outside_is_refused() {
    let sb = sandbox("file-symlink");
    let outside = sb.join("outside.txt");
    std::fs::write(&outside, "outside data\n").unwrap();
    let t = sb.join("tmpl");
    let p = t.join("{{cookiecutter.project_name}}");
    std::fs::create_dir_all(&p).unwrap();
    std::fs::write(t.join("cookiecutter.json"), r#"{"project_name": "proj"}"#).unwrap();
    std::fs::write(t.join("shared.txt"), "shared\n").unwrap();
    std::os::unix::fs::symlink(t.join("shared.txt"), p.join("inside.txt")).unwrap();
    let out = sb.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let dir = cookiecutter::cookiecutter(&opts(&t, &out)).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("inside.txt")).unwrap(),
        "shared\n"
    );
    std::os::unix::fs::symlink(&outside, p.join("secret.txt")).unwrap();
    let out2 = sb.join("out2");
    std::fs::create_dir_all(&out2).unwrap();
    let err = cookiecutter::cookiecutter(&opts(&t, &out2)).unwrap_err();
    assert!(
        err.to_string().contains("symlink to a path outside"),
        "{err}"
    );
    assert!(!out2.join("proj/secret.txt").exists());
}

/// A linked dir inside the template is created empty, not descended (os.walk).
#[test]
fn template_dir_symlink_is_created_empty() {
    let sb = sandbox("dir-symlink-in");
    let t = sb.join("tmpl");
    let p = t.join("{{cookiecutter.project_name}}");
    std::fs::create_dir_all(p.join("real")).unwrap();
    std::fs::write(p.join("real/x.txt"), "x\n").unwrap();
    std::fs::write(t.join("cookiecutter.json"), r#"{"project_name": "proj"}"#).unwrap();
    std::os::unix::fs::symlink(p.join("real"), p.join("link")).unwrap();
    std::os::unix::fs::symlink("..", p.join("loop")).unwrap();
    let out = sb.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let dir = cookiecutter::cookiecutter(&opts(&t, &out)).unwrap();
    assert!(dir.join("real/x.txt").is_file());
    assert!(dir.join("link").is_dir() && !dir.join("link").is_symlink());
    assert_eq!(std::fs::read_dir(dir.join("link")).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(dir.join("loop")).unwrap().count(), 0);
}

/// Moved from the lib unit tests so that its replay file lands in the sandbox `HOME`.
#[test]
fn renders_template_dir_with_copy_only_and_defaults() {
    let t = sandbox("render");
    let repo = t.join("tpl");
    let proj = repo.join("{{cookiecutter.project_name}}");
    std::fs::create_dir_all(proj.join("{{cookiecutter.pkg}}")).unwrap();
    std::fs::write(
        repo.join("cookiecutter.json"),
        r#"{"project_name": "My App", "pkg": "{{ cookiecutter.project_name.lower().replace(' ', '_') }}", "arch": {"value": ["x86_64"]}, "_copy_without_render": ["raw.txt"]}"#,
    )
    .unwrap();
    std::fs::write(
        proj.join("{{cookiecutter.pkg}}/a.txt"),
        "{{ cookiecutter.pkg }}\n{%- for a in cookiecutter.arch.value %}\n- {{a}}{%- endfor %}\n{{ cookiecutter.arch.value }}\n",
    )
    .unwrap();
    std::fs::write(proj.join("raw.txt"), "{{ not rendered }}").unwrap();
    let out = t.join("out");
    let mut extra = serde_json::Map::new();
    extra.insert("project_name".into(), "Demo Proj".into());
    let mut o = opts(&repo, &out);
    o.extra_context = Some(extra);
    let dir = cookiecutter::cookiecutter(&o).unwrap();
    assert_eq!(dir, out.join("Demo Proj"));
    assert_eq!(
        std::fs::read_to_string(dir.join("demo_proj/a.txt")).unwrap(),
        "demo_proj\n- x86_64\n['x86_64']\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("raw.txt")).unwrap(),
        "{{ not rendered }}"
    );
    assert!(base().join("home/.cookiecutter_replay/tpl.json").is_file());
    assert!(
        cookiecutter::cookiecutter(&opts(&repo, &out)).is_ok(),
        "different name: My App"
    );
    let err = cookiecutter::cookiecutter(&opts(&repo, &out)).unwrap_err();
    assert!(err.to_string().ends_with("directory already exists"));
}

/// review-r10-w3 F1: a project dir name that is not one plain name (`x/..` is the output dir
/// itself) is refused before anything is created, so a later failure's clean-up can never
/// reach the output dir (upstream's `rmtree` deletes it).
#[test]
fn project_name_leaving_its_dir_is_refused() {
    let sb = sandbox("project-dotdot");
    for name in ["x/..", "..", "a/b", "/abs"] {
        let t = sb.join("tmpl");
        let _ = std::fs::remove_dir_all(&t);
        let p = t.join("{{cookiecutter.project_name}}");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(
            t.join("cookiecutter.json"),
            format!(r#"{{"project_name": "{name}"}}"#),
        )
        .unwrap();
        // A render error after the project dir would exist.
        std::fs::write(p.join("README.md"), "{{ cookiecutter.missing }}\n").unwrap();
        let out = sb.join("out");
        let keep = canary(&out);
        let err = cookiecutter::cookiecutter(&opts(&t, &out)).unwrap_err();
        assert!(
            err.to_string().contains("not a single directory name"),
            "{name}: {err}"
        );
        assert!(keep.exists(), "{name}: the output dir was emptied");
    }
}

/// review-r10-w3 F2: `{% include %}` stays inside the template repo: `..` pieces are refused
/// (Jinja2's `split_template_path`), an absolute name is looked up under the search path, and
/// a symlink that leads out of the repo is not read.
#[test]
fn template_include_is_confined_to_the_repo() {
    let sb = sandbox("include-confined");
    std::fs::write(sb.join("secret.txt"), "SECRET\n").unwrap();
    let t = sb.join("tmpl");
    let p = t.join("{{cookiecutter.project_name}}");
    std::fs::create_dir_all(&p).unwrap();
    std::fs::create_dir_all(t.join("templates")).unwrap();
    std::fs::write(t.join("cookiecutter.json"), r#"{"project_name": "proj"}"#).unwrap();
    std::fs::write(t.join("templates/part.txt"), "part\n").unwrap();
    std::os::unix::fs::symlink(sb.join("secret.txt"), t.join("templates/link.txt")).unwrap();
    let secret = sb.join("secret.txt").display().to_string();
    for (inc, ok) in [
        ("part.txt", true),
        ("../secret.txt", false),
        ("../../secret.txt", false),
        (secret.as_str(), false),
        ("link.txt", false),
    ] {
        std::fs::write(p.join("README.md"), format!("{{% include '{inc}' %}}")).unwrap();
        let out = sb.join("out");
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(&out).unwrap();
        let r = cookiecutter::cookiecutter(&opts(&t, &out));
        assert_eq!(r.is_ok(), ok, "{inc}: {r:?}");
        if !ok {
            assert_eq!(r.unwrap_err().to_string(), inc, "{inc}");
            assert!(!out.join("proj").exists(), "{inc}");
        }
    }
}

/// review-r12-release F2: an output dir that spells `..` (`-o sub/../out`) still gets the
/// failed project deleted, as upstream's `rmtree(os.path.abspath(project_dir))` does, and a
/// re-run with `overwrite` still replaces a copy-only dir inside it. Independent of where
/// CARGO_TARGET_DIR lives: the `..` is in the output dir itself.
#[test]
fn dotdot_output_dir_keeps_project_cleanup_and_copy_only_replace() {
    let sb = sandbox("dotdot-output");
    std::fs::create_dir_all(sb.join("sub")).unwrap();
    let t = sb.join("tmpl");
    let p = t.join("{{cookiecutter.project_name}}");
    std::fs::create_dir_all(p.join("raw")).unwrap();
    std::fs::write(p.join("raw/a.txt"), "{{ not rendered }}\n").unwrap();
    std::fs::write(
        t.join("cookiecutter.json"),
        r#"{"project_name": "proj", "_copy_without_render": ["raw"]}"#,
    )
    .unwrap();
    let out = sb.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let dotted = sb.join("sub").join("..").join("out");

    // A failing render: the partial project is removed.
    std::fs::write(p.join("README.md"), "{% include '../secret.txt' %}").unwrap();
    let r = cookiecutter::cookiecutter(&opts(&t, &dotted));
    assert!(r.is_err(), "{r:?}");
    assert!(!out.join("proj").exists(), "failed project left behind");

    // A good render, then an overwrite re-run: the copy-only dir is replaced, not refused.
    std::fs::write(p.join("README.md"), "ok\n").unwrap();
    let project = cookiecutter::cookiecutter(&opts(&t, &dotted)).unwrap();
    assert_eq!(
        project,
        out.join("proj"),
        "project path is os.path.abspath-folded"
    );
    let mut o = opts(&t, &dotted);
    o.overwrite_if_exists = true;
    cookiecutter::cookiecutter(&o).unwrap();
    assert_eq!(
        std::fs::read_to_string(out.join("proj/raw/a.txt")).unwrap(),
        "{{ not rendered }}\n"
    );
}

/// The nested-template guard folds `..` in a path that does not exist the same way as the
/// canonical repo root, so `../missing` is refused as outside the repo, not let through as
/// `<repo>/../missing`.
#[test]
fn nested_template_dotdot_to_missing_dir_is_refused() {
    let sb = sandbox("nested-dotdot");
    let t = sb.join("tmpl");
    std::fs::create_dir_all(&t).unwrap();
    std::fs::write(
        t.join("cookiecutter.json"),
        r#"{"templates": {"a": {"path": "../missing", "title": "A"}}}"#,
    )
    .unwrap();
    let out = sb.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let err = cookiecutter::cookiecutter(&opts(&t, &out)).unwrap_err();
    assert!(
        err.to_string().contains("outside the template repository"),
        "{err}"
    );
}
