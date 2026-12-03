//! File-system and process helpers. Upstream: `aws_lambda_builders/utils.py`.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use tracing::{debug, warn};

/// Python `fnmatch.fnmatchcase` (POSIX: no case folding). Supports `*`, `?`, `[seq]`, `[!seq]`.
pub fn fnmatch(name: &str, pattern: &str) -> bool {
    fn rec(n: &[char], p: &[char]) -> bool {
        match p.first() {
            None => n.is_empty(),
            Some('*') => (0..=n.len()).any(|i| rec(&n[i..], &p[1..])),
            Some('?') => !n.is_empty() && rec(&n[1..], &p[1..]),
            Some('[') => {
                // Find the closing bracket; an unterminated `[` is a literal, as in Python.
                let mut j = 1;
                if j < p.len() && p[j] == '!' {
                    j += 1;
                }
                if j < p.len() && p[j] == ']' {
                    j += 1;
                }
                while j < p.len() && p[j] != ']' {
                    j += 1;
                }
                if j >= p.len() {
                    return !n.is_empty() && n[0] == '[' && rec(&n[1..], &p[1..]);
                }
                let Some(&c) = n.first() else { return false };
                let (negate, set) = if p[1] == '!' {
                    (true, &p[2..j])
                } else {
                    (false, &p[1..j])
                };
                let mut hit = false;
                let mut k = 0;
                while k < set.len() {
                    if k + 2 < set.len() && set[k + 1] == '-' {
                        if set[k] <= c && c <= set[k + 2] {
                            hit = true;
                        }
                        k += 3;
                    } else {
                        if set[k] == c {
                            hit = true;
                        }
                        k += 1;
                    }
                }
                hit != negate && rec(&n[1..], &p[j + 1..])
            }
            Some(&lit) => n.first() == Some(&lit) && rec(&n[1..], &p[1..]),
        }
    }
    let n: Vec<char> = name.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    rec(&n, &p)
}

/// `os.listdir` keeping names as raw `OsString`s (Python round-trips non-UTF-8 names through
/// surrogateescape), in directory order. Use this wherever a name is joined back into a path.
pub fn listdir_os(path: &Path) -> io::Result<Vec<OsString>> {
    fs::read_dir(path)
        .map_err(|e| py_os_error(e, path))?
        .map(|e| e.map(|e| e.file_name()))
        .collect()
}

/// An OS error worded as Python's `OSError` str: `[Errno 2] No such file or directory: '<path>'`.
pub fn py_os_error(e: io::Error, path: &Path) -> io::Error {
    let Some(code) = e.raw_os_error() else {
        return e;
    };
    let text = e.to_string();
    let strerror = text
        .strip_suffix(&format!(" (os error {code})"))
        .unwrap_or(&text);
    io::Error::new(
        e.kind(),
        format!(
            "[Errno {code}] {strerror}: {}",
            py_str_repr(&path.display().to_string())
        ),
    )
}

/// `os.listdir` as UTF-8-lossy names, in directory order.
///
/// shortcut: a non-UTF-8 name becomes a path that does not exist; only the pip packager's name
/// parsing (wheel/sdist file names) uses this. Switch it to [`listdir_os`] if that ever matters.
pub fn listdir(path: &Path) -> io::Result<Vec<String>> {
    let mut out = Vec::new();
    for e in fs::read_dir(path)? {
        out.push(e?.file_name().to_string_lossy().into_owned());
    }
    Ok(out)
}

