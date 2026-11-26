//! `DotnetCliPackageWorkflow` (`DotnetCliPackageBuilder`). Upstream: `workflows/dotnet_clipackage/*`.
//!
//! Installs (or updates) the `Amazon.Lambda.Tools` global tool once per process, runs
//! `dotnet lambda package` in the source dir, then unzips the package into the artifacts dir with
//! upstream's permission and symlink handling and deletes the zip.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use serde_json::{Map, Value};
use tracing::{debug, info};

use crate::actions::{Action, Purpose};
use crate::error::{ActionError, LambdaBuilderError};
use crate::runtimes::Architecture;
use crate::utils::{self, is_symlink};
use crate::workflow::{
    build_mode, BinaryChecker, BuildDirectory, BuildInSourceSupport, BuildParams, PathResolver,
    RuntimeValidator, Workflow, WorkflowInfo,
};
use crate::zipinfo;

pub static INFO: WorkflowInfo = WorkflowInfo {
    name: "DotnetCliPackageBuilder",
    language: "dotnet",
    dependency_manager: Some("cli-package"),
    application_framework: None,
    build_in_source_support: BuildInSourceSupport::ExclusivelySupported,
    default_build_dir: BuildDirectory::Source,
};

/// `DotnetCliResolver.exec_paths`: `dotnet.exe`, else `dotnet`.
pub fn dotnet_exec_paths(search_paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    for n in ["dotnet.exe", "dotnet"] {
        let p = utils::which(n, search_paths);
        if !p.is_empty() {
            return Ok(p);
        }
    }
    Err("No dotnet cli executable found!".into())
}

/// How a `dotnet` call fails: `DotnetCLIExecutionError` (non-zero exit) or anything else (the
/// process could not start), which upstream does not catch.
#[derive(Debug)]
pub enum DotnetError {
    Exec(String),
    Io(io::Error),
}

/// `SubprocessDotnetCLI`: runs `dotnet` from `PATH` (upstream does not use the resolved path).
#[derive(Debug, Clone, Default)]
pub struct SubprocessDotnetCli;

impl SubprocessDotnetCli {
    pub fn run(&self, args: &[String], cwd: Option<&Path>) -> Result<(), DotnetError> {
        let exe = if cfg!(windows) {
            "dotnet.exe"
        } else {
            "dotnet"
        };
        debug!("executing dotnet: {exe} {args:?}");
        let mut cmd = Command::new(exe);
        cmd.args(args);
        if let Some(c) = cwd {
            cmd.current_dir(c);
        }
        let out = cmd.output().map_err(DotnetError::Io)?;
        info!("{}", decode(&out.stdout));
        if !out.status.success() {
            return Err(DotnetError::Exec(format!(
                "Dotnet CLI Failed: {}",
                decode(&out.stderr)
            )));
        }
        Ok(())
    }
}

