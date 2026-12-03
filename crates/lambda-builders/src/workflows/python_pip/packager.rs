//! Installs packages using pip. Upstream: `workflows/python_pip/packager.py` and `compat.py`
//! (a fork of Chalice's dependency builder).
//!
//! pip downloads everything it can; wheels are then sorted into Lambda-compatible and incompatible
//! by their PEP 425 tags (implementation `cp3*`/`py3`, abi `none`/`abi3`/`cpXY`, and a manylinux
//! platform within the runtime's glibc); incompatible ones get a targeted
//! `pip download --only-binary=:all: --platform ...` and sdists are built with `pip wheel`
//! (first normally, then with C compilation disabled). Compatible wheels are unzipped into the target.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use regex::Regex;
use tracing::{debug, warn};

use crate::runtimes::Architecture;
use crate::utils::{copy2, extract_tarfile, listdir, listdir_os, py_str_repr};

/// Upstream `PackagerError` and subclasses, with their `str()` forms.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PackagerError {
    #[error("{0}")]
    InvalidSourceDistributionName(String),
    /// `MissingDependencyError(missing)`: `str()` is the Python repr of the set of packages.
    #[error("{}", fmt_missing(.0))]
    MissingDependency(Vec<Package>),
    #[error("Could not satisfy the requirement: {0}")]
    NoSuchPackage(String),
    #[error("{0}")]
    PackageDownload(String),
    #[error("'{0}' version of python is not supported")]
    UnsupportedPythonVersion(String),
    #[error("Unable to retrieve name/version for package: {0}")]
    UnsupportedPackage(String),
    #[error("{0}")]
    Io(String),
}

fn fmt_missing(pkgs: &[Package]) -> String {
    let items: Vec<String> = pkgs.iter().map(|p| p.to_string()).collect();
    format!("{{{}}}", items.join(", "))
}

impl From<std::io::Error> for PackagerError {
    fn from(e: std::io::Error) -> Self {
        PackagerError::Io(e.to_string())
    }
}

/// `get_lambda_abi`
pub fn get_lambda_abi(runtime: &str) -> Result<&'static str, PackagerError> {
    Ok(match runtime {
        "python3.8" => "cp38",
        "python3.9" => "cp39",
        "python3.10" => "cp310",
        "python3.11" => "cp311",
        "python3.12" => "cp312",
        "python3.13" => "cp313",
        "python3.14" => "cp314",
        "python3.15" => "cp315",
        other => return Err(PackagerError::UnsupportedPythonVersion(other.to_string())),
    })
}

const COMPATIBLE_PLATFORM_ARM64: &[&str] = &[
    "any",
    "linux_aarch64",
    "manylinux2014_aarch64",
    "manylinux_2_17_aarch64",
    "manylinux_2_28_aarch64",
    "manylinux_2_34_aarch64",
];

const COMPATIBLE_PLATFORM_X86_64: &[&str] = &[
    "any",
    "linux_x86_64",
    "manylinux1_x86_64",
    "manylinux2010_x86_64",
    "manylinux2014_x86_64",
    "manylinux_2_17_x86_64",
    "manylinux_2_28_x86_64",
    "manylinux_2_34_x86_64",
];

fn manylinux_legacy(platform: &str) -> &str {
    match platform {
        "manylinux1_x86_64" => "manylinux_2_5_x86_64",
        "manylinux2010_x86_64" => "manylinux_2_12_x86_64",
        "manylinux2014_aarch64" => "manylinux_2_17_aarch64",
        "manylinux2014_x86_64" => "manylinux_2_17_x86_64",
        other => other,
    }
}

const COMPATIBLE_PACKAGE_ALLOWLIST: &[&str] = &["sqlalchemy"];

/// `_RUNTIME_GLIBC`: glibc of the Lambda runtime for an abi; `_DEFAULT_GLIBC` otherwise.
fn runtime_glibc(abi: &str) -> (u32, u32) {
    match abi {
        "cp37m" => (2, 17),
        "cp38" | "cp39" | "cp310" | "cp311" => (2, 26),
        "cp312" | "cp313" | "cp314" | "cp315" => (2, 34),
        _ => (2, 17),
    }
}