pub fn is_symlink(p: &Path) -> bool {
    fs::symlink_metadata(p)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

/// `shutil.copy2`: copy content + permissions, then access/modification times.
pub fn copy2(src: &Path, dst: &Path) -> io::Result<()> {
    let dst = if dst.is_dir() {
        dst.join(src.file_name().unwrap_or_default())
    } else {
        dst.to_path_buf()
    };
    // `shutil.copyfile` opens the source first, then the destination: the error names that file.
    fs::File::open(src).map_err(|e| py_os_error(e, src))?;
    fs::copy(src, &dst).map_err(|e| py_os_error(e, &dst))?;
    copystat(src, &dst);
    Ok(())
}

/// `str(OSError)` from `subprocess.Popen(argv, cwd=cwd)` failing: CPython names `cwd` when the
/// child's `chdir` failed, else the program as given (`args[0]`).
pub fn py_spawn_error(e: io::Error, program: &Path, cwd: Option<&Path>) -> io::Error {
    match cwd {
        Some(c) if !c.is_dir() => py_os_error(e, c),
        _ => py_os_error(e, program),
    }
}

/// `shutil.copystat`, best effort (upstream swallows the error for directories).
pub fn copystat(src: &Path, dst: &Path) {
    if let Ok(meta) = fs::metadata(src) {
        let atime = filetime::FileTime::from_last_access_time(&meta);
        let mtime = filetime::FileTime::from_last_modification_time(&meta);
        let _ = filetime::set_file_times(dst, atime, mtime);
        let _ = fs::set_permissions(dst, meta.permissions());
    }
}

/// `shutil.rmtree` that also accepts a symlink to a directory by unlinking it.
pub fn remove_path(p: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(p)?;
    if meta.is_dir() {
        fs::remove_dir_all(p)
    } else {
        fs::remove_file(p)
    }
}

pub(crate) fn materialize_symlinked_destination(destination: &Path) -> io::Result<()> {
    if !is_symlink(destination) {
        return Ok(());
    }
    debug!(
        "Replacing symlinked destination {} with a real copy before copying into it",
        destination.display()
    );
    let target = fs::canonicalize(destination);
    fs::remove_file(destination)?;
    if let Ok(target) = target {
        if target.is_dir() {
            copytree(&target, destination, &[], false)?;
        } else if target.is_file() {
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            copy2(&target, destination)?;
        }
    }
    Ok(())
}

/// `utils.copytree(source, destination, ignore=shutil.ignore_patterns(*excludes), maintain_symlinks)`.
///
/// Unlike `shutil.copytree` the destination may exist. Ignore patterns are matched against the
/// basename at every depth. A destination that is itself a symlink is replaced by a real copy first.
pub fn copytree(
    source: &Path,
    destination: &Path,
    excludes: &[String],
    maintain_symlinks: bool,
) -> io::Result<()> {
    if !source.exists() {
        warn!(
            "Skipping copy operation since source {} does not exist",
            source.display()
        );
        return Ok(());
    }
    materialize_symlinked_destination(destination)?;
    if !destination.exists() {
        debug!("Creating target folders at {}", destination.display());
        fs::create_dir_all(destination)?;
        copystat(source, destination);
    }
    for name in listdir_os(source)? {
        // Patterns are matched on the lossy form; a U+FFFD never equals a pattern literal, just as
        // a surrogate escape does not upstream.
        let lossy = name.to_string_lossy();
        if excludes.iter().any(|p| fnmatch(&lossy, p)) {
            debug!("File ({lossy}) is in ignored set, skipping it");
            continue;
        }
        let new_source = source.join(&name);
        let new_destination = destination.join(&name);
        if is_symlink(&new_source) && maintain_symlinks {
            let linkto = fs::read_link(&new_source)?;
            create_symlink_or_copy(&linkto, &new_destination)?;
        } else if new_source.is_dir() {
            copytree(&new_source, &new_destination, excludes, maintain_symlinks)?;
        } else {
            if is_symlink(&new_destination) {
                fs::remove_file(&new_destination)?;
            }
            debug!(
                "Copying source file ({}) to destination ({})",
                new_source.display(),
                new_destination.display()
            );
            copy2(&new_source, &new_destination)?;
        }
    }
    Ok(())
}

/// `shutil.copytree(source, destination, symlinks=True)`: the destination must not exist (its
/// parents are created); symlinks are recreated with their link text unchanged, dangling ones
/// included. This is what `shutil.move` uses, unlike [`copytree`] (upstream `utils.copytree`),
/// whose `maintain_symlinks` rewrites links to absolute paths.
pub fn copytree_keep_links(source: &Path, destination: &Path) -> io::Result<()> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::create_dir(destination)?;
    for e in fs::read_dir(source)? {
        let e = e?;
        let (s, d) = (e.path(), destination.join(e.file_name()));
        let ft = e.file_type()?;
        if ft.is_symlink() {
            symlink(&fs::read_link(&s)?, &d)?;
            // `copystat(follow_symlinks=False)`: times only, Linux has no lchmod.
            if let Ok(meta) = fs::symlink_metadata(&s) {
                let _ = filetime::set_symlink_file_times(
                    &d,
                    filetime::FileTime::from_last_access_time(&meta),
                    filetime::FileTime::from_last_modification_time(&meta),
                );
            }
        } else if ft.is_dir() {
            copytree_keep_links(&s, &d)?;
        } else {
            copy2(&s, &d)?;
        }
    }
    copystat(source, destination);
    Ok(())
}

/// `os.path.abspath`: absolute and lexically normalised, without resolving symlinks.
pub fn abspath(p: &Path) -> PathBuf {
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    normpath(&joined)
}

/// `os.path.normpath` (POSIX).
pub fn normpath(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// `os.path.realpath`: resolve symlinks as far as the path exists, keep the rest lexically.
pub fn realpath(p: &Path) -> PathBuf {
    let abs = abspath(p);
    if let Ok(c) = fs::canonicalize(&abs) {
        return c;
    }
    let mut existing = abs.clone();
    let mut tail = Vec::new();
    while !existing.exists() {
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name.to_os_string());
                existing = parent.to_path_buf();
            }
            _ => return abs,
        }
    }
    let mut out = fs::canonicalize(&existing).unwrap_or(existing);
    for t in tail.into_iter().rev() {
        out.push(t);
    }
    out
}