/// `utils.decode` with a UTF-8 locale: lossy, stripped.
fn decode(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim().to_string()
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// `GlobalToolInstallAction.__tools_installed`, under its class lock.
static TOOLS_INSTALLED: Mutex<bool> = Mutex::new(false);

/// `GlobalToolInstallAction`
#[derive(Debug, Clone)]
pub struct GlobalToolInstallAction {
    pub dotnet: SubprocessDotnetCli,
    pub runtime: Option<String>,
}

impl Action for GlobalToolInstallAction {
    fn name(&self) -> &'static str {
        "GlobalToolInstall"
    }
    fn purpose(&self) -> Purpose {
        Purpose::CompileSource
    }
    fn description(&self) -> &'static str {
        "Install or update the Amazon.Lambda.Tools .NET Core Global Tool."
    }
    fn execute(&self) -> Result<(), ActionError> {
        let mut installed = TOOLS_INSTALLED.lock().unwrap_or_else(|e| e.into_inner());
        if *installed {
            info!("Skipping to update Amazon.Lambda.Tools install/update, since it is updated recently");
            return Ok(());
        }
        let unknown = |e: io::Error| ActionError::Unknown(e.to_string());
        // Amazon.Lambda.Tools 7 dropped dotnet6: keep a working pre-installed tool (not memoised).
        if self.runtime.as_deref() == Some("dotnet6") {
            match self.dotnet.run(&strs(&["lambda", "help"]), None) {
                Ok(()) => {
                    info!("Skipping Amazon.Lambda.Tools install/update for dotnet6; using the pre-installed version");
                    return Ok(());
                }
                Err(DotnetError::Io(e)) => return Err(unknown(e)),
                Err(DotnetError::Exec(_)) => {}
            }
        }
        let tool = |verb: &str| {
            strs(&[
                "tool",
                verb,
                "-g",
                "Amazon.Lambda.Tools",
                "--ignore-failed-sources",
            ])
        };
        match self.dotnet.run(&tool("install"), None) {
            Ok(()) => {}
            Err(DotnetError::Io(e)) => return Err(unknown(e)),
            Err(DotnetError::Exec(_)) => {
                debug!("Error installing probably due to already installed. Attempt to update to latest version.");
                match self.dotnet.run(&tool("update"), None) {
                    Ok(()) => {}
                    Err(DotnetError::Io(e)) => return Err(unknown(e)),
                    Err(DotnetError::Exec(m)) => {
                        return Err(ActionError::Failed(format!(
                            "Error configuring the Amazon.Lambda.Tools .NET Core Global Tool: {m}"
                        )))
                    }
                }
            }
        }
        *installed = true;
        Ok(())
    }
}

/// Python's type name for a JSON value, for the `TypeError` `Popen` raises on a non-string argv item.
fn py_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// `RunPackageAction`
#[derive(Debug, Clone)]
pub struct RunPackageAction {
    pub source_dir: PathBuf,
    pub dotnet: SubprocessDotnetCli,
    pub artifacts_dir: PathBuf,
    pub options: Option<Map<String, Value>>,
    pub mode: Option<String>,
    pub architecture: String,
}

impl RunPackageAction {
    pub fn zip_path(&self) -> PathBuf {
        let base = utils::normpath(&self.source_dir)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.artifacts_dir.join(format!("{base}.zip"))
    }

    /// `_get_runtime`
    pub fn msbuild_runtime(&self) -> &'static str {
        if self.architecture == Architecture::Arm64.as_str() {
            "linux-arm64"
        } else {
            "linux-x64"
        }
    }

    /// The `dotnet` argv, or the `TypeError` text for a non-string option value.
    pub fn arguments(&self) -> Result<Vec<String>, String> {
        let mut args = vec![
            "lambda".to_string(),
            "package".into(),
            "--output-package".into(),
            self.zip_path().display().to_string(),
            "--function-architecture".into(),
            self.architecture.clone(),
            "--msbuild-parameters".into(),
            format!("--runtime {}", self.msbuild_runtime()),
        ];
        if self
            .mode
            .as_deref()
            .is_some_and(|m| m.to_lowercase() == build_mode::DEBUG)
        {
            debug!("Debug build requested: Setting configuration to Debug");
            args.extend(strs(&["--configuration", "Debug"]));
        }
        for (k, v) in self.options.iter().flatten() {
            if k.starts_with('-') {
                let Value::String(s) = v else {
                    return Err(format!(
                        "expected str, bytes or os.PathLike object, not {}",
                        py_type(v)
                    ));
                };
                args.push(k.clone());
                args.push(s.clone());
            }
        }
        Ok(args)
    }
}

