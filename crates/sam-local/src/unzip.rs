//! `samcli/local/lambdafn/zip.py` `unzip` and `runtime._unzip_file`: a zip/jar `CodeUri` is
//! extracted into a fresh temp dir that is mounted instead (the Terraform hook's
//! `filename = "x.zip"` functions, prebuilt archives).

use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use crate::LocalError;

/// `LambdaRuntime.SUPPORTED_ARCHIVE_EXTENSIONS`.
pub fn is_archive(p: &Path) -> bool {
    let s = p.to_string_lossy();
    [".zip", ".jar", ".ZIP", ".JAR"]
        .iter()
        .any(|e| s.ends_with(e))
}

/// `_unzip_file`: `mkdtemp()` (mode 0755), "Decompressing <path>", `unzip`, the real path.
/// shortcut: `--mount-symlinks` is not threaded through yet, so symlinks must stay inside the
/// extraction dir (upstream's default); wire `LocalInvokeOptions` when W5 lands the option.
pub fn unzip_to_temp(path: &Path) -> Result<tempfile::TempDir, LocalError> {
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
    unzip(path, dir.path(), false)?;
    Ok(dir)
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

fn invalid(msg: impl Into<String>) -> LocalError {
    LocalError::User(msg.into())
}

/// `unzip(zip_file_path, output_dir, mount_symlinks)`: every entry extracted, symlink entries
/// validated and created as symlinks, each entry's unix permission bits applied when present.
/// A non-symlink entry that fails is skipped (upstream logs it at debug and goes on).
pub fn unzip(zip_path: &Path, output_dir: &Path, mount_symlinks: bool) -> Result<(), LocalError> {
    let file = fs::File::open(zip_path)?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| LocalError::Io(io::Error::new(io::ErrorKind::InvalidData, e.to_string())))?;
    let out_abs = normpath(output_dir);
    for i in 0..archive.len() {
        let mut entry = match archive.by_index(i) {
            Ok(e) => e,
            Err(e) => {
                tracing::debug!("Failed to read entry {i} from {}: {e}", zip_path.display());
                continue;
            }
        };
        let name = entry.name().to_owned();
        let mode = entry.unix_mode();
        if mode.is_some_and(|m| m & 0o170000 == 0o120000) {
            let mut source = String::new();
            entry.read_to_string(&mut source)?;
            let link = normpath(&out_abs.join(&name));
            if !link.starts_with(&out_abs) {
                return Err(invalid(format!(
                    "Failed to extract file from the zip file. The '{name}' is invalid"
                )));
            }
            if !mount_symlinks {
                if Path::new(&source).is_absolute() {
                    tracing::warn!("Use --mount-symlinks to allow symlinks pointing outside the extraction directory.");
                    return Err(invalid("Failed to extract file from the zip file. A symlink has an absolute target which is not allowed"));
                }
                let target = normpath(&link.parent().unwrap_or(&out_abs).join(&source));
                if !target.starts_with(&out_abs) {
                    tracing::warn!("Symlink pointing outside the extraction directory. Use --mount-symlinks to allow symlinks pointing outside the extraction directory.");
                    return Err(invalid("Failed to extract file from the zip file. A symlink points outside the extraction directory"));
                }
            }
            if let Some(parent) = link.parent() {
                fs::create_dir_all(parent)?;
            }
            if fs::symlink_metadata(&link).is_ok() {
                fs::remove_file(&link)?;
            }
            #[cfg(unix)]
            std::os::unix::fs::symlink(&source, &link)?;
            continue;
        }
        // `ZipFile.extract`: the member path is sanitized (no absolute or `..` parts).
        let Some(rel) = entry.enclosed_name() else {
            tracing::debug!("Failed to extract '{name}' from {}", zip_path.display());
            continue;
        };
        let target = out_abs.join(rel);
        let r: io::Result<()> = (|| {
            if entry.is_dir() {
                fs::create_dir_all(&target)?;
            } else {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut f = fs::File::create(&target)?;
                io::copy(&mut entry, &mut f)?;
            }
            #[cfg(unix)]
            if let Some(m) = mode.filter(|m| *m & 0o7777 != 0) {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&target, fs::Permissions::from_mode(m & 0o7777))?;
            }
            Ok(())
        })();
        if let Err(e) = r {
            tracing::debug!(
                "Failed to extract '{name}' from {}: {e}",
                zip_path.display()
            );
        }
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
}