/// `_GLIBC_TO_LATEST_MANYLINUX`
fn glibc_to_latest_manylinux(glibc: (u32, u32)) -> &'static str {
    match glibc {
        (2, 34) => "manylinux_2_34",
        _ => "manylinux_2_17",
    }
}

/// The pip invocation layer (`SubprocessPip.main`), a trait so tests can fake pip (upstream `FakePip`).
pub trait Pip {
    /// Run `pip <args>`; `env_vars: None` means the original environment. Returns `(rc, stdout, stderr)`.
    fn main(
        &self,
        args: &[String],
        env_vars: Option<HashMap<String, String>>,
        shim: &str,
    ) -> (i32, Vec<u8>, Vec<u8>);
}

/// `compat.pip_no_compile_c_env_vars` / `pip_no_compile_c_shim` (POSIX values; the Windows MSVC
/// monkey-patch shim is not ported).
pub fn pip_no_compile_c_env_vars() -> HashMap<String, String> {
    if cfg!(windows) {
        HashMap::new()
    } else {
        HashMap::from([("CC".to_string(), "/var/false".to_string())])
    }
}
pub const PIP_NO_COMPILE_C_SHIM: &str = "";

/// `OSUtils.original_environ`
pub fn original_environ() -> HashMap<String, String> {
    std::env::vars().collect()
}

/// `compat.pip_import_string`: how to import pip's `main` for the pip in `python_exe`.
pub fn pip_import_string(python_exe: &Path) -> Result<String, crate::LambdaBuilderError> {
    let missing = || crate::LambdaBuilderError::MissingPip {
        python_path: python_exe.display().to_string(),
    };
    let out = Command::new(python_exe)
        .args(["-c", "import pip; print(pip.__version__)"])
        .output()
        .map_err(|_| missing())?;
    if !out.status.success() {
        return Err(missing());
    }
    let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let mut parts = version.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    let (major, minor) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    Ok(if major == 9 {
        "from pip import main".to_string()
    } else if (major, minor) >= (19, 3) {
        "from pip._internal.main import main".to_string()
    } else {
        "from pip._internal import main".to_string()
    })
}

/// `SubprocessPip`: `python -c "<shim>import sys; <import>; sys.exit(main([...]))"`.
pub struct SubprocessPip {
    pub python_exe: PathBuf,
    pub import_string: String,
}

impl SubprocessPip {
    pub fn new(python_exe: &Path) -> Result<Self, crate::LambdaBuilderError> {
        Ok(Self {
            python_exe: python_exe.to_path_buf(),
            import_string: pip_import_string(python_exe)?,
        })
    }
}

impl Pip for SubprocessPip {
    fn main(
        &self,
        args: &[String],
        env_vars: Option<HashMap<String, String>>,
        shim: &str,
    ) -> (i32, Vec<u8>, Vec<u8>) {
        let list = format!(
            "[{}]",
            args.iter()
                .map(|a| py_str_repr(a))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let exec_string = format!(
            "{shim}import sys; {}; sys.exit(main({list}))",
            self.import_string
        );
        let mut cmd = Command::new(&self.python_exe);
        cmd.args(["-c", &exec_string]);
        cmd.env_clear()
            .envs(env_vars.unwrap_or_else(original_environ));
        match cmd.output() {
            Ok(o) => (o.status.code().unwrap_or(1), o.stdout, o.stderr),
            Err(e) => (1, vec![], e.to_string().into_bytes()),
        }
    }
}

/// `PipRunner`: the pip calls the dependency builder makes.
pub struct PipRunner<'a> {
    pub pip: &'a dyn Pip,
}

fn re(pattern: &'static str, cell: &'static OnceLock<Regex>) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("static regex"))
}