/// `utils.create_symlink_or_copy`: symlink `destination -> abspath(source)`, falling back to copying
/// when symlinks are not permitted. An existing symlink at `destination` is left alone.
pub fn create_symlink_or_copy(source: &Path, destination: &Path) -> io::Result<()> {
    debug!(
        "Creating symlink; source: {}, destination: {}",
        source.display(),
        destination.display()
    );
    if destination.exists() && is_symlink(destination) {
        debug!(
            "Symlink between {} and {} already exists, skipping",
            source.display(),
            destination.display()
        );
        return Ok(());
    }
    match symlink(&abspath(source), &abspath(destination)) {
        Ok(()) => Ok(()),
        Err(ex) => {
            warn!(
                "Symbolic link creation failed, falling back to copying files instead. To optimize speed, \
                 consider enabling the necessary settings or privileges on your system to support symbolic links. ({ex})"
            );
            if is_symlink(destination) {
                fs::remove_file(destination)?;
            }
            if source.is_dir() {
                copytree(source, destination, &[], false)
            } else if source.is_file() {
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent)?;
                }
                copy2(source, destination)
            } else {
                warn!(
                    "Skipping copy operation since source {} does not exist",
                    source.display()
                );
                Ok(())
            }
        }
    }
}

#[cfg(unix)]
pub(crate) fn symlink(src: &Path, dst: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(src, dst)
}

#[cfg(windows)]
pub(crate) fn symlink(src: &Path, dst: &Path) -> io::Result<()> {
    if src.is_dir() {
        std::os::windows::fs::symlink_dir(src, dst)
    } else {
        std::os::windows::fs::symlink_file(src, dst)
    }
}

/// `utils.which`: every match for `cmd` on `executable_search_paths` + `PATH`, in order.
pub fn which(cmd: &str, executable_search_paths: &[PathBuf]) -> Vec<PathBuf> {
    fn access_check(p: &Path) -> bool {
        let Ok(meta) = fs::metadata(p) else {
            return false;
        };
        if meta.is_dir() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    }
    let cmd_path = Path::new(cmd);
    if cmd_path.parent().is_some_and(|p| !p.as_os_str().is_empty()) {
        return if access_check(cmd_path) {
            vec![cmd_path.to_path_buf()]
        } else {
            vec![]
        };
    }
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = executable_search_paths.to_vec();
    dirs.extend(std::env::split_paths(&path_var));
    let files: Vec<String> = if cfg!(windows) {
        let pathext = std::env::var("PATHEXT").unwrap_or_default();
        let exts: Vec<&str> = pathext.split(';').collect();
        if exts
            .iter()
            .any(|e| !e.is_empty() && cmd.to_lowercase().ends_with(&e.to_lowercase()))
        {
            vec![cmd.to_string()]
        } else {
            exts.iter().map(|e| format!("{cmd}{e}")).collect()
        }
    } else {
        vec![cmd.to_string()]
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for dir in dirs {
        if seen.insert(dir.clone()) {
            for f in &files {
                let candidate = dir.join(f);
                if access_check(&candidate) {
                    out.push(candidate);
                }
            }
        }
    }
    out
}

/// `os.path.commonpath([a, b]) == a` on absolute, normalised paths.
pub fn is_within_directory(directory: &Path, target: &Path) -> bool {
    abspath(target).starts_with(abspath(directory))
}

/// `utils.extract_tarfile`: extract a (gzip/bzip2/plain) tarball, refusing path traversal.
pub fn extract_tarfile(tarfile_path: &Path, unpack_dir: &Path) -> io::Result<()> {
    let open = || -> io::Result<tar::Archive<Box<dyn io::Read>>> {
        let f = fs::File::open(tarfile_path)?;
        let name = tarfile_path.to_string_lossy();
        let reader: Box<dyn io::Read> = if name.ends_with(".bz2") {
            Box::new(bzip2::read::BzDecoder::new(f))
        } else if name.ends_with(".tar") {
            Box::new(f)
        } else {
            Box::new(flate2::read::GzDecoder::new(f))
        };
        Ok(tar::Archive::new(reader))
    };
    extract_tar_data(open, unpack_dir)
}

/// The body upstream's `extract_tarfile`s share (aws-lambda-builders `utils.py`, aws-sam-cli
/// `samcli/lib/utils/tar.py`): the path-traversal check over every member, then
/// `tar.extractall(unpack_dir, filter="data")`. `open` is called once per pass.
///
/// The "data" filter (`tarfile._get_filtered_attrs`, Python 3.12.14) runs on each member as
/// it is extracted, against what earlier members already put on disk, so a link through an
/// earlier link (`x -> .`, then `x/y -> ..`) is refused. A refused member stops the
/// extraction; earlier members stay written, as with `extractall`. Errors read as Python's
/// `str(tarfile.FilterError)`.
pub fn extract_tar_data<R: io::Read>(
    open: impl Fn() -> io::Result<tar::Archive<R>>,
    unpack_dir: &Path,
) -> io::Result<()> {
    for entry in open()?.entries()? {
        let member = entry?.path()?.into_owned();
        if !is_within_directory(unpack_dir, &unpack_dir.join(&member)) {
            return Err(io::Error::other("Attempted Path Traversal in Tar File"));
        }
    }
    fs::create_dir_all(unpack_dir)?;
    let dest = realpath_allow_missing(&std::path::absolute(unpack_dir)?)?;
    let mut archive = open()?;
    archive.set_preserve_mtime(true);
    archive.set_preserve_permissions(false);
    let mut dirs = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        // tarfile consumes these headers itself; they are never members.
        if kind.is_pax_global_extensions()
            || kind.is_pax_local_extensions()
            || kind.is_gnu_longname()
            || kind.is_gnu_longlink()
        {
            continue;
        }
        let f = data_filter(&entry, &dest)?;
        if kind.is_dir() {
            if f.target != dest {
                fs::create_dir_all(&f.target)?;
                dirs.push((f.target, entry.header().mtime().ok()));
            }
        } else if kind.is_symlink() || kind.is_hard_link() {
            let link = f.linkname.unwrap_or_default();
            let parent = realpath_allow_missing(&dest.join(f.name.parent().unwrap_or(&f.name)))?;
            let at = match f.name.file_name() {
                Some(n) => parent.join(n),
                None => continue,
            };
            fs::create_dir_all(&parent)?;
            if fs::symlink_metadata(&at).is_ok() {
                fs::remove_file(&at)?;
            }
            if kind.is_symlink() {
                symlink(&link, &at)?;
                if let Some(t) = entry.header().mtime().ok().map(tar_mtime) {
                    filetime::set_symlink_file_times(&at, t, t)?;
                }
            } else {
                fs::hard_link(dest.join(&link), &at)?;
                set_mode(&at, f.mode)?;
            }
        } else {
            if let Some(p) = f.target.parent() {
                fs::create_dir_all(p)?;
            }
            entry.unpack(&f.target)?;
            set_mode(&f.target, f.mode)?;
        }
    }
    // `extractall` sets directory attributes last, deepest first; "data" keeps the default
    // mode, so only the mtime is set.
    dirs.sort_by(|a, b| b.0.cmp(&a.0));
    for (dir, mtime) in dirs {
        if let Some(t) = mtime.map(tar_mtime) {
            filetime::set_file_mtime(&dir, t)?;
        }
    }
    Ok(())
}