impl Action for RunPackageAction {
    fn name(&self) -> &'static str {
        "RunPackageAction"
    }
    fn purpose(&self) -> Purpose {
        Purpose::CompileSource
    }
    fn description(&self) -> &'static str {
        "Execute the `dotnet lambda package` command."
    }
    fn execute(&self) -> Result<(), ActionError> {
        debug!(
            "Running `dotnet lambda package` in {}",
            self.source_dir.display()
        );
        let args = self.arguments().map_err(ActionError::Unknown)?;
        match self.dotnet.run(&args, Some(&self.source_dir)) {
            Ok(()) => {}
            Err(DotnetError::Exec(m)) => return Err(ActionError::Failed(m)),
            Err(DotnetError::Io(e)) => return Err(ActionError::Unknown(e.to_string())),
        }
        Ok(unzip(&self.zip_path(), &self.artifacts_dir)?)
    }
    fn describe(&self) -> String {
        self.source_dir.display().to_string()
    }
}

/// `zipfile.ZipFile._extract_member`'s path: drop empty, `.` and `..` components, join, normpath.
fn member_target(output_dir: &Path, name: &str) -> PathBuf {
    let rel: Vec<&str> = name
        .split(['/', std::path::MAIN_SEPARATOR])
        .filter(|p| !p.is_empty() && *p != "." && *p != "..")
        .collect();
    utils::normpath(&output_dir.join(rel.join(std::path::MAIN_SEPARATOR_STR)))
}

#[cfg(unix)]
fn chmod(p: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(p, fs::Permissions::from_mode(mode & 0o7777))
}

#[cfg(not(unix))]
fn chmod(_p: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// `dotnet_clipackage.utils.OSUtils.unzip(zip, output_dir)`: extract every entry (symlink entries
/// become symlinks), apply each entry's unix permission bits when it has any, delete the zip.
pub fn unzip(zip_path: &Path, output_dir: &Path) -> io::Result<()> {
    let bytes = fs::read(zip_path).map_err(|e| utils::py_os_error(e, zip_path))?;
    let entries = zipinfo::central_directory(&bytes)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "File is not a zip file"))?;
    // Each central-directory record is read at its own local header, so duplicate names are
    // extracted in order (the last one wins) as `infolist()` does.
    for e in &entries {
        let name = e.name();
        let data = zipinfo::read_entry(&bytes, e)?;
        let extracted = if e.external_attr >> 28 == 0xA {
            let link_name = utils::normpath(&output_dir.join(&name));
            if let Some(parent) = link_name.parent() {
                if !parent.exists() {
                    fs::create_dir_all(parent)?;
                }
            }
            if fs::symlink_metadata(&link_name).is_ok() {
                fs::remove_file(&link_name)?;
            }
            utils::symlink(Path::new(&decode(&data)), &link_name)?;
            link_name
        } else {
            let target = member_target(output_dir, &name);
            if let Some(parent) = target.parent() {
                if !parent.as_os_str().is_empty() && !parent.exists() {
                    fs::create_dir_all(parent)?;
                }
            }
            if name.ends_with('/') {
                if !target.is_dir() {
                    fs::create_dir(&target)?;
                }
            } else {
                fs::write(&target, &data)?;
            }
            target
        };
        if !is_symlink(&extracted) {
            let permission = e.external_attr >> 16;
            if permission == 0 {
                debug!("File {name} in zipfile does not have permission information");
            } else {
                chmod(&extracted, permission)?;
            }
        }
    }
    fs::remove_file(zip_path)
}

pub struct DotnetCliPackageWorkflow {
    params: BuildParams,
    actions: Vec<Box<dyn Action>>,
}

impl DotnetCliPackageWorkflow {
    pub fn new(params: BuildParams) -> Result<Self, LambdaBuilderError> {
        // `BaseWorkflow.__init__` resolves the build dir for every workflow, warning when
        // the requested build-in-source value is unsupported (go, dotnet, rust: "False").
        INFO.select_build_dir(&params, params.build_in_source);
        let dotnet = SubprocessDotnetCli;
        let actions: Vec<Box<dyn Action>> = vec![
            Box::new(GlobalToolInstallAction {
                dotnet: dotnet.clone(),
                runtime: params.runtime.clone(),
            }),
            Box::new(RunPackageAction {
                source_dir: params.source_dir.clone(),
                dotnet,
                artifacts_dir: params.artifacts_dir.clone(),
                options: params.options.clone(),
                mode: params.mode.clone(),
                architecture: params.architecture.clone(),
            }),
        ];
        Ok(Self { params, actions })
    }