impl PipRunner<'_> {
    fn execute(
        &self,
        command: &str,
        args: Vec<String>,
        env_vars: Option<HashMap<String, String>>,
        shim: &str,
    ) -> (i32, Vec<u8>, Vec<u8>) {
        let mut main_args = vec![command.to_string()];
        main_args.extend(args);
        debug!("calling pip {}", main_args.join(" "));
        let (rc, out, err) = self.pip.main(&main_args, env_vars, shim);
        debug!("pip stdout: {}", String::from_utf8_lossy(&out));
        debug!("pip stderr: {}", String::from_utf8_lossy(&err));
        (rc, out, err)
    }

    /// Build an sdist (or local directory) into a wheel; failures surface later when categorising.
    pub fn build_wheel(&self, wheel: &str, directory: &Path, compile_c: bool) {
        let args = vec![
            "--no-deps".into(),
            "--wheel-dir".into(),
            directory.display().to_string(),
            wheel.to_string(),
        ];
        let mut env_vars = original_environ();
        let mut shim = "";
        if !compile_c {
            env_vars.extend(pip_no_compile_c_env_vars());
            shim = PIP_NO_COMPILE_C_SHIM;
        }
        self.execute("wheel", args, Some(env_vars), shim);
    }

    /// Download all dependencies as sdist or wheel; local directories are built into wheels.
    pub fn download_all_dependencies(
        &self,
        requirements_filename: &Path,
        directory: &Path,
    ) -> Result<(), PackagerError> {
        let args = vec![
            "-r".into(),
            requirements_filename.display().to_string(),
            "--dest".into(),
            directory.display().to_string(),
            "--exists-action".into(),
            "i".into(),
        ];
        let (rc, out, err) = self.execute("download", args, None, "");
        if rc != 0 {
            let error = if err.is_empty() {
                "Unknown error".to_string()
            } else {
                String::from_utf8_lossy(&err).into_owned()
            };
            static NO_VERSION: OnceLock<Regex> = OnceLock::new();
            let r = re(
                "Could not find a version that satisfies the requirement (.+?) ",
                &NO_VERSION,
            );
            if let Some(m) = r.captures(&error) {
                return Err(PackagerError::NoSuchPackage(m[1].to_string()));
            }
            return Err(PackagerError::PackageDownload(error));
        }
        let stdout = String::from_utf8_lossy(&out);
        static PROCESSING: OnceLock<Regex> = OnceLock::new();
        let r = re("Processing (.+?)[ ,\n]", &PROCESSING);
        let paths: BTreeSet<String> = r.captures_iter(&stdout).map(|c| c[1].to_string()).collect();
        for p in paths {
            self.build_wheel(&p, directory, true);
        }
        Ok(())
    }

    /// One targeted `pip download --only-binary=:all: --platform ...` per package; rc is ignored.
    pub fn download_manylinux_wheels(
        &self,
        packages: &[String],
        directory: &Path,
        lambda_abi: &str,
        platforms: &[&str],
    ) {
        for package in packages {
            let mut args = vec!["--only-binary=:all:".to_string(), "--no-deps".to_string()];
            for p in platforms {
                args.push("--platform".into());
                args.push(p.to_string());
            }
            args.extend([
                "--implementation".into(),
                "cp".into(),
                "--abi".into(),
                lambda_abi.to_string(),
                "--dest".into(),
                directory.display().to_string(),
                package.clone(),
            ]);
            self.execute("download", args, None, "");
        }
    }
}

/// `Package`: a downloaded, not yet installed distribution. Equality and hash are by `identifier`.
#[derive(Debug, Clone)]
pub struct Package {
    pub dist_type: &'static str,
    pub filename: String,
    pub name: String,
    pub version: String,
}