/// The `tar` crate's mtime rule (0 becomes 1), kept for the members sam-rs writes itself.
fn tar_mtime(m: u64) -> filetime::FileTime {
    filetime::FileTime::from_unix_time(m.max(1) as i64, 0)
}

#[cfg(unix)]
fn set_mode(p: &Path, mode: Option<u32>) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    match mode {
        Some(m) => fs::set_permissions(p, fs::Permissions::from_mode(m)),
        None => Ok(()),
    }
}

#[cfg(not(unix))]
fn set_mode(_: &Path, _: Option<u32>) -> io::Result<()> {
    Ok(())
}

/// One member after tarfile's `data_filter`.
struct Filtered {
    /// The member name with leading `/` stripped.
    name: PathBuf,
    /// `realpath(join(dest, name), strict=ALLOW_MISSING)`.
    target: PathBuf,
    /// The mode to set (`None`: leave the default).
    mode: Option<u32>,
    /// `normpath(linkname)` for links.
    linkname: Option<PathBuf>,
}

/// `tarfile._get_filtered_attrs(member, dest, for_data=True)` (Python 3.12.14): the same
/// checks in the same order, worded as the `FilterError` subclasses' messages.
fn data_filter<R: io::Read>(entry: &tar::Entry<R>, dest: &Path) -> io::Result<Filtered> {
    let raw = entry.path()?;
    let shown = raw.to_string_lossy();
    // tarfile strips trailing slashes from member names.
    let shown = shown.trim_end_matches('/');
    let rel: PathBuf = raw
        .components()
        .filter(|c| !matches!(c, Component::RootDir | Component::Prefix(_)))
        .collect();
    let repr = || py_str_repr(shown);
    let target = realpath_allow_missing(&dest.join(&rel))?;
    if !target.starts_with(dest) {
        return Err(io::Error::other(format!(
            "{} would be extracted to {}, which is outside the destination",
            repr(),
            py_str_repr(&target.to_string_lossy())
        )));
    }
    let kind = entry.header().entry_type();
    let is_reg = matches!(
        kind,
        tar::EntryType::Regular | tar::EntryType::Continuous | tar::EntryType::GNUSparse
    );
    let mode = match entry.header().mode() {
        Ok(m) => {
            let mut m = m & 0o755;
            if is_reg || kind.is_hard_link() {
                if m & 0o100 == 0 {
                    m &= !0o111;
                }
                Some(m | 0o600)
            } else if kind.is_dir() || kind.is_symlink() {
                None
            } else {
                return Err(io::Error::other(format!("{} is a special file", repr())));
            }
        }
        Err(_) => None,
    };
    let mut linkname = None;
    if kind.is_symlink() || kind.is_hard_link() {
        let link = entry.link_name()?.unwrap_or_default().into_owned();
        if link.is_absolute() {
            return Err(io::Error::other(format!(
                "{} is a link to an absolute path",
                repr()
            )));
        }
        if target == dest {
            return Err(io::Error::other(format!(
                "{} would be extracted to {}, which is outside the destination",
                repr(),
                py_str_repr(&target.to_string_lossy())
            )));
        }
        let normalized = normpath_relative(&link);
        // A symlink resolves from its own directory, a hard link from the archive root.
        let base = if kind.is_symlink() {
            dest.join(rel.parent().unwrap_or(Path::new("")))
        } else {
            dest.to_path_buf()
        };
        let resolved = realpath_allow_missing(&base.join(&normalized))?;
        if !resolved.starts_with(dest) {
            return Err(io::Error::other(format!(
                "{} would link to {}, which is outside the destination",
                repr(),
                py_str_repr(&resolved.to_string_lossy())
            )));
        }
        linkname = Some(normalized);
    }
    Ok(Filtered {
        name: rel,
        target,
        mode,
        linkname,
    })
}

