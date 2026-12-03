//! `samcli/local/lambdafn/zip.py` `unzip` and `runtime._unzip_file`: a zip/jar `CodeUri` is
//! extracted into a fresh temp dir that is mounted instead (the Terraform hook's
//! `filename = "x.zip"` functions, prebuilt archives).
//!
//! The one archive extractor of sam-local: every zip sam-rs unpacks goes through [`extract`].
//!
//! Hardening (sam-rs deviation; upstream `zip.py` checks link paths only lexically and then
//! writes through links already on disk, so `a -> .`, `a/b -> ..`, `b/evil.txt` lands outside
//! the extraction dir; review r10/w4 F1):
//! - every entry is placed by walking its parent from the canonical extraction dir: a
//!   component that is a symlink must resolve to a directory inside it, or the archive is
//!   refused (`The '<name>' is invalid: it goes through a symlink`);
//! - a file entry replaces a symlink at its own path instead of writing through it;
//! - without `mount_symlinks`, after each symlink entry every link whose target may have
//!   changed (the new one, those that do not resolve yet, all of them when one was replaced)
//!   is resolved against the real tree, dangling tails lexically; one that ends outside is
//!   refused, so dangling-then-resolving chains are caught when the link that completes them
//!   is written;
//! - the content may unpack to at most `max_bytes` (zip bombs; Lambda's 250 MB unzipped quota).
//!
//! With `mount_symlinks` links may point anywhere (upstream), but nothing is ever written
//! through one that leaves the extraction dir.

use std::fs;
use std::io::{self, Read, Seek};
use std::path::{Component, Path, PathBuf};

use crate::LocalError;

/// Lambda's 250 MB unzipped deployment-package quota: the most an archive may unpack to.
/// sam-rs limit; upstream has none.
pub const MAX_UNZIPPED_BYTES: u64 = 250 * 1024 * 1024;

/// `LambdaRuntime.SUPPORTED_ARCHIVE_EXTENSIONS`.
pub fn is_archive(p: &Path) -> bool {
    let s = p.to_string_lossy();
    [".zip", ".jar", ".ZIP", ".JAR"]
        .iter()
        .any(|e| s.ends_with(e))
}

/// How [`extract`] treats an archive.
#[derive(Debug, Clone, Copy)]
pub struct UnzipOptions {
    /// `--mount-symlinks`: links may point outside the extraction dir.
    pub mount_symlinks: bool,
    /// `unzip(..., permission=)`: forced onto every extracted file and dir, and the dir itself.
    pub permission: Option<u32>,
    /// Most bytes the archive may unpack to.
    pub max_bytes: u64,
}

impl Default for UnzipOptions {
    fn default() -> Self {
        Self {
            mount_symlinks: false,
            permission: None,
            max_bytes: MAX_UNZIPPED_BYTES,
        }
    }
}

/// `_unzip_file`: `mkdtemp()` (mode 0755), `Decompressing <path>`, `unzip`, the real path.
pub fn unzip_to_temp(path: &Path, mount_symlinks: bool) -> Result<tempfile::TempDir, LocalError> {
    let dir = tempfile::Builder::new()
        .prefix("tmp")
        .rand_bytes(8)
        .tempdir()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755))?;
    }
    tracing::info!("Decompressing {}", path.display());
    unzip(path, dir.path(), mount_symlinks)?;
    Ok(dir)
}

/// `unzip(zip_file_path, output_dir, mount_symlinks=)`.
pub fn unzip(zip_path: &Path, output_dir: &Path, mount_symlinks: bool) -> Result<(), LocalError> {
    let file = fs::File::open(zip_path)?;
    extract(
        file,
        output_dir,
        &UnzipOptions {
            mount_symlinks,
            ..UnzipOptions::default()
        },
        &zip_path.display().to_string(),
    )
}

fn normpath(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn absolute(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    }
}

fn invalid(msg: impl Into<String>) -> LocalError {
    LocalError::User(format!(
        "Failed to extract file from the zip file. {}",
        msg.into()
    ))
}

/// `ZipFile._extract_member`'s sanitizing on POSIX: `/`-separated, `''`, `.` and `..` dropped.
fn sanitize(name: &str) -> PathBuf {
    name.split('/')
        .filter(|c| !c.is_empty() && *c != "." && *c != "..")
        .collect()
}