impl Package {
    pub fn new(directory: &Path, filename: &str, python_exe: &Path) -> Result<Self, PackagerError> {
        let dist_type = if filename.ends_with(".whl") {
            "wheel"
        } else {
            "sdist"
        };
        let (name, version) = if dist_type == "wheel" {
            let mut it = filename.split('-');
            (
                it.next().unwrap_or("").to_string(),
                it.next().unwrap_or("").to_string(),
            )
        } else {
            SDistMetadataFetcher {
                python_exe: python_exe.to_path_buf(),
            }
            .get_package_name_and_version(&directory.join(filename))?
        };
        Ok(Self {
            dist_type,
            filename: filename.to_string(),
            name: normalize_name(&name),
            version,
        })
    }

    pub fn identifier(&self) -> String {
        format!("{}=={}", self.name, self.version)
    }

    /// `{distribution}-{version}.data` (with the PEP 503-normalised name, as upstream).
    pub fn data_dir(&self) -> String {
        format!("{}-{}.data", self.name, self.version)
    }
}

impl fmt::Display for Package {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({})", self.identifier(), self.dist_type)
    }
}
impl PartialEq for Package {
    fn eq(&self, o: &Self) -> bool {
        self.identifier() == o.identifier()
    }
}
impl Eq for Package {}
impl Hash for Package {
    fn hash<H: Hasher>(&self, h: &mut H) {
        self.identifier().hash(h)
    }
}

/// PEP 503 normalisation.
pub fn normalize_name(name: &str) -> String {
    static NORM: OnceLock<Regex> = OnceLock::new();
    re(r"[-_.]+", &NORM).replace_all(name, "-").to_lowercase()
}

/// A set of packages keyed by identifier, iterated in identifier order (deterministic, unlike
/// Python's hash-ordered set; only the wheel install order depends on it).
pub type PackageSet = BTreeMap<String, Package>;

fn set_of(pkgs: impl IntoIterator<Item = Package>) -> PackageSet {
    // First insertion wins, as `set.add` keeps the existing element.
    let mut s = PackageSet::new();
    for p in pkgs {
        s.entry(p.identifier()).or_insert(p);
    }
    s
}

