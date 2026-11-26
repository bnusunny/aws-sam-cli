//! Review r7/cli-init: cookiecutter clean-up paths that can delete outside their own directory.
//!
//! Every test works inside `CARGO_TARGET_TMPDIR/<test>` only: the directory that could be
//! wrongly deleted is a sandbox holding a canary file, so a failure deletes nothing else.
//! No git network access: the clone URL points at a nonexistent `file://` path.

use std::io::Write;
use std::path::{Path, PathBuf};

use sam_cli::cookiecutter;

fn sandbox(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("review-r7")
        .join(name);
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
#[ignore = "review r7 probe: run with --ignored"]
fn zip_with_dot_top_level_does_not_delete_the_temp_root() {
    let sb = sandbox("zip-dot");
    let tmp_root = sb.join("tmproot");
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
    // tempfile reads TMPDIR at call time; this test binary has no other test using it.
    std::env::set_var("TMPDIR", &tmp_root);
    std::env::set_var("HOME", sb.join("home"));
    let out = sb.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let r = cookiecutter::cookiecutter(&cookiecutter::Options {
        template: zip_path.display().to_string(),
        output_dir: out.clone(),
        no_input: true,
        extra_context: None,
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
#[ignore = "review r7 probe: run with --ignored"]
fn clone_url_ending_in_dotdot_does_not_delete_the_parent() {
    let sb = sandbox("clone-dotdot");
    let home = sb.join("home");
    let c = canary(&home);
    let clone_to = home.join(".cookiecutters");
    std::fs::create_dir_all(&clone_to).unwrap();
    let r = cookiecutter::vcs_clone("git+file:///nonexistent-review-r7/..", &clone_to, true);
    eprintln!(
        "vcs_clone result: {:?}",
        r.as_ref().map(|p| p.display().to_string())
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
#[ignore = "review r7 probe: run with --ignored"]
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