/// Where `p` (absolute) really points: symlinks followed component by component (at most 40
/// hops; a loop never resolves and gives `None`), a missing component and everything after
/// it taken lexically, so a dangling link reports where it would land once completed.
fn real_location(p: &Path) -> Option<PathBuf> {
    enum Part {
        Root,
        Up,
        Name(std::ffi::OsString),
    }
    fn parts(p: &Path) -> Vec<Part> {
        p.components()
            .filter_map(|c| match c {
                Component::RootDir | Component::Prefix(_) => Some(Part::Root),
                Component::CurDir => None,
                Component::ParentDir => Some(Part::Up),
                Component::Normal(n) => Some(Part::Name(n.to_owned())),
            })
            .collect()
    }
    let mut out = PathBuf::from("/");
    let mut stack: Vec<Part> = parts(p).into_iter().rev().collect();
    let mut hops = 0;
    while let Some(part) = stack.pop() {
        match part {
            Part::Root => out = PathBuf::from("/"),
            Part::Up => {
                out.pop();
            }
            Part::Name(n) => {
                let cand = out.join(&n);
                match fs::symlink_metadata(&cand) {
                    Ok(m) if m.file_type().is_symlink() => {
                        hops += 1;
                        if hops > 40 {
                            return None;
                        }
                        let t = fs::read_link(&cand).ok()?;
                        stack.extend(parts(&t).into_iter().rev());
                    }
                    _ => out = cand,
                }
            }
        }
    }
    Some(out)
}

/// The real directory `rel` (relative, sanitized) names under `root` (canonical), created as
/// needed. A component that is a symlink must resolve to a directory inside `root`.
fn real_dir(root: &Path, rel: &Path, name: &str) -> Result<PathBuf, LocalError> {
    let mut cur = root.to_path_buf();
    for c in rel.components() {
        let next = cur.join(c);
        match fs::symlink_metadata(&next) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&next)?;
                cur = next;
            }
            Err(e) => return Err(e.into()),
            Ok(m) if m.file_type().is_symlink() => match fs::canonicalize(&next) {
                Ok(real) if real.starts_with(root) && real.is_dir() => cur = real,
                _ => {
                    return Err(invalid(format!(
                        "The '{name}' is invalid: it goes through a symlink"
                    )))
                }
            },
            Ok(m) if m.is_dir() => cur = next,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    format!("{} is not a directory", next.display()),
                )
                .into())
            }
        }
    }
    Ok(cur)
}

/// Whether `e` is a refusal (propagated) rather than a per-entry I/O failure (skipped, as
/// upstream logs non-`ValueError`s at debug and goes on).
fn is_refusal(e: &LocalError) -> bool {
    matches!(e, LocalError::User(_))
}