/// POSIX `os.path.normpath` of a relative path: leading `..` are kept (`../../x` stays
/// `../../x`, which [`normpath`] would shorten).
fn normpath_relative(p: &Path) -> PathBuf {
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    for c in p.components() {
        match c {
            Component::Normal(n) => parts.push(n),
            Component::ParentDir if parts.last().is_some_and(|l| *l != "..") => {
                parts.pop();
            }
            Component::ParentDir => parts.push("..".as_ref()),
            _ => {}
        }
    }
    if parts.is_empty() {
        PathBuf::from(".")
    } else {
        parts.iter().collect()
    }
}

/// `os.path.realpath(p, strict=os.path.ALLOW_MISSING)` (Python 3.12.14 `posixpath`) for an
/// absolute `p`: links are resolved component by component against the disk, `..` applies
/// to the resolved prefix, missing components are kept as they are, and a link loop is an
/// error (ELOOP).
pub fn realpath_allow_missing(p: &Path) -> io::Result<PathBuf> {
    let mut out = PathBuf::from("/");
    let mut seen = std::collections::HashMap::new();
    join_realpath(&mut out, p, &mut seen)?;
    Ok(out)
}

fn join_realpath(
    path: &mut PathBuf,
    rest: &Path,
    seen: &mut std::collections::HashMap<PathBuf, Option<PathBuf>>,
) -> io::Result<()> {
    if rest.is_absolute() {
        *path = PathBuf::from("/");
    }
    for c in rest.components() {
        let name = match c {
            Component::Normal(n) => n,
            Component::ParentDir => {
                path.pop();
                continue;
            }
            _ => continue,
        };
        let new = path.join(name);
        let is_link = match fs::symlink_metadata(&new) {
            Ok(m) => m.file_type().is_symlink(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(py_os_error(e, &new)),
        };
        if !is_link {
            *path = new;
            continue;
        }
        match seen.get(&new) {
            Some(Some(resolved)) => {
                *path = resolved.clone();
                continue;
            }
            // A loop: upstream raises `os.stat(newpath)`'s ELOOP.
            Some(None) => {
                let e = fs::metadata(&new)
                    .err()
                    .unwrap_or_else(|| io::Error::other("symbolic link loop"));
                return Err(py_os_error(e, &new));
            }
            None => {}
        }
        seen.insert(new.clone(), None);
        let target = fs::read_link(&new).map_err(|e| py_os_error(e, &new))?;
        join_realpath(path, &target, seen)?;
        seen.insert(new, Some(path.clone()));
    }
    Ok(())
}

/// Python `repr()` of a list of strings, e.g. `['/usr/bin/python3', '/bin/python3']`.
pub fn py_list_repr<S: AsRef<str>>(items: &[S]) -> String {
    let inner: Vec<String> = items.iter().map(|s| py_str_repr(s.as_ref())).collect();
    format!("[{}]", inner.join(", "))
}

/// Python `repr()` of a str (single quotes unless the string contains one and no double quote).
pub fn py_str_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

#[cfg(test)]
mod tests {
    /// F7 (review r4): the texts CPython 3.x gives for these failures (checked with `python3 -I`).
    #[test]
    fn spawn_and_copy_errors_read_like_python_oserror() {
        use std::path::Path;
        use std::process::Command;
        let spawn = |prog: &str, cwd: &str| {
            let e = Command::new(prog).current_dir(cwd).spawn().unwrap_err();
            super::py_spawn_error(e, Path::new(prog), Some(Path::new(cwd))).to_string()
        };
        assert_eq!(
            spawn("make", "/nonexist-wd"),
            "[Errno 2] No such file or directory: '/nonexist-wd'"
        );
        assert_eq!(
            spawn("/nonexist/make", "/"),
            "[Errno 2] No such file or directory: '/nonexist/make'"
        );
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        std::fs::write(&src, "x").unwrap();
        let missing = t.path().join("missing");
        let e = super::copy2(&missing, &t.path().join("d")).unwrap_err();
        assert_eq!(
            e.to_string(),
            format!(
                "[Errno 2] No such file or directory: '{}'",
                missing.display()
            )
        );
        let dst = t.path().join("nodir/x");
        let e = super::copy2(&src, &dst).unwrap_err();
        assert_eq!(
            e.to_string(),
            format!("[Errno 2] No such file or directory: '{}'", dst.display())
        );
    }

    #[test]
    fn listdir_errors_read_like_python_oserror() {
        let e = super::listdir_os(std::path::Path::new("/no/such/dir")).unwrap_err();
        assert_eq!(
            e.to_string(),
            "[Errno 2] No such file or directory: '/no/such/dir'"
        );
    }

    use super::*;

    #[test]
    fn fnmatch_matches_python_semantics() {
        assert!(fnmatch("a.pyc", "*.pyc"));
        assert!(!fnmatch("a.pyc.txt", "*.pyc"));
        assert!(fnmatch("__pycache__", "__pycache__"));
        assert!(fnmatch("x.egg-info", "*.egg-info"));
        assert!(fnmatch("a", "?"));
        assert!(fnmatch("b", "[abc]"));
        assert!(!fnmatch("d", "[abc]"));
        assert!(fnmatch("d", "[!abc]"));
        assert!(fnmatch("5", "[0-9]"));
        assert!(fnmatch("[", "["));
        assert!(!fnmatch("ENV", "env"));
    }

    #[test]
    fn copytree_ignores_patterns_at_every_depth_and_merges() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        fs::create_dir_all(src.join("pkg/__pycache__")).unwrap();
        fs::write(src.join("pkg/a.py"), "a").unwrap();
        fs::write(src.join("pkg/a.pyc"), "c").unwrap();
        fs::write(src.join("pkg/__pycache__/x"), "x").unwrap();
        let dst = t.path().join("dst");
        fs::create_dir_all(&dst).unwrap();
        fs::write(dst.join("keep"), "k").unwrap();
        copytree(&src, &dst, &["*.pyc".into(), "__pycache__".into()], false).unwrap();
        assert!(dst.join("pkg/a.py").is_file());
        assert!(!dst.join("pkg/a.pyc").exists());
        assert!(!dst.join("pkg/__pycache__").exists());
        assert!(dst.join("keep").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn copytree_maintains_symlinks_and_materialises_linked_destination() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("f"), "f").unwrap();
        std::os::unix::fs::symlink("f", src.join("l")).unwrap();
        let shared = t.path().join("shared");
        fs::create_dir_all(&shared).unwrap();
        fs::write(shared.join("s"), "s").unwrap();
        let dst = t.path().join("dst");
        std::os::unix::fs::symlink(&shared, &dst).unwrap();
        copytree(&src, &dst, &[], true).unwrap();
        assert!(!is_symlink(&dst), "destination link replaced by a real dir");
        assert!(dst.join("s").is_file());
        assert!(is_symlink(&dst.join("l")));
        assert!(
            !shared.join("f").exists(),
            "nothing written through the link"
        );
    }

    /// M4: non-UTF-8 names survive copy and cleanup.
    #[cfg(unix)]
    #[test]
    fn non_utf8_names_are_copied_and_cleaned() {
        use std::os::unix::ffi::OsStrExt;
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        let bad = std::ffi::OsStr::from_bytes(b"bad\xff.js");
        fs::create_dir_all(src.join(bad)).unwrap();
        fs::write(src.join(bad).join(bad), "x").unwrap();
        let dst = t.path().join("dst");
        copytree(&src, &dst, &["*.pyc".into()], false).unwrap();
        assert_eq!(fs::read(dst.join(bad).join(bad)).unwrap(), b"x");
        assert_eq!(listdir_os(&dst).unwrap(), vec![bad.to_os_string()]);
        crate::actions::Action::execute(&crate::actions::CleanUpAction {
            target_dir: dst.clone(),
        })
        .unwrap();
        assert!(listdir_os(&dst).unwrap().is_empty());
    }

    #[test]
    fn py_reprs() {
        assert_eq!(py_list_repr(&["/a", "b'c"]), "['/a', \"b'c\"]");
        assert_eq!(py_list_repr::<&str>(&[]), "[]");
    }

    fn tar_with_link(
        kind: tar::EntryType,
        name: &str,
        target: &str,
    ) -> (tempfile::TempDir, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let tgz = t.path().join("links.tgz");
        let f = fs::File::create(&tgz).unwrap();
        let enc = flate2::write::GzEncoder::new(f, flate2::Compression::default());
        let mut b = tar::Builder::new(enc);
        let mut d = tar::Header::new_gnu();
        d.set_entry_type(tar::EntryType::Directory);
        d.set_mode(0o755);
        d.set_size(0);
        b.append_data(&mut d, "package/sub", &[][..]).unwrap();
        let mut f = tar::Header::new_gnu();
        f.set_mode(0o644);
        f.set_size(1);
        b.append_data(&mut f, "package/sub/f", &b"x"[..]).unwrap();
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_mode(0o777);
        h.set_size(0);
        b.append_link(&mut h, name, target).unwrap();
        b.into_inner().unwrap().finish().unwrap();
        (t, tgz)
    }

    /// M2: the "data" filter's link checks.
    #[cfg(unix)]
    #[test]
    fn tar_links_outside_the_destination_are_refused() {
        use tar::EntryType::{Link, Symlink};
        for (kind, name, target, msg) in [
            (Symlink, "package/abs", "/etc/passwd", "absolute path"),
            (
                Symlink,
                "package/up",
                "../../secret",
                "outside the destination",
            ),
            (
                Symlink,
                "package/sub/up",
                "../../../secret",
                "outside the destination",
            ),
            (Link, "package/hard", "../secret", "outside the destination"),
        ] {
            let (t, tgz) = tar_with_link(kind, name, target);
            let out = t.path().join("out");
            let err = extract_tarfile(&tgz, &out).unwrap_err().to_string();
            assert!(err.contains(msg), "{name}: {err}");
            // As `extractall`, the members before the refused one are written; the link is not.
            assert!(
                fs::symlink_metadata(out.join(name)).is_err(),
                "{name}: link written"
            );
        }
        // Links that stay inside are extracted.
        let (t, tgz) = tar_with_link(Symlink, "package/ok", "sub/f");
        let out = t.path().join("out");
        extract_tarfile(&tgz, &out).unwrap();
        assert_eq!(fs::read(out.join("package/ok")).unwrap(), b"x");
        let (t, tgz) = tar_with_link(Link, "package/hard", "package/sub/f");
        let out = t.path().join("out");
        extract_tarfile(&tgz, &out).unwrap();
        assert_eq!(fs::read(out.join("package/hard")).unwrap(), b"x");
    }

    /// A plain tar of `(name, kind, link target or mode)` members, GNU headers.
    fn plain_tar(members: &[(&str, tar::EntryType, &str, u32)]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (name, kind, link, mode) in members {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(*kind);
            h.set_mode(*mode);
            if kind.is_symlink() || kind.is_hard_link() {
                h.set_size(0);
                b.append_link(&mut h, name, link).unwrap();
            } else if *kind == tar::EntryType::Regular {
                h.set_size(2);
                b.append_data(&mut h, name, &b"#!"[..]).unwrap();
            } else {
                h.set_size(0);
                b.append_data(&mut h, name, &[][..]).unwrap();
            }
        }
        b.into_inner().unwrap()
    }

    fn extract_bytes(bytes: &[u8], out: &Path) -> io::Result<()> {
        extract_tar_data(|| Ok(tar::Archive::new(io::Cursor::new(bytes))), out)
    }

    /// r24 F02 PoC (`tar_link_escape::chained_symlink_escapes_unpack_dir`): `x -> .` then
    /// `x/y -> ..` passed the old lexical check and left `out/y` pointing at the unpack dir's
    /// parent. The link is now resolved against the disk, as `filter="data"` does, and
    /// refused with Python 3.12's `LinkOutsideDestinationError` text.
    #[cfg(unix)]
    #[test]
    fn tar_chained_symlink_escape_is_refused() {
        use tar::EntryType::Symlink;
        let t = tempfile::tempdir().unwrap();
        let tarball = t.path().join("evil.tar");
        fs::write(
            &tarball,
            plain_tar(&[("x", Symlink, ".", 0o777), ("x/y", Symlink, "..", 0o777)]),
        )
        .unwrap();
        let out = t.path().join("out");
        let err = extract_tarfile(&tarball, &out).unwrap_err().to_string();
        let parent = fs::canonicalize(t.path()).unwrap();
        assert_eq!(
            err,
            format!(
                "'x/y' would link to '{}', which is outside the destination",
                parent.display()
            )
        );
        assert!(fs::symlink_metadata(out.join("y")).is_err());
        assert!(fs::symlink_metadata(out.join("x")).unwrap().is_symlink());
    }

    /// r24 F01 PoC (`container_copy_out::absolute_symlink_and_setuid_survive`): an absolute
    /// symlink is refused and file modes go through the "data" filter (`& 0o755`, no
    /// setuid/setgid/sticky, group/other write cleared, user rw kept), as Python 3.12.14 does
    /// (`suid` 0o4755 -> 0o755, `noexec` 0o4646 -> 0o644, `gw` 0o777 -> 0o755, `ro` 0o444 ->
    /// 0o644, `gx` 0o614 -> 0o604, checked with `tarfile.extractall(filter="data")`).
    #[cfg(unix)]
    #[test]
    fn tar_data_filter_refuses_absolute_links_and_strips_mode_bits() {
        use std::os::unix::fs::PermissionsExt;
        use tar::EntryType::{Fifo, Regular, Symlink};
        let t = tempfile::tempdir().unwrap();
        let out = t.path().join("build");
        let abs = plain_tar(&[("artifacts/creds", Symlink, "/etc/hostname", 0o777)]);
        let err = extract_bytes(&abs, &out).unwrap_err().to_string();
        assert_eq!(err, "'artifacts/creds' is a link to an absolute path");
        assert!(fs::symlink_metadata(out.join("artifacts/creds")).is_err());

        let modes = [
            ("suid", 0o4755, 0o755),
            ("noexec", 0o4646, 0o644),
            ("gw", 0o777, 0o755),
            ("ro", 0o444, 0o644),
            ("gx", 0o614, 0o604),
        ];
        let members: Vec<(String, u32)> = modes
            .iter()
            .map(|(n, m, _)| (format!("artifacts/{n}"), *m))
            .collect();
        let refs: Vec<(&str, tar::EntryType, &str, u32)> = members
            .iter()
            .map(|(n, m)| (n.as_str(), Regular, "", *m))
            .collect();
        extract_bytes(&plain_tar(&refs), &out).unwrap();
        for (n, _, want) in modes {
            let got = fs::metadata(out.join("artifacts").join(n))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(got & 0o7777, want, "{n}");
        }

        let fifo = plain_tar(&[("p", Fifo, "", 0o644)]);
        let err = extract_bytes(&fifo, &out).unwrap_err().to_string();
        assert_eq!(err, "'p' is a special file");
        // A link member named `.` would replace the destination itself.
        let dot = plain_tar(&[(".", Symlink, "artifacts", 0o777)]);
        let err = extract_bytes(&dot, &out).unwrap_err().to_string();
        let dest = fs::canonicalize(&out).unwrap();
        assert_eq!(
            err,
            format!(
                "'.' would be extracted to '{}', which is outside the destination",
                dest.display()
            )
        );
    }

    /// Valid archives come out as before: in-tree symlinks (normalised as the filter does),
    /// hard links, nested dirs, executable bits and mtimes.
    #[cfg(unix)]
    #[test]
    fn tar_data_filter_keeps_valid_archives() {
        use std::os::unix::fs::PermissionsExt;
        use tar::EntryType::{Directory, Link, Regular, Symlink};
        let t = tempfile::tempdir().unwrap();
        let out = t.path().join("o");
        let bytes = plain_tar(&[
            ("./", Directory, "", 0o755),
            ("./node_modules/", Directory, "", 0o755),
            ("./node_modules/a/", Directory, "", 0o700),
            ("./node_modules/a/cli.js", Regular, "", 0o755),
            ("./node_modules/.bin/", Directory, "", 0o755),
            ("./node_modules/.bin/a", Symlink, "../a/./cli.js", 0o777),
            (
                "./node_modules/a/copy.js",
                Link,
                "node_modules/a/cli.js",
                0o755,
            ),
        ]);
        extract_bytes(&bytes, &out).unwrap();
        assert_eq!(
            fs::read_link(out.join("node_modules/.bin/a")).unwrap(),
            Path::new("../a/cli.js")
        );
        assert_eq!(fs::read(out.join("node_modules/.bin/a")).unwrap(), b"#!");
        assert_eq!(fs::read(out.join("node_modules/a/copy.js")).unwrap(), b"#!");
        let mode = |p: &str| fs::metadata(out.join(p)).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode("node_modules/a/cli.js"), 0o755);
        let mtime = fs::metadata(out.join("node_modules/a/cli.js"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(
            mtime,
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1)
        );
    }

    #[cfg(unix)]
    #[test]
    fn realpath_allow_missing_resolves_against_the_disk() {
        let t = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(t.path()).unwrap();
        fs::create_dir_all(root.join("d/e")).unwrap();
        std::os::unix::fs::symlink("d/e", root.join("l")).unwrap();
        std::os::unix::fs::symlink("loop", root.join("loop")).unwrap();
        let r = |p: &str| realpath_allow_missing(&root.join(p)).unwrap();
        assert_eq!(r("l/.."), root.join("d"));
        assert_eq!(r("l/missing/../x"), root.join("d/e/x"));
        assert_eq!(r("missing/../l"), root.join("d/e"));
        let err = realpath_allow_missing(&root.join("loop/x")).unwrap_err();
        assert!(
            err.to_string()
                .contains("Too many levels of symbolic links"),
            "{err}"
        );
    }

    #[test]
    fn tar_traversal_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let tgz = t.path().join("evil.tgz");
        {
            let f = fs::File::create(&tgz).unwrap();
            let enc = flate2::write::GzEncoder::new(f, flate2::Compression::default());
            let mut b = tar::Builder::new(enc);
            let mut h = tar::Header::new_gnu();
            let data = b"x";
            h.set_size(1);
            h.set_mode(0o644);
            // Bypass the builder's own path validation to forge a `../` member.
            h.as_gnu_mut().unwrap().name[..7].copy_from_slice(b"../evil");
            h.set_cksum();
            b.append(&h, &data[..]).unwrap();
            b.into_inner().unwrap().finish().unwrap();
        }
        let out = t.path().join("out");
        let err = extract_tarfile(&tgz, &out).unwrap_err();
        assert!(err.to_string().contains("Path Traversal"));
        assert!(!t.path().join("evil").exists());
    }
}