fn minus(a: &PackageSet, b: &PackageSet) -> PackageSet {
    a.iter()
        .filter(|(k, _)| !b.contains_key(*k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// `SDistMetadataFetcher`: name/version of an sdist via `setup.py egg_info`, falling back to the
/// sdist's own `PKG-INFO`.
pub struct SDistMetadataFetcher {
    pub python_exe: PathBuf,
}

const SETUPTOOLS_SHIM: &str = "import setuptools, tokenize;__file__=%r;f=getattr(tokenize, 'open', open)(__file__);code=f.read().replace('\\r\\n', '\\n');f.close();exec(compile(code, __file__, 'exec'))";

/// Parse RFC 822-style metadata headers (what `email.parser.FeedParser` gives upstream); first wins.
/// Keys are lower-cased: `email.message.Message` looks headers up case-insensitively.
pub fn parse_pkg_info(data: &str) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    let mut last: Option<String> = None;
    for line in data.lines() {
        if line.is_empty() {
            break;
        }
        if line.starts_with([' ', '\t']) {
            if let Some(k) = &last {
                if let Some(v) = out.get_mut(k) {
                    v.push('\n');
                    v.push_str(line);
                }
            }
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            if !out.contains_key(&k) {
                out.insert(k.clone(), v.trim().to_string());
                last = Some(k);
            } else {
                last = None;
            }
        }
    }
    out
}

impl SDistMetadataFetcher {
    fn unpack_sdist_into_dir(
        &self,
        sdist_path: &Path,
        unpack_dir: &Path,
    ) -> Result<PathBuf, PackagerError> {
        let name = sdist_path.to_string_lossy();
        if name.ends_with(".zip") {
            extract_zipfile(sdist_path, unpack_dir)?;
        } else if name.ends_with(".tar.gz") || name.ends_with(".tar.bz2") {
            extract_tarfile(sdist_path, unpack_dir)?;
        } else {
            return Err(PackagerError::InvalidSourceDistributionName(
                name.into_owned(),
            ));
        }
        let contents = listdir(unpack_dir)?;
        Ok(unpack_dir.join(contents.first().cloned().unwrap_or_default()))
    }

    fn get_name_version(&self, pkg_info: &Path) -> Result<(String, String), PackagerError> {
        let data = fs::read_to_string(pkg_info)?;
        let m = parse_pkg_info(&data);
        Ok((
            m.get("name").cloned().unwrap_or_default(),
            m.get("version").cloned().unwrap_or_default(),
        ))
    }

    fn get_pkg_info_filepath(&self, package_dir: &Path) -> Result<PathBuf, PackagerError> {
        let setup_py = package_dir.join("setup.py");
        let script = SETUPTOOLS_SHIM.replace("%r", &py_str_repr(&setup_py.to_string_lossy()));
        let egg_info_dir = package_dir.join("egg-info");
        fs::create_dir_all(&egg_info_dir)?;
        let out = Command::new(&self.python_exe)
            .args([
                "-c",
                &script,
                "--no-user-cfg",
                "egg_info",
                "--egg-base",
                "egg-info",
            ])
            .current_dir(package_dir)
            .env_clear()
            .envs(original_environ())
            .output();
        if let Ok(o) = &out {
            if !o.status.success() {
                debug!(
                    "Non zero rc ({:?}) from the setup.py egg_info command: {}",
                    o.status.code(),
                    String::from_utf8_lossy(&o.stderr)
                );
            }
        }
        let info_contents = listdir(&egg_info_dir)?;
        let mut pkg_info = match info_contents.first() {
            Some(first) => egg_info_dir.join(first).join("PKG-INFO"),
            None => package_dir.join("PKG-INFO"),
        };
        if !pkg_info.is_file() {
            for item in listdir(package_dir).unwrap_or_default() {
                let candidate = package_dir.join(&item).join("PKG-INFO");
                if item.ends_with(".egg-info")
                    && package_dir.join(&item).is_dir()
                    && candidate.is_file()
                {
                    pkg_info = candidate;
                    break;
                }
            }
            if !pkg_info.is_file() {
                warn!(
                    "Unable to find PKG-INFO file for package in {}. This may be due to missing setuptools/distutils in \
                     Python 3.12+ or an incomplete sdist package.",
                    package_dir.display()
                );
                let base = package_dir
                    .file_name()
                    .map(|f| f.to_string_lossy().into_owned())
                    .unwrap_or_default();
                return Err(PackagerError::UnsupportedPackage(base));
            }
        }
        Ok(pkg_info)
    }

    fn is_default_setuptools_values(name: &str, version: &str) -> bool {
        name.to_lowercase() == "unknown" || version == "0.0.0"
    }

    pub fn get_package_name_and_version(
        &self,
        sdist_path: &Path,
    ) -> Result<(String, String), PackagerError> {
        let tmp = tempfile::tempdir()?;
        let package_dir = self.unpack_sdist_into_dir(sdist_path, tmp.path())?;
        let pkg_info = self.get_pkg_info_filepath(&package_dir)?;
        let (mut name, mut version) = self.get_name_version(&pkg_info)?;
        if !Self::is_default_setuptools_values(&name, &version) {
            return Ok((name, version));
        }
        let fallback = package_dir.join("PKG-INFO");
        if fallback.is_file() {
            let (n, v) = self.get_name_version(&fallback)?;
            if !Self::is_default_setuptools_values(&n, &v) {
                name = n;
                version = v;
            }
        }
        Ok((name, version))
    }
}

/// `ZipFile._extract_member`'s sanitising (POSIX): drop empty, `.` and `..` parts, so an absolute
/// or traversing name lands inside the target instead of being skipped.
pub fn zip_member_path(name: &str) -> PathBuf {
    name.split('/')
        .filter(|p| !p.is_empty() && *p != "." && *p != "..")
        .collect()
}

/// `zipfile.ZipFile.extractall`: entries are sanitised as upstream; modes are not set.
///
/// shortcut: only stored and deflated members; bzip2/lzma need the `zip` crate's features, which
/// change the shared Cargo.lock. Add them when the workspace dependencies are consolidated.
pub fn extract_zipfile(zip_path: &Path, unpack_dir: &Path) -> Result<(), PackagerError> {
    let f = fs::File::open(zip_path)?;
    let mut archive = zip::ZipArchive::new(f).map_err(|e| PackagerError::Io(e.to_string()))?;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| PackagerError::Io(e.to_string()))?;
        let name = crate::zipinfo::decode_name(entry.name_raw(), entry.flags().as_u16());
        let out = unpack_dir.join(zip_member_path(&name));
        if entry.is_dir() {
            fs::create_dir_all(&out)?;
        } else {
            if let Some(p) = out.parent() {
                fs::create_dir_all(p)?;
            }
            let mut w = fs::File::create(&out)?;
            std::io::copy(&mut entry, &mut w)?;
        }
    }
    Ok(())
}