#[cfg(unix)]
fn chmod(p: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(p, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn chmod(_: &Path, _: u32) -> io::Result<()> {
    Ok(())
}

/// `unzip`: every entry extracted into `output_dir`, symlink entries validated and created as
/// symlinks, each entry's unix permission bits applied when present, then `permission`. A
/// non-symlink entry that fails with an I/O error is skipped (upstream logs it at debug and
/// goes on); refusals (see the module doc) fail the whole archive. `label` names the archive
/// in debug lines.
pub fn extract<R: Read + Seek>(
    reader: R,
    output_dir: &Path,
    opts: &UnzipOptions,
    label: &str,
) -> Result<(), LocalError> {
    // `zipfile.BadZipFile`'s text.
    let mut archive = zip::ZipArchive::new(reader)
        .map_err(|e| LocalError::User(format!("File is not a zip file: {e}")))?;
    fs::create_dir_all(output_dir)?;
    let root = fs::canonicalize(output_dir)?;
    let out_lex = normpath(&absolute(output_dir));
    let mut written: u64 = 0;
    // (link path, resolves now): the links this archive created.
    let mut links: Vec<(PathBuf, bool)> = Vec::new();
    let mut last_is_link = None;
    let refuse = |links: &[(PathBuf, bool)], e: LocalError| {
        for (l, _) in links {
            let _ = fs::remove_file(l);
        }
        Err(e)
    };
    for i in 0..archive.len() {
        let mut entry = match archive.by_index(i) {
            Ok(e) => e,
            Err(e) => {
                tracing::debug!("Failed to read entry {i} from {label}: {e}");
                continue;
            }
        };
        let name = sam_common::zip_name::decode(entry.name_raw(), entry.flags().as_u16());
        let mode = entry.unix_mode();
        if mode.is_some_and(|m| m & 0o170000 == 0o120000) {
            let mut source = String::new();
            (&mut entry).take(4096).read_to_string(&mut source)?;
            let link_lex = normpath(&out_lex.join(&name));
            if !link_lex.starts_with(&out_lex) {
                return refuse(&links, invalid(format!("The '{name}' is invalid")));
            }
            if !opts.mount_symlinks {
                if Path::new(&source).is_absolute() {
                    tracing::warn!("Use --mount-symlinks to allow symlinks pointing outside the extraction directory.");
                    return refuse(
                        &links,
                        invalid("A symlink has an absolute target which is not allowed"),
                    );
                }
                let target = normpath(&link_lex.parent().unwrap_or(&out_lex).join(&source));
                if !target.starts_with(&out_lex) {
                    tracing::warn!("Symlink pointing outside the extraction directory. Use --mount-symlinks to allow symlinks pointing outside the extraction directory.");
                    return refuse(
                        &links,
                        invalid("A symlink points outside the extraction directory"),
                    );
                }
            }
            let rel = link_lex.strip_prefix(&out_lex).unwrap_or(Path::new(""));
            let Some(file_name) = rel.file_name() else {
                // The link would replace the extraction dir itself: `os.remove` fails.
                tracing::debug!("Failed to extract '{name}' from {label}: is the output dir");
                continue;
            };
            let parent = match real_dir(&root, rel.parent().unwrap_or(Path::new("")), &name) {
                Ok(p) => p,
                Err(e) if is_refusal(&e) => return refuse(&links, e),
                Err(e) => {
                    tracing::debug!("Failed to extract '{name}' from {label}: {e}");
                    continue;
                }
            };
            let link = parent.join(file_name);
            let replaced = fs::symlink_metadata(&link).is_ok();
            if replaced {
                if let Err(e) = fs::remove_file(&link) {
                    tracing::debug!("Failed to extract '{name}' from {label}: {e}");
                    continue;
                }
            }
            #[cfg(unix)]
            std::os::unix::fs::symlink(&source, &link)?;
            links.retain(|(l, _)| l != &link);
            links.push((link, false));
            last_is_link = Some(true);
            if !opts.mount_symlinks {
                let last = links.len() - 1;
                for (j, (l, resolves)) in links.iter_mut().enumerate() {
                    if !(replaced || !*resolves || j == last) {
                        continue;
                    }
                    if real_location(l).is_some_and(|real| !real.starts_with(&root)) {
                        tracing::warn!("Symlink pointing outside the extraction directory. Use --mount-symlinks to allow symlinks pointing outside the extraction directory.");
                        let e = invalid("A symlink points outside the extraction directory");
                        return refuse(&links, e);
                    }
                    *resolves = fs::metadata(&*l).is_ok();
                }
            }
            continue;
        }
        let rel = sanitize(&name);
        let is_dir = entry.is_dir();
        let (dir_rel, file_name) = if is_dir {
            (rel.as_path(), None)
        } else {
            match rel.file_name() {
                Some(f) => (rel.parent().unwrap_or(Path::new("")), Some(f.to_owned())),
                None => {
                    tracing::debug!("Failed to extract '{name}' from {label}: no file name");
                    continue;
                }
            }
        };
        let dir = match real_dir(&root, dir_rel, &name) {
            Ok(p) => p,
            Err(e) if is_refusal(&e) => return refuse(&links, e),
            Err(e) => {
                tracing::debug!("Failed to extract '{name}' from {label}: {e}");
                continue;
            }
        };
        let target = match &file_name {
            None => dir,
            Some(f) => {
                let t = dir.join(f);
                // A link at the target itself is replaced, never written through.
                if fs::symlink_metadata(&t).is_ok_and(|m| m.file_type().is_symlink()) {
                    let _ = fs::remove_file(&t);
                    links.retain(|(l, _)| l != &t);
                }
                let r = fs::File::create(&t).and_then(|mut out| {
                    io::copy(
                        &mut (&mut entry).take(opts.max_bytes - written + 1),
                        &mut out,
                    )
                });
                match r {
                    Ok(n) => {
                        written += n;
                        if written > opts.max_bytes {
                            let _ = fs::remove_file(&t);
                            let e = invalid(format!(
                                "The content is larger than {} bytes",
                                opts.max_bytes
                            ));
                            return refuse(&links, e);
                        }
                    }
                    Err(e) => {
                        tracing::debug!("Failed to extract '{name}' from {label}: {e}");
                        continue;
                    }
                }
                t
            }
        };
        let r: io::Result<()> = (|| {
            if let Some(m) = mode.filter(|m| *m & 0o7777 != 0) {
                chmod(&target, m & 0o7777)?;
            }
            if let Some(p) = opts.permission {
                chmod(&target, p)?;
            }
            Ok(())
        })();
        if let Err(e) = r {
            tracing::debug!("Failed to extract '{name}' from {label}: {e}");
        }
        last_is_link = Some(false);
    }
    // Every link once more, against the final tree.
    if !opts.mount_symlinks {
        if let Some((l, _)) = links
            .iter()
            .find(|(l, _)| real_location(l).is_some_and(|real| !real.starts_with(&root)))
        {
            tracing::debug!("{} resolves outside the extraction directory", l.display());
            let e = invalid("A symlink points outside the extraction directory");
            return refuse(&links, e);
        }
    }
    if let (Some(false), Some(p)) = (last_is_link, opts.permission) {
        chmod(output_dir, p)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zip_with(entries: &[(&str, &[u8], Option<u32>, bool)]) -> tempfile::NamedTempFile {
        let f = tempfile::Builder::new().suffix(".zip").tempfile().unwrap();
        let mut w = zip::ZipWriter::new(f.reopen().unwrap());
        for (name, data, mode, link) in entries {
            if *link {
                w.add_symlink(
                    *name,
                    std::str::from_utf8(data).unwrap(),
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
            } else {
                let mut o = zip::write::SimpleFileOptions::default();
                if let Some(m) = mode {
                    o = o.unix_permissions(*m);
                }
                w.start_file(*name, o).unwrap();
                w.write_all(data).unwrap();
            }
        }
        w.finish().unwrap();
        f
    }

    #[test]
    fn extracts_files_with_modes_and_inner_links() {
        let z = zip_with(&[
            ("app.py", b"print(1)", Some(0o755), false),
            ("lib/a.txt", b"a", None, false),
            ("lib/b", b"a.txt", None, true),
        ]);
        let out = tempfile::tempdir().unwrap();
        unzip(z.path(), out.path(), false).unwrap();
        assert_eq!(
            fs::read_to_string(out.path().join("app.py")).unwrap(),
            "print(1)"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = fs::metadata(out.path().join("app.py"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(m & 0o777, 0o755);
        }
        assert_eq!(
            fs::read_link(out.path().join("lib/b")).unwrap(),
            Path::new("a.txt")
        );
        assert!(is_archive(z.path()));
    }

    #[test]
    fn refuses_links_leaving_the_dir() {
        let z = zip_with(&[("x", b"../../etc/passwd", None, true)]);
        let out = tempfile::tempdir().unwrap();
        let e = unzip(z.path(), out.path(), false).unwrap_err().to_string();
        assert!(
            e.contains("A symlink points outside the extraction directory"),
            "{e}"
        );
    }

    #[test]
    fn real_location_follows_links_and_dangling_tails() {
        let d = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(d.path()).unwrap();
        std::os::unix::fs::symlink(".", root.join("a")).unwrap();
        std::os::unix::fs::symlink("a/../q", root.join("x")).unwrap();
        assert_eq!(real_location(&root.join("a/a/b")).unwrap(), root.join("b"));
        assert_eq!(
            real_location(&root.join("x")).unwrap(),
            root.parent().unwrap().join("q")
        );
        std::os::unix::fs::symlink("loop", root.join("loop")).unwrap();
        assert!(real_location(&root.join("loop")).is_none());
    }
}