    pub fn boxed(params: BuildParams) -> Result<Box<dyn Workflow>, LambdaBuilderError> {
        Ok(Box::new(Self::new(params)?))
    }
}

impl Workflow for DotnetCliPackageWorkflow {
    fn info(&self) -> &WorkflowInfo {
        &INFO
    }
    fn params(&self) -> &BuildParams {
        &self.params
    }
    fn binaries(&self) -> Vec<BinaryChecker> {
        vec![BinaryChecker {
            resolver: PathResolver {
                binary: "dotnet".into(),
                runtime: None,
                additional_binaries: vec![],
                executable_search_paths: self.params.search_paths().to_vec(),
            },
            validator: Box::new(RuntimeValidator {
                runtime: self.params.runtime.clone(),
                architecture: self.params.architecture.clone(),
            }),
        }]
    }
    fn actions(&self) -> &[Box<dyn Action>] {
        &self.actions
    }
    fn exec_paths(&self, binary: &BinaryChecker) -> Result<Vec<PathBuf>, String> {
        dotnet_exec_paths(&binary.resolver.executable_search_paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn action(options: Value, mode: Option<&str>, arch: &str) -> RunPackageAction {
        RunPackageAction {
            source_dir: "/src/MyFn/".into(),
            dotnet: SubprocessDotnetCli,
            artifacts_dir: "/out".into(),
            options: options.as_object().cloned(),
            mode: mode.map(str::to_string),
            architecture: arch.into(),
        }
    }

    // Upstream tests/unit/workflows/dotnet_clipackage/test_actions.py

    #[test]
    fn package_arguments_match_upstream() {
        assert_eq!(
            action(json!({}), None, "x86_64").arguments().unwrap(),
            strs(&[
                "lambda",
                "package",
                "--output-package",
                "/out/MyFn.zip",
                "--function-architecture",
                "x86_64",
                "--msbuild-parameters",
                "--runtime linux-x64"
            ])
        );
        let a = action(
            json!({"--framework": "net8.0", "ignored": "x", "-c": "Release"}),
            Some("DEBUG"),
            "arm64",
        );
        assert_eq!(
            a.arguments().unwrap()[5..],
            strs(&[
                "arm64",
                "--msbuild-parameters",
                "--runtime linux-arm64",
                "--configuration",
                "Debug",
                "--framework",
                "net8.0",
                "-c",
                "Release"
            ])
        );
        assert_eq!(
            action(json!({"--x": 1}), None, "x86_64")
                .arguments()
                .unwrap_err(),
            "expected str, bytes or os.PathLike object, not int"
        );
    }

    #[test]
    fn unzip_keeps_modes_and_links_and_deletes_the_zip() {
        let t = tempfile::tempdir().unwrap();
        let z = t.path().join("p.zip");
        let mut w = zip::ZipWriter::new(fs::File::create(&z).unwrap());
        let o = zip::write::SimpleFileOptions::default();
        w.add_directory("d/", o.unix_permissions(0o750)).unwrap();
        w.start_file("d/bootstrap", o.unix_permissions(0o755))
            .unwrap();
        w.write_all(b"elf").unwrap();
        w.start_file("../evil.txt", o.unix_permissions(0o600))
            .unwrap();
        w.write_all(b"x").unwrap();
        w.add_symlink("d/link", "bootstrap", o).unwrap();
        w.finish().unwrap();
        let out = t.path().join("out");
        fs::create_dir(&out).unwrap();
        unzip(&z, &out).unwrap();
        assert!(!z.exists());
        use std::os::unix::fs::PermissionsExt;
        let m = |p: &str| fs::metadata(out.join(p)).unwrap().permissions().mode() & 0o7777;
        assert_eq!(m("d"), 0o750);
        assert_eq!(m("d/bootstrap"), 0o755);
        assert_eq!(m("evil.txt"), 0o600);
        assert_eq!(
            fs::read_link(out.join("d/link")).unwrap(),
            Path::new("bootstrap")
        );
    }

    /// A stored (uncompressed) zip with the entries in order; duplicate names allowed, which
    /// `zip::ZipWriter` refuses but Python's `zipfile` writes (with a warning) and reads.
    fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let (mut out, mut cd) = (Vec::new(), Vec::new());
        for (name, data) in entries {
            let mut crc = flate2::Crc::new();
            crc.update(data);
            let local = out.len() as u32;
            let common = |v: &mut Vec<u8>| {
                v.extend([20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0]); // version, flags, stored, time, date
                v.extend(crc.sum().to_le_bytes());
                v.extend((data.len() as u32).to_le_bytes());
                v.extend((data.len() as u32).to_le_bytes());
                v.extend((name.len() as u16).to_le_bytes());
                v.extend([0, 0]); // extra length
            };
            out.extend(b"PK\x03\x04");
            common(&mut out);
            out.extend(name.as_bytes());
            out.extend(*data);
            cd.extend(b"PK\x01\x02");
            cd.extend([0x14, 3]); // made by: unix
            common(&mut cd);
            cd.extend([0, 0, 0, 0, 0, 0]); // comment length, disk, internal attr
            cd.extend((0o100644u32 << 16).to_le_bytes());
            cd.extend(local.to_le_bytes());
            cd.extend(name.as_bytes());
        }
        let cd_off = out.len() as u32;
        out.extend(&cd);
        out.extend(b"PK\x05\x06\0\0\0\0");
        out.extend((entries.len() as u16).to_le_bytes());
        out.extend((entries.len() as u16).to_le_bytes());
        out.extend((cd.len() as u32).to_le_bytes());
        out.extend(cd_off.to_le_bytes());
        out.extend([0, 0]);
        out
    }

    /// F4 (review r4): upstream iterates `infolist()`, so both `a.txt` entries are extracted in
    /// order and the second one wins; the zip is then deleted.
    #[test]
    fn unzip_extracts_duplicate_names_in_order() {
        let t = tempfile::tempdir().unwrap();
        let z = t.path().join("p.zip");
        fs::write(
            &z,
            stored_zip(&[("a.txt", b"1"), ("a.txt", b"2"), ("b.txt", b"b")]),
        )
        .unwrap();
        let out = t.path().join("out");
        fs::create_dir(&out).unwrap();
        unzip(&z, &out).unwrap();
        assert_eq!(fs::read(out.join("a.txt")).unwrap(), b"2");
        assert_eq!(fs::read(out.join("b.txt")).unwrap(), b"b");
        assert!(!z.exists());
    }

    /// F6 (review r4): bytes before the archive (`#!/bin/sh\n` + zip) are skipped through
    /// CPython's `concat` correction, deflated entries included.
    #[test]
    fn unzip_reads_a_zip_with_a_prefix() {
        let t = tempfile::tempdir().unwrap();
        let mut w = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        let o = zip::write::SimpleFileOptions::default().unix_permissions(0o644);
        w.start_file("d/x.txt", o).unwrap();
        w.write_all(&b"deflate me ".repeat(50)).unwrap();
        let mut bytes = b"#!/bin/sh\n".to_vec();
        bytes.extend(w.finish().unwrap().into_inner());
        let z = t.path().join("p.zip");
        fs::write(&z, &bytes).unwrap();
        let out = t.path().join("out");
        fs::create_dir(&out).unwrap();
        unzip(&z, &out).unwrap();
        assert_eq!(
            fs::read(out.join("d/x.txt")).unwrap(),
            b"deflate me ".repeat(50)
        );
    }
}