/// `DependencyBuilder`
pub struct DependencyBuilder<'a> {
    pub runtime: String,
    pub python_exe: PathBuf,
    pub pip: PipRunner<'a>,
    pub architecture: Architecture,
}

impl DependencyBuilder<'_> {
    /// Build `target_directory` (site-packages) from a requirements file.
    pub fn build_site_packages(
        &self,
        requirements: &Path,
        target_directory: &Path,
        scratch_directory: &Path,
    ) -> Result<(), PackagerError> {
        if has_at_least_one_package(requirements)? {
            let (wheels, missing) = self.download_dependencies(scratch_directory, requirements)?;
            self.install_wheels(scratch_directory, target_directory, &wheels)?;
            if !missing.is_empty() {
                return Err(PackagerError::MissingDependency(
                    missing.into_values().collect(),
                ));
            }
        }
        Ok(())
    }

    fn download_dependencies(
        &self,
        directory: &Path,
        requirements: &Path,
    ) -> Result<(PackageSet, PackageSet), PackagerError> {
        self.pip
            .download_all_dependencies(requirements, directory)?;
        let mut deps = Vec::new();
        for f in listdir(directory)? {
            deps.push(Package::new(directory, &f, &self.python_exe)?);
        }
        let deps = set_of(deps);
        debug!("Full dependency closure: {:?}", deps.keys());

        let (mut sdists, mut incompatible) = (PackageSet::new(), PackageSet::new());
        for (k, p) in &deps {
            if p.dist_type == "sdist" {
                sdists.insert(k.clone(), p.clone());
            } else if !self.is_compatible_wheel_filename(&p.filename)? {
                incompatible.insert(k.clone(), p.clone());
            }
        }
        // Targeted download for everything without a compatible wheel.
        let mut missing_wheels = sdists.clone();
        for (k, v) in incompatible {
            missing_wheels.entry(k).or_insert(v);
        }
        let ids: Vec<String> = missing_wheels.keys().cloned().collect();
        debug!("Downloading missing wheels: {ids:?}");
        let abi = get_lambda_abi(&self.runtime)?;
        let platforms = self.compatible_platforms()?;
        self.pip
            .download_manylinux_wheels(&ids, directory, abi, &platforms);

        let (compatible, _) = self.categorize_wheel_files(directory)?;
        self.build_sdists(&minus(&sdists, &compatible), directory, true);
        let (compatible, _) = self.categorize_wheel_files(directory)?;
        self.build_sdists(&minus(&sdists, &compatible), directory, false);
        let (compatible, incompatible) = self.categorize_wheel_files(directory)?;
        let (compatible, _) = apply_wheel_allowlist(compatible, incompatible);
        let missing = minus(&deps, &compatible);
        debug!("Final compatible: {:?}", compatible.keys());
        debug!("Final missing wheels: {:?}", missing.keys());
        Ok((compatible, missing))
    }

    /// `compatible_platforms`: the architecture's tags up to the runtime's newest manylinux.
    pub fn compatible_platforms(&self) -> Result<Vec<&'static str>, PackagerError> {
        let abi = get_lambda_abi(&self.runtime)?;
        let prefix = glibc_to_latest_manylinux(runtime_glibc(abi));
        let (arch, all) = match self.architecture {
            Architecture::Arm64 => ("aarch64", COMPATIBLE_PLATFORM_ARM64),
            Architecture::X86_64 => ("x86_64", COMPATIBLE_PLATFORM_X86_64),
        };
        let latest = format!("{prefix}_{arch}");
        let max = all
            .iter()
            .position(|p| *p == latest)
            .expect("latest platform is listed");
        Ok(all[..=max].to_vec())
    }

    fn build_sdists(&self, sdists: &PackageSet, directory: &Path, compile_c: bool) {
        debug!(
            "Build missing wheels from sdists (C compiling {compile_c}): {:?}",
            sdists.keys()
        );
        for p in sdists.values() {
            self.pip.build_wheel(
                &directory.join(&p.filename).display().to_string(),
                directory,
                compile_c,
            );
        }
    }

    fn categorize_wheel_files(
        &self,
        directory: &Path,
    ) -> Result<(PackageSet, PackageSet), PackagerError> {
        let (mut ok, mut bad) = (Vec::new(), Vec::new());
        for f in listdir(directory)?
            .into_iter()
            .filter(|f| f.ends_with(".whl"))
        {
            let p = Package::new(directory, &f, &self.python_exe)?;
            if self.is_compatible_wheel_filename(&p.filename)? {
                ok.push(p);
            } else {
                bad.push(p);
            }
        }
        Ok((set_of(ok), set_of(bad)))
    }

    /// `_is_compatible_wheel_filename`
    pub fn is_compatible_wheel_filename(&self, filename: &str) -> Result<bool, PackagerError> {
        // `filename[:-4]`, counted in characters so a multi-byte name cannot split a char.
        let cut = filename.char_indices().rev().nth(3).map_or(0, |(i, _)| i);
        let wheel = &filename[..cut];
        let abi_rt = get_lambda_abi(&self.runtime)?;
        for (implementation, abi, platform) in iter_all_compatibility_tags(wheel) {
            if !self.is_compatible_platform_tag(abi_rt, platform)? {
                continue;
            }
            if abi == "none" {
                return Ok(true);
            }
            if implementation.get(..3) == Some("cp3") && (abi == abi_rt || abi == "abi3") {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `_is_compatible_platform_tag`: PEP 600 tags compared against the runtime's glibc.
    pub fn is_compatible_platform_tag(
        &self,
        expected_abi: &str,
        platform: &str,
    ) -> Result<bool, PackagerError> {
        if self.compatible_platforms()?.contains(&platform) {
            return Ok(true);
        }
        let arch = if self.architecture == Architecture::Arm64 {
            "aarch64"
        } else {
            "x86_64"
        };
        let perennial = manylinux_legacy(platform);
        // `re.match` anchors only at the start, as upstream.
        let r = Regex::new(&format!("^manylinux_([0-9]+)_([0-9]+)_{arch}")).expect("regex");
        let Some(c) = r.captures(perennial) else {
            return Ok(false);
        };
        let (Ok(maj), Ok(min)) = (c[1].parse::<u32>(), c[2].parse::<u32>()) else {
            return Ok(false);
        };
        Ok((maj, min) <= runtime_glibc(expected_abi))
    }

    fn install_purelib_and_platlib(
        &self,
        wheel: &Package,
        root: &Path,
    ) -> Result<(), PackagerError> {
        let data_dir = root.join(wheel.data_dir());
        if !data_dir.is_dir() {
            return Ok(());
        }
        for content in listdir(&data_dir)? {
            if content == "purelib" || content == "platlib" {
                let source = data_dir.join(&content);
                simple_copytree(&source, root)?;
                fs::remove_dir_all(&source)?;
            }
        }
        Ok(())
    }

    fn install_wheels(
        &self,
        src_dir: &Path,
        dst_dir: &Path,
        wheels: &PackageSet,
    ) -> Result<(), PackagerError> {
        if dst_dir.is_dir() {
            fs::remove_dir_all(dst_dir)?;
        }
        fs::create_dir_all(dst_dir)?;
        for w in wheels.values() {
            extract_zipfile(&src_dir.join(&w.filename), dst_dir)?;
            self.install_purelib_and_platlib(w, dst_dir)?;
        }
        Ok(())
    }
}

/// `python_pip.utils.OSUtils.copytree`: plain recursive copy2, no ignores, no symlink handling.
fn simple_copytree(source: &Path, destination: &Path) -> std::io::Result<()> {
    if !destination.exists() {
        fs::create_dir_all(destination)?;
    }
    for name in listdir_os(source)? {
        let (s, d) = (source.join(&name), destination.join(&name));
        if s.is_dir() {
            simple_copytree(&s, &d)?;
        } else {
            copy2(&s, &d)?;
        }
    }
    Ok(())
}

/// `_has_at_least_one_package`: any non-blank, non-comment line. A path that is not a file has
/// none; a file that cannot be read or decoded as UTF-8 is an error, as `open(..., "r")` raises.
pub fn has_at_least_one_package(path: &Path) -> std::io::Result<bool> {
    if !path.is_file() {
        return Ok(false);
    }
    let bytes = fs::read(path)?;
    let text = std::str::from_utf8(&bytes).map_err(|e| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, py_utf8_error(&bytes, &e))
    })?;
    Ok(text
        .lines()
        .map(str::trim)
        .any(|l| !l.is_empty() && !l.starts_with('#')))
}

/// `str(UnicodeDecodeError)` for Python's utf-8 codec, so the error reason matches upstream.
///
/// shortcut: Python decodes text files in 8 KiB chunks, so for a bad byte past the first chunk its
/// position is chunk-relative; this reports the absolute offset. Fine for requirements files.
fn py_utf8_error(bytes: &[u8], e: &std::str::Utf8Error) -> String {
    let start = e.valid_up_to();
    let (len, reason) = match e.error_len() {
        None => (bytes.len() - start, "unexpected end of data"),
        Some(n) => {
            let lead = bytes[start];
            let invalid_start = n == 1 && ((0x80..=0xC1).contains(&lead) || lead >= 0xF5);
            let reason = if invalid_start {
                "invalid start byte"
            } else {
                "invalid continuation byte"
            };
            (n, reason)
        }
    };
    if len == 1 {
        format!(
            "'utf-8' codec can't decode byte 0x{:02x} in position {start}: {reason}",
            bytes[start]
        )
    } else {
        format!(
            "'utf-8' codec can't decode bytes in position {start}-{}: {reason}",
            start + len - 1
        )
    }
}

/// `_iter_all_compatibility_tags`: expand PEP 425 compressed tag sets.
pub fn iter_all_compatibility_tags(wheel: &str) -> Vec<(&str, &str, &str)> {
    let parts: Vec<&str> = wheel.split('-').collect();
    if parts.len() < 3 {
        return vec![];
    }
    let (imp, abi, plat) = (
        parts[parts.len() - 3],
        parts[parts.len() - 2],
        parts[parts.len() - 1],
    );
    let mut out = Vec::new();
    for i in imp.split('.') {
        for a in abi.split('.') {
            for p in plat.split('.') {
                out.push((i, a, p));
            }
        }
    }
    out
}

fn apply_wheel_allowlist(
    compatible: PackageSet,
    incompatible: PackageSet,
) -> (PackageSet, PackageSet) {
    let mut ok = compatible;
    let mut bad = PackageSet::new();
    for (k, p) in incompatible {
        if COMPATIBLE_PACKAGE_ALLOWLIST.contains(&p.name.as_str()) {
            ok.entry(k).or_insert(p);
        } else {
            bad.insert(k, p);
        }
    }
    (ok, bad)
}

#[cfg(test)]
mod tests;
