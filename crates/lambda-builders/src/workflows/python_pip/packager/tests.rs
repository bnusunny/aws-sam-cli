//! Port of upstream `tests/functional/workflows/python_pip/test_packager.py` (`TestDependencyBuilder`)
//! with its `FakePip`, plus the tag/ABI unit cases from `tests/unit/workflows/python_pip/test_packager.py`.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io::Write;

use super::*;

#[derive(Debug, Clone)]
enum Arg {
    Eq(String),
    Any,
    EndsWith(String),
}

fn eq(s: &str) -> Arg {
    Arg::Eq(s.to_string())
}

impl Arg {
    fn matches(&self, actual: &str) -> bool {
        match self {
            Arg::Eq(s) => s == actual,
            Arg::Any => true,
            Arg::EndsWith(f) => Path::new(actual)
                .file_name()
                .map(|n| n.to_string_lossy() == *f)
                .unwrap_or(false),
        }
    }
}

struct SideEffect {
    filename: String,
    dirarg: &'static str,
    expected_args: Vec<Arg>,
    expected_env: Option<HashMap<String, String>>,
    expected_shim: Option<String>,
    whl_contents: Vec<String>,
}

type Env = Option<HashMap<String, String>>;
/// (args, env, shim, command)
type Call = (Vec<String>, Env, String, String);
type Expectation = (Vec<Arg>, Env, Option<String>);

#[derive(Default)]
struct FakePip {
    side_effects: RefCell<HashMap<String, VecDeque<Vec<SideEffect>>>>,
    history: RefCell<Vec<Call>>,
    expectations: RefCell<Vec<Expectation>>,
    ret: RefCell<(i32, Vec<u8>, Vec<u8>)>,
    calls: RefCell<HashMap<String, usize>>,
}

fn build_fake_whl(directory: &Path, filename: &str, contents: &[String]) {
    let path = directory.join(filename);
    if path.is_file() {
        return;
    }
    let pkg = Package::new(directory, filename, Path::new("python3")).unwrap();
    let package_name = filename.split('-').next().unwrap();
    let f = fs::File::create(&path).unwrap();
    let mut z = zip::ZipWriter::new(f);
    for c in contents {
        let name = c
            .replace("{package_name}", package_name)
            .replace("{data_dir}", &pkg.data_dir());
        if name.ends_with('/') {
            z.add_directory(
                name.trim_end_matches('/'),
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        } else {
            z.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
        }
    }
    z.finish().unwrap();
}

fn write_fake_sdist(directory: &Path, name: &str, version: &str) {
    let path = directory.join(format!("{name}-{version}.zip"));
    let f = fs::File::create(path).unwrap();
    let mut z = zip::ZipWriter::new(f);
    let opts = zip::write::SimpleFileOptions::default();
    z.start_file("sdist/setup.py", opts).unwrap();
    write!(z, "from setuptools import setup\nsetup(\n    name=\"{name}\",\n    version=\"{version}\"\n)\n").unwrap();
    z.start_file("sdist/PKG-INFO", opts).unwrap();
    write!(z, "Name: {name}\nVersion: {version}\n").unwrap();
    z.finish().unwrap();
}

impl FakePip {
    fn set_return(&self, rc: i32, out: &[u8], err: &[u8]) {
        *self.ret.borrow_mut() = (rc, out.to_vec(), err.to_vec());
    }

    fn packages_to_download(
        &self,
        expected_args: Vec<Arg>,
        packages: &[&str],
        whl_contents: Option<&[&str]>,
    ) {
        let contents: Vec<String> = whl_contents
            .unwrap_or(&["{package_name}/placeholder"])
            .iter()
            .map(|s| s.to_string())
            .collect();
        let effects = packages
            .iter()
            .map(|p| SideEffect {
                filename: p.to_string(),
                dirarg: "--dest",
                expected_args: expected_args.clone(),
                expected_env: None,
                expected_shim: None,
                whl_contents: contents.clone(),
            })
            .collect();
        self.side_effects
            .borrow_mut()
            .entry("download".into())
            .or_default()
            .push_back(effects);
    }

    fn wheels_to_build(
        &self,
        expected_args: Vec<Arg>,
        wheels: &[&str],
        expected_env: Option<HashMap<String, String>>,
        expected_shim: Option<&str>,
    ) {
        let effects = wheels
            .iter()
            .map(|p| SideEffect {
                filename: p.to_string(),
                dirarg: "--wheel-dir",
                expected_args: expected_args.clone(),
                expected_env: Some(expected_env.clone().unwrap_or_default()),
                expected_shim: Some(expected_shim.unwrap_or("").to_string()),
                whl_contents: vec!["{package_name}/placeholder".into()],
            })
            .collect();
        self.side_effects
            .borrow_mut()
            .entry("wheel".into())
            .or_default()
            .push_back(effects);
    }

    /// Upstream `FakePip.validate`: every executed side effect saw the expected args/env/shim.
    fn validate(&self) {
        let hist = self.history.borrow();
        let exp = self.expectations.borrow();
        for (i, (args, env, shim, _)) in hist.iter().enumerate() {
            let (eargs, eenv, eshim) = &exp[i];
            assert_eq!(args.len(), eargs.len(), "arg count: {args:?} vs {eargs:?}");
            for (a, e) in args.iter().zip(eargs) {
                assert!(e.matches(a), "arg {a:?} does not match {e:?} in {args:?}");
            }
            if let Some(eenv) = eenv {
                assert_eq!(&strip_env(env).unwrap_or_default(), eenv);
            }
            if let Some(eshim) = eshim {
                assert_eq!(shim, eshim);
            }
        }
    }
}

impl Pip for FakePip {
    fn main(
        &self,
        args: &[String],
        env_vars: Option<HashMap<String, String>>,
        shim: &str,
    ) -> (i32, Vec<u8>, Vec<u8>) {
        let cmd = args[0].clone();
        let rest: Vec<String> = args[1..].to_vec();
        *self.calls.borrow_mut().entry(cmd.clone()).or_default() += 1;
        let effects = self
            .side_effects
            .borrow_mut()
            .get_mut(&cmd)
            .and_then(|q| q.pop_front());
        if let Some(effects) = effects {
            for se in effects {
                self.history.borrow_mut().push((
                    rest.clone(),
                    env_vars.clone(),
                    shim.to_string(),
                    cmd.clone(),
                ));
                self.expectations.borrow_mut().push((
                    se.expected_args.clone(),
                    se.expected_env.clone(),
                    se.expected_shim.clone(),
                ));
                let target = rest
                    .iter()
                    .position(|a| a == se.dirarg)
                    .map(|i| PathBuf::from(&rest[i + 1]));
                if let Some(dir) = target {
                    if se.filename.ends_with(".whl") {
                        build_fake_whl(&dir, &se.filename, &se.whl_contents);
                    } else {
                        let stem = se.filename.strip_suffix(".zip").unwrap();
                        let (n, v) = stem.split_once('-').unwrap();
                        write_fake_sdist(&dir, n, v);
                    }
                }
            }
        }
        self.ret.borrow().clone()
    }
}

/// The env FakePip records for `build_wheel`: upstream's `empty_env_osutils` makes it `{}` (+ CC).
/// Our runner always starts from the real environment, so compare only the injected keys.
fn strip_env(e: &Option<HashMap<String, String>>) -> Option<HashMap<String, String>> {
    e.as_ref().map(|m| {
        m.iter()
            .filter(|(k, _)| k.as_str() == "CC")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    })
}

struct Ctx {
    _tmp: tempfile::TempDir,
    appdir: PathBuf,
    req: PathBuf,
    scratch: tempfile::TempDir,
}

fn ctx(reqs: &[&str]) -> Ctx {
    let tmp = tempfile::tempdir().unwrap();
    let appdir = tmp.path().join("app");
    fs::create_dir_all(&appdir).unwrap();
    fs::write(appdir.join("app.py"), "# Test app").unwrap();
    let req = appdir.join("requirements.txt");
    fs::write(&req, reqs.join("\n")).unwrap();
    Ctx {
        _tmp: tmp,
        appdir,
        req,
        scratch: tempfile::tempdir().unwrap(),
    }
}

fn python() -> PathBuf {
    crate::utils::which("python3", &[])
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("python3"))
}

fn builder<'a>(pip: &'a FakePip, runtime: &str, arch: Architecture) -> DependencyBuilder<'a> {
    DependencyBuilder {
        runtime: runtime.into(),
        python_exe: python(),
        pip: PipRunner { pip },
        architecture: arch,
    }
}

fn download_args(req: &Path) -> Vec<Arg> {
    vec![
        eq("-r"),
        eq(&req.display().to_string()),
        eq("--dest"),
        Arg::Any,
        eq("--exists-action"),
        eq("i"),
    ]
}

fn manylinux_args(platforms: &[&str], abi: &str, pkg: &str) -> Vec<Arg> {
    let mut v = vec![eq("--only-binary=:all:"), eq("--no-deps")];
    for p in platforms {
        v.push(eq("--platform"));
        v.push(eq(p));
    }
    v.extend([
        eq("--implementation"),
        eq("cp"),
        eq("--abi"),
        eq(abi),
        eq("--dest"),
        Arg::Any,
        eq(pkg),
    ]);
    v
}

const X86_39: &[&str] = &[
    "any",
    "linux_x86_64",
    "manylinux1_x86_64",
    "manylinux2010_x86_64",
    "manylinux2014_x86_64",
    "manylinux_2_17_x86_64",
];

fn installed(dir: &Path) -> Vec<String> {
    let mut v = listdir(dir).unwrap_or_default();
    v.sort();
    v
}

fn run(c: &Ctx, b: &DependencyBuilder) -> (Result<(), PackagerError>, PathBuf) {
    let site = c.appdir.join(".chalice.").join("site-packages");
    let r = b.build_site_packages(&c.req, &site, c.scratch.path());
    (r, site)
}

fn missing_ids(r: Result<(), PackagerError>) -> Vec<String> {
    match r {
        Err(PackagerError::MissingDependency(p)) => p.iter().map(Package::identifier).collect(),
        other => panic!("expected MissingDependency, got {other:?}"),
    }
}

#[test]
fn can_build_local_dir_as_whl() {
    let c = ctx(&["../foo"]);
    let pip = FakePip::default();
    pip.set_return(
        0,
        b"Processing ../foo\n  Link is a directory, ignoring download_dir",
        b"",
    );
    pip.wheels_to_build(
        vec![eq("--no-deps"), eq("--wheel-dir"), Arg::Any, eq("../foo")],
        &["foo-1.2-cp39-none-any.whl"],
        None,
        None,
    );
    let b = builder(&pip, "python3.9", Architecture::X86_64);
    let site = c.appdir.join("site-packages");
    b.build_site_packages(&c.req, &site, c.scratch.path())
        .unwrap();
    pip.validate();
    assert_eq!(installed(&site), vec!["foo"]);
}

#[test]
fn can_get_whls_all_manylinux() {
    let c = ctx(&["foo", "bar"]);
    let pip = FakePip::default();
    pip.packages_to_download(
        download_args(&c.req),
        &[
            "foo-1.2-cp39-cp39-manylinux1_x86_64.whl",
            "bar-1.2-cp39-cp39-manylinux1_x86_64.whl",
        ],
        None,
    );
    let (r, site) = run(&c, &builder(&pip, "python3.9", Architecture::X86_64));
    r.unwrap();
    pip.validate();
    assert_eq!(installed(&site), vec!["bar", "foo"]);
}

#[test]
fn can_use_abi3_whl_for_any_python3() {
    let c = ctx(&["foo", "bar", "baz", "qux"]);
    let pip = FakePip::default();
    pip.packages_to_download(
        download_args(&c.req),
        &[
            "foo-1.2-cp33-abi3-manylinux1_x86_64.whl",
            "bar-1.2-cp34-abi3-manylinux1_x86_64.whl",
            "baz-1.2-cp35-abi3-manylinux1_x86_64.whl",
            "qux-1.2-cp36-abi3-manylinux1_x86_64.whl",
        ],
        None,
    );
    let (r, site) = run(&c, &builder(&pip, "python3.9", Architecture::X86_64));
    r.unwrap();
    assert_eq!(installed(&site), vec!["bar", "baz", "foo", "qux"]);
}

fn expand_case(contents: &[&str], expect_present: &[&str], expect_absent: &[&str]) {
    let c = ctx(&["foo"]);
    let pip = FakePip::default();
    pip.packages_to_download(
        download_args(&c.req),
        &["foo-1.2-cp39-cp39-manylinux1_x86_64.whl"],
        Some(contents),
    );
    let (r, site) = run(&c, &builder(&pip, "python3.9", Architecture::X86_64));
    r.unwrap();
    let got = installed(&site);
    for p in expect_present {
        assert!(got.contains(&p.to_string()), "{p} missing in {got:?}");
    }
    for p in expect_absent {
        assert!(!got.contains(&p.to_string()), "{p} present in {got:?}");
    }
}

#[test]
fn can_expand_purelib_whl() {
    expand_case(&["foo-1.2.data/purelib/foo/"], &["foo"], &[]);
}

#[test]
fn can_expand_platlib_whl() {
    expand_case(&["foo-1.2.data/platlib/foo/"], &["foo"], &[]);
}

#[test]
fn can_expand_platlib_and_purelib() {
    expand_case(
        &["foo-1.2.data/platlib/foo/", "foo-1.2.data/purelib/bar/"],
        &["foo", "bar"],
        &[],
    );
}

#[test]
fn does_ignore_data() {
    expand_case(
        &["foo/placeholder", "foo-1.2.data/data/bar/"],
        &["foo"],
        &["bar"],
    );
}

#[test]
fn does_ignore_include() {
    expand_case(
        &["foo/placeholder", "foo.1.2.data/includes/bar/"],
        &["foo"],
        &["bar"],
    );
}

#[test]
fn does_ignore_scripts() {
    expand_case(
        &[
            "{package_name}/placeholder",
            "{data_dir}/scripts/bar/placeholder",
        ],
        &["foo"],
        &["bar"],
    );
}

#[test]
fn can_expand_platlib_and_platlib_and_root() {
    expand_case(
        &[
            "{package_name}/placeholder",
            "{data_dir}/platlib/bar/placeholder",
            "{data_dir}/purelib/baz/placeholder",
        ],
        &["foo", "bar", "baz"],
        &[],
    );
}

fn all_installed_case(runtime: &str, arch: Architecture, pkgs: &[&str], expect: &[&str]) {
    let c = ctx(expect);
    let pip = FakePip::default();
    pip.packages_to_download(download_args(&c.req), pkgs, None);
    let (r, site) = run(&c, &builder(&pip, runtime, arch));
    r.unwrap();
    pip.validate();
    let got = installed(&site);
    for e in expect {
        assert!(got.contains(&e.to_string()), "{e} not in {got:?}");
    }
}

#[test]
fn can_get_whls_mixed_compat() {
    all_installed_case(
        "python3.9",
        Architecture::X86_64,
        &[
            "foo-1.0-cp39-none-any.whl",
            "bar-1.2-cp39-cp39-manylinux1_x86_64.whl",
            "baz-1.5-cp39-cp39-linux_x86_64.whl",
        ],
        &["foo", "bar", "baz"],
    );
}

#[test]
fn can_support_pep_600_tags() {
    all_installed_case(
        "python3.9",
        Architecture::X86_64,
        &["foo-1.2-cp39-cp39-manylinux_2_12_x86_64.whl"],
        &["foo"],
    );
}

#[test]
fn can_support_compressed_tags() {
    all_installed_case(
        "python3.9",
        Architecture::X86_64,
        &["foo-1.2-cp39-cp39-manylinux_2_5_x86_64.manylinux1_x86_64.whl"],
        &["foo"],
    );
}

#[test]
fn can_get_arm64_whls() {
    all_installed_case(
        "python3.9",
        Architecture::Arm64,
        &[
            "foo-1.0-cp39-none-any.whl",
            "bar-1.2-cp39-none-manylinux2014_aarch64.whl",
            "baz-1.5-cp39-cp39-manylinux2014_aarch64.whl",
        ],
        &["foo", "bar", "baz"],
    );
}

#[test]
fn can_get_newer_platforms() {
    all_installed_case(
        "python3.12",
        Architecture::X86_64,
        &[
            "foo-1.0-cp312-none-any.whl",
            "bar-1.2-cp312-cp312-manylinux_2_28_x86_64.whl",
        ],
        &["foo", "bar"],
    );
}

#[test]
fn can_get_newer_platforms_cross_compile() {
    let c = ctx(&["foo", "bar"]);
    let pip = FakePip::default();
    pip.packages_to_download(
        download_args(&c.req),
        &[
            "foo-1.0-cp312-none-any.whl",
            "bar-1.2-cp312-cp312-manylinux_2_28_x86_64.whl",
        ],
        None,
    );
    pip.packages_to_download(
        manylinux_args(
            &[
                "any",
                "linux_aarch64",
                "manylinux2014_aarch64",
                "manylinux_2_17_aarch64",
                "manylinux_2_28_aarch64",
                "manylinux_2_34_aarch64",
            ],
            "cp312",
            "bar==1.2",
        ),
        &["bar-1.2-cp312-cp312-manylinux_2_28_aarch64.whl"],
        None,
    );
    let (r, site) = run(&c, &builder(&pip, "python3.12", Architecture::Arm64));
    r.unwrap();
    pip.validate();
    assert_eq!(installed(&site), vec!["bar", "foo"]);
}

#[test]
fn does_fail_on_invalid_local_package() {
    let c = ctx(&["../foo"]);
    let pip = FakePip::default();
    pip.set_return(
        0,
        b"Processing ../foo\n  Link is a directory, ignoring download_dir",
        b"",
    );
    pip.wheels_to_build(
        vec![eq("--no-deps"), eq("--wheel-dir"), Arg::Any, eq("../foo")],
        &["foo-1.2-cp36-cp36m-macosx_10_6_intel.whl"],
        None,
        None,
    );
    let (r, site) = run(&c, &builder(&pip, "python3.9", Architecture::X86_64));
    assert_eq!(missing_ids(r), vec!["foo==1.2"]);
    pip.validate();
    assert!(installed(&site).is_empty());
}

#[test]
fn does_fail_on_narrow_py27_unicode_and_python_1() {
    for whl in [
        "baz-1.5-cp27-cp27m-linux_x86_64.whl",
        "baz-1.5-cp14-cp14m-linux_x86_64.whl",
    ] {
        let c = ctx(&["baz"]);
        let pip = FakePip::default();
        pip.packages_to_download(download_args(&c.req), &[whl], None);
        let (r, site) = run(&c, &builder(&pip, "python3.9", Architecture::X86_64));
        assert_eq!(missing_ids(r), vec!["baz==1.5"]);
        assert!(installed(&site).is_empty());
    }
}

#[test]
fn does_fail_on_pep_600_tag_with_unsupported_glibc_version() {
    let c = ctx(&["foo", "bar", "baz", "qux"]);
    let pip = FakePip::default();
    pip.packages_to_download(
        download_args(&c.req),
        &[
            "foo-1.2-cp39-cp39-manylinux_2_12_x86_64.whl",
            "bar-1.2-cp39-cp39-manylinux_2_999_x86_64.whl",
            "baz-1.2-cp39-cp39-manylinux_3_12_x86_64.whl",
            "qux-1.2-cp39-cp39-manylinux_3_999_x86_64.whl",
        ],
        None,
    );
    let (r, site) = run(&c, &builder(&pip, "python3.9", Architecture::X86_64));
    assert_eq!(missing_ids(r), vec!["bar==1.2", "baz==1.2", "qux==1.2"]);
    assert_eq!(installed(&site).len(), 1);
}

#[test]
fn can_replace_incompat_whl() {
    let c = ctx(&["foo", "bar"]);
    let pip = FakePip::default();
    pip.packages_to_download(
        download_args(&c.req),
        &[
            "foo-1.0-cp39-none-any.whl",
            "bar-1.2-cp39-cp39-macosx_10_6_intel.whl",
        ],
        None,
    );
    pip.packages_to_download(
        manylinux_args(X86_39, "cp39", "bar==1.2"),
        &["bar-1.2-cp39-cp39-manylinux1_x86_64.whl"],
        None,
    );
    let (r, site) = run(&c, &builder(&pip, "python3.9", Architecture::X86_64));
    r.unwrap();
    pip.validate();
    assert_eq!(installed(&site), vec!["bar", "foo"]);
}

#[test]
fn allowlist_sqlalchemy() {
    let c = ctx(&["sqlalchemy==1.1.18"]);
    let pip = FakePip::default();
    pip.packages_to_download(
        download_args(&c.req),
        &["SQLAlchemy-1.1.18-cp36-cp36m-macosx_10_11_x86_64.whl"],
        None,
    );
    pip.packages_to_download(
        manylinux_args(X86_39, "cp39", "sqlalchemy==1.1.18"),
        &["SQLAlchemy-1.1.18-cp36-cp36m-macosx_10_11_x86_64.whl"],
        None,
    );
    let (r, site) = run(&c, &builder(&pip, "python3.9", Architecture::X86_64));
    r.unwrap();
    pip.validate();
    assert_eq!(installed(&site), vec!["SQLAlchemy"]);
}

fn have_setuptools() -> bool {
    Command::new(python())
        .args(["-c", "import setuptools"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[test]
fn can_build_sdist() {
    if !have_setuptools() {
        eprintln!("skipped: python3 with setuptools not found");
        return;
    }
    let c = ctx(&["foo", "bar"]);
    let pip = FakePip::default();
    pip.packages_to_download(
        download_args(&c.req),
        &["foo-1.2.zip", "bar-1.2-cp39-cp39-manylinux1_x86_64.whl"],
        None,
    );
    pip.wheels_to_build(
        vec![
            eq("--no-deps"),
            eq("--wheel-dir"),
            Arg::Any,
            Arg::EndsWith("foo-1.2.zip".into()),
        ],
        &["foo-1.2-cp39-none-any.whl"],
        None,
        None,
    );
    let (r, site) = run(&c, &builder(&pip, "python3.9", Architecture::X86_64));
    r.unwrap();
    pip.validate();
    assert_eq!(installed(&site), vec!["bar", "foo"]);
}

#[test]
fn build_sdist_makes_incompatible_whl() {
    if !have_setuptools() {
        return;
    }
    let c = ctx(&["foo", "bar"]);
    let pip = FakePip::default();
    pip.packages_to_download(
        download_args(&c.req),
        &["foo-1.2.zip", "bar-1.2-cp39-cp39-manylinux1_x86_64.whl"],
        None,
    );
    pip.wheels_to_build(
        vec![
            eq("--no-deps"),
            eq("--wheel-dir"),
            Arg::Any,
            Arg::EndsWith("foo-1.2.zip".into()),
        ],
        &["foo-1.2-cp39-cp39-macosx_10_6_intel.whl"],
        None,
        None,
    );
    let (r, site) = run(&c, &builder(&pip, "python3.9", Architecture::X86_64));
    assert_eq!(missing_ids(r), vec!["foo==1.2"]);
    assert_eq!(installed(&site), vec!["bar"]);
}

#[test]
fn can_build_package_with_optional_c_speedups_and_no_wheel() {
    if !have_setuptools() {
        return;
    }
    let c = ctx(&["foo"]);
    let pip = FakePip::default();
    pip.packages_to_download(download_args(&c.req), &["foo-1.2.zip"], None);
    let wheel_args = vec![
        eq("--no-deps"),
        eq("--wheel-dir"),
        Arg::Any,
        Arg::EndsWith("foo-1.2.zip".into()),
    ];
    pip.wheels_to_build(
        wheel_args.clone(),
        &["foo-1.2-cp36-cp36m-macosx_10_6_intel.whl"],
        None,
        None,
    );
    pip.wheels_to_build(
        wheel_args,
        &["foo-1.2-cp36-none-any.whl"],
        Some(pip_no_compile_c_env_vars()),
        Some(PIP_NO_COMPILE_C_SHIM),
    );
    let (r, site) = run(&c, &builder(&pip, "python3.9", Architecture::X86_64));
    r.unwrap();
    // Env check: first build had no CC, the no-compile retry had CC=/var/false.
    let hist = pip.history.borrow();
    let envs: Vec<_> = hist
        .iter()
        .filter(|h| h.3 == "wheel")
        .map(|h| strip_env(&h.1))
        .collect();
    assert_eq!(
        envs,
        vec![Some(HashMap::new()), Some(pip_no_compile_c_env_vars())]
    );
    assert_eq!(installed(&site), vec!["foo"]);
}

#[test]
fn build_into_existing_dir_with_preinstalled_packages() {
    if !have_setuptools() {
        return;
    }
    let c = ctx(&["foo", "bar"]);
    let pip = FakePip::default();
    pip.packages_to_download(
        download_args(&c.req),
        &["foo-1.2.zip", "bar-1.2-cp39-cp39-manylinux1_x86_64.whl"],
        None,
    );
    pip.packages_to_download(
        manylinux_args(X86_39, "cp39", "foo==1.2"),
        &["foo-1.2-cp39-cp39-macosx_10_6_intel.whl"],
        None,
    );
    let site = c.appdir.join(".chalice").join("site-packages");
    fs::create_dir_all(site.join("foo")).unwrap();
    fs::create_dir_all(site.join("bar")).unwrap();
    let b = builder(&pip, "python3.9", Architecture::X86_64);
    let r = b.build_site_packages(&c.req, &site, c.scratch.path());
    assert_eq!(missing_ids(r), vec!["foo==1.2"]);
    pip.validate();
    assert_eq!(installed(&site), vec!["bar"]);
}

#[test]
fn download_error_mapping() {
    let c = ctx(&["foo"]);
    let pip = FakePip::default();
    pip.set_return(1, b"", b"ERROR: Could not find a version that satisfies the requirement boto3=1.19.99 (from versions: none)");
    let (r, _) = run(&c, &builder(&pip, "python3.9", Architecture::X86_64));
    assert_eq!(
        r.unwrap_err().to_string(),
        "Could not satisfy the requirement: boto3=1.19.99"
    );
    pip.set_return(2, b"", b"network down");
    let (r, _) = run(&c, &builder(&pip, "python3.9", Architecture::X86_64));
    assert_eq!(
        r.unwrap_err(),
        PackagerError::PackageDownload("network down".into())
    );
}

#[test]
fn compatible_platforms_per_runtime_and_arch() {
    let pip = FakePip::default();
    assert_eq!(
        builder(&pip, "python3.11", Architecture::X86_64)
            .compatible_platforms()
            .unwrap(),
        X86_39
    );
    assert_eq!(
        builder(&pip, "python3.12", Architecture::X86_64)
            .compatible_platforms()
            .unwrap(),
        [X86_39, &["manylinux_2_28_x86_64", "manylinux_2_34_x86_64"]].concat()
    );
    assert_eq!(
        builder(&pip, "python3.13", Architecture::Arm64)
            .compatible_platforms()
            .unwrap(),
        [
            "any",
            "linux_aarch64",
            "manylinux2014_aarch64",
            "manylinux_2_17_aarch64",
            "manylinux_2_28_aarch64",
            "manylinux_2_34_aarch64"
        ]
    );
    assert_eq!(
        builder(&pip, "python3.9", Architecture::Arm64)
            .compatible_platforms()
            .unwrap(),
        [
            "any",
            "linux_aarch64",
            "manylinux2014_aarch64",
            "manylinux_2_17_aarch64"
        ]
    );
    assert!(matches!(
        builder(&pip, "python2.7", Architecture::X86_64).compatible_platforms(),
        Err(PackagerError::UnsupportedPythonVersion(_))
    ));
}

#[test]
fn wheel_compatibility_matrix() {
    let pip = FakePip::default();
    let b39 = builder(&pip, "python3.9", Architecture::X86_64);
    let b312 = builder(&pip, "python3.12", Architecture::X86_64);
    let arm312 = builder(&pip, "python3.12", Architecture::Arm64);
    let ok = |b: &DependencyBuilder, f: &str| b.is_compatible_wheel_filename(f).unwrap();
    assert!(ok(&b39, "foo-1.0-py3-none-any.whl"));
    assert!(ok(&b39, "foo-1.0-cp39-cp39-manylinux_2_26_x86_64.whl"));
    assert!(
        !ok(&b39, "foo-1.0-cp39-cp39-manylinux_2_28_x86_64.whl"),
        "glibc 2.28 > 2.26"
    );
    assert!(ok(&b312, "foo-1.0-cp312-cp312-manylinux_2_28_x86_64.whl"));
    assert!(!ok(&b312, "foo-1.0-cp312-cp312-manylinux_2_35_x86_64.whl"));
    assert!(
        !ok(&b312, "foo-1.0-cp311-cp311-manylinux1_x86_64.whl"),
        "abi mismatch"
    );
    assert!(ok(&b312, "foo-1.0-cp38-abi3-manylinux2014_x86_64.whl"));
    assert!(!ok(
        &b312,
        "foo-1.0-pp39-pypy39_pp73-manylinux2014_x86_64.whl"
    ));
    assert!(!ok(
        &arm312,
        "foo-1.0-cp312-cp312-manylinux_2_17_x86_64.whl"
    ));
    assert!(ok(
        &arm312,
        "foo-1.0-cp312-cp312-manylinux_2_17_aarch64.manylinux2014_aarch64.whl"
    ));
    assert!(
        ok(
            &b312,
            "foo-1.0-1-cp312-cp312-musllinux_1_1_x86_64.manylinux_2_17_x86_64.whl"
        ),
        "build tag + compressed set"
    );
    assert!(!ok(&b312, "foo-1.0-cp312-cp312-macosx_11_0_arm64.whl"));
}

#[test]
fn package_names_are_normalised_and_compare_by_identifier() {
    let d = Path::new("/nonexistent");
    let a = Package::new(d, "Foo_Bar-1.0-py3-none-any.whl", Path::new("python3")).unwrap();
    assert_eq!(a.identifier(), "foo-bar==1.0");
    assert_eq!(a.data_dir(), "foo-bar-1.0.data");
    let b = Package::new(
        d,
        "foo.bar-1.0-cp39-cp39-manylinux1_x86_64.whl",
        Path::new("python3"),
    )
    .unwrap();
    assert_eq!(a, b);
}

#[test]
fn pkg_info_parser() {
    let m = parse_pkg_info("Metadata-Version: 2.1\nName: wrapt\nVersion: 1.13.3\nSummary: a\n  continued\n\nName: body\n");
    assert_eq!(m["name"], "wrapt");
    assert_eq!(m["version"], "1.13.3");
}

/// M5: header names match in any case, first occurrence wins (as `Message["Name"]`).
#[test]
fn pkg_info_headers_are_case_insensitive() {
    let m = parse_pkg_info("Metadata-Version: 2.1\nname: foo\nVERSION: 1.0\nName: bar\n");
    assert_eq!(m["name"], "foo");
    assert_eq!(m["version"], "1.0");
}

#[test]
fn has_package_ignores_comments_and_blanks() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("r.txt");
    fs::write(&p, "# c\n\n   \n").unwrap();
    assert!(!has_at_least_one_package(&p).unwrap());
    fs::write(&p, "# c\nfoo\n").unwrap();
    assert!(has_at_least_one_package(&p).unwrap());
    assert!(!has_at_least_one_package(&t.path().join("missing")).unwrap());
    assert!(
        !has_at_least_one_package(t.path()).unwrap(),
        "a dir is not a file"
    );
}

/// M3: an undecodable requirements file is an error (upstream: UnicodeDecodeError, a 500),
/// not "no packages".
#[test]
fn unreadable_requirements_is_an_unknown_error() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("r.txt");
    fs::write(&p, b"caf\xe9==1.0\n").unwrap();
    // The reasons and spans of Python's utf-8 codec (checked against python3).
    for (data, msg) in [
        (
            &b"caf\xe9==1.0\n"[..],
            "'utf-8' codec can't decode byte 0xe9 in position 3: invalid continuation byte",
        ),
        (
            b"a\x80",
            "'utf-8' codec can't decode byte 0x80 in position 1: invalid start byte",
        ),
        (
            b"\xe2\x82=",
            "'utf-8' codec can't decode bytes in position 0-1: invalid continuation byte",
        ),
        (
            b"ab\xe2\x82",
            "'utf-8' codec can't decode bytes in position 2-3: unexpected end of data",
        ),
        (
            b"\xff",
            "'utf-8' codec can't decode byte 0xff in position 0: invalid start byte",
        ),
        (
            b"\xed\xa0\x80",
            "'utf-8' codec can't decode byte 0xed in position 0: invalid continuation byte",
        ),
    ] {
        fs::write(&p, data).unwrap();
        assert_eq!(has_at_least_one_package(&p).unwrap_err().to_string(), msg);
    }
    fs::write(&p, b"caf\xe9==1.0\n").unwrap();
    let pip = FakePip::default();
    let b = builder(&pip, "python3.12", Architecture::X86_64);
    let err = b
        .build_site_packages(&p, &t.path().join("out"), t.path())
        .unwrap_err();
    assert!(matches!(err, PackagerError::Io(_)), "{err:?}");
}

// ---------------------------------------------------------------------------------------------
// Upstream `TestSdistMetadataFetcher` (functional), `TestPackage` (unit + functional),
// `TestPipRunner` and `TestSubprocessPip` (unit + functional).

const SETUPTOOLS: &str = "from setuptools import setup";
const DISTUTILS: &str = "from distutils.core import setup";
const BOTH: &str =
    "try:\n    from setuptools import setup\nexcept ImportError:\n    from distutils.core import setup\n";

fn setup_py(import: &str, name: &str, version: &str) -> String {
    format!("{import}\nsetup(\n    name=\"{name}\",\n    version=\"{version}\"\n)\n")
}

/// `_write_fake_sdist`: `sdist/setup.py` (+ `sdist/PKG-INFO`) as zip, tar.gz or tar.bz2; any other
/// extension is an empty file.
fn write_sdist(dir: &Path, setup: &str, ext: &str, pkg_info: Option<&str>) -> PathBuf {
    let path = dir.join(format!("sdist.{ext}"));
    let mut files = vec![("sdist/setup.py", setup)];
    if let Some(p) = pkg_info {
        files.push(("sdist/PKG-INFO", p));
    }
    let f = fs::File::create(&path).unwrap();
    let tar = |w: Box<dyn Write>| {
        let mut b = tar::Builder::new(w);
        for (name, data) in &files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            b.append_data(&mut h, name, data.as_bytes()).unwrap();
        }
        b.into_inner().unwrap().flush().unwrap();
    };
    match ext {
        "zip" => {
            let mut z = zip::ZipWriter::new(f);
            for (name, data) in &files {
                z.start_file(*name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                z.write_all(data.as_bytes()).unwrap();
            }
            z.finish().unwrap();
        }
        "tar.gz" => tar(Box::new(flate2::write::GzEncoder::new(
            f,
            flate2::Compression::default(),
        ))),
        "tar.bz2" => tar(Box::new(bzip2::write::BzEncoder::new(
            f,
            bzip2::Compression::default(),
        ))),
        _ => {}
    }
    path
}

fn sdist_reader() -> SDistMetadataFetcher {
    SDistMetadataFetcher {
        python_exe: python(),
    }
}

#[test]
fn sdist_metadata_from_setuptools_distutils_and_both() {
    if !have_setuptools() {
        eprintln!("skipped: python3 with setuptools not found");
        return;
    }
    for (import, name, version, exts) in [
        (SETUPTOOLS, "foo", "1.0", &["tar.gz", "tar.bz2", "zip"][..]),
        (SETUPTOOLS, "foo-bar", "1.2b2", &["tar.gz"][..]),
        (DISTUTILS, "foo", "1.0", &["tar.gz", "tar.bz2", "zip"][..]),
        (BOTH, "foo-bar", "1.0b2", &["tar.gz", "tar.bz2"][..]),
        (BOTH, "foo", "1.0", &["zip"][..]),
    ] {
        for ext in exts {
            let t = tempfile::tempdir().unwrap();
            let pkg_info = format!("Name: {name}\nVersion: {version}\n");
            let p = write_sdist(
                t.path(),
                &setup_py(import, name, version),
                ext,
                Some(&pkg_info),
            );
            let got = sdist_reader().get_package_name_and_version(&p).unwrap();
            assert_eq!(got, (name.to_string(), version.to_string()), "{name} {ext}");
        }
    }
}

#[test]
fn sdist_bad_format_is_invalid_name() {
    let t = tempfile::tempdir().unwrap();
    let p = write_sdist(t.path(), &setup_py(BOTH, "foo", "1.0"), "tar.gz2", None);
    assert!(matches!(
        sdist_reader().get_package_name_and_version(&p),
        Err(PackagerError::InvalidSourceDistributionName(_))
    ));
}

#[test]
fn sdist_falls_back_to_pkg_info() {
    // setup.py fails to import a build dependency: PKG-INFO in the sdist is used.
    let t = tempfile::tempdir().unwrap();
    let p = write_sdist(
        t.path(),
        &setup_py("import some_build_dependency", "foo", "1.0"),
        "zip",
        Some("Name: foo\nVersion: 1.0\n"),
    );
    assert_eq!(
        sdist_reader().get_package_name_and_version(&p).unwrap(),
        ("foo".into(), "1.0".into())
    );
    // ... and without one it is an UnsupportedPackageError.
    let t = tempfile::tempdir().unwrap();
    let p = write_sdist(
        t.path(),
        &setup_py("import build_time_dependency", "foo", "1.0"),
        "tar.gz",
        None,
    );
    assert!(matches!(
        sdist_reader().get_package_name_and_version(&p),
        Err(PackagerError::UnsupportedPackage(_))
    ));
}

#[test]
fn sdist_default_setuptools_values_use_the_pkg_info_fallback() {
    if !have_setuptools() {
        eprintln!("skipped: python3 with setuptools not found");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let p = write_sdist(
        t.path(),
        &setup_py("", "UNKNOWN", "0.0.0"),
        "tar.gz",
        Some("Name: mypkg\nVersion: 1.0.0\n"),
    );
    assert_eq!(
        sdist_reader().get_package_name_and_version(&p).unwrap(),
        ("mypkg".into(), "1.0.0".into())
    );
}

#[test]
fn package_unit_cases() {
    let d = Path::new("");
    let py = python();
    let whl = |f: &str| Package::new(d, f, &py).unwrap();
    let p = whl("foobar-1.0-py3-none-any.whl");
    assert_eq!(p.dist_type, "wheel");
    assert_eq!(p.filename, "foobar-1.0-py3-none-any.whl");
    assert_eq!(p.identifier(), "foobar==1.0");
    assert_eq!(p.to_string(), "foobar==1.0(wheel)");
    assert_eq!(
        whl("foobar-2.0-py3-none-any.whl").data_dir(),
        "foobar-2.0.data"
    );
    assert_eq!(
        whl("foo_bar-2.0-py3-none-any.whl").identifier(),
        "foo-bar==2.0"
    );
    assert_eq!(
        whl("foo.bar-2.0-py3-none-any.whl").identifier(),
        "foo-bar==2.0"
    );
    assert_eq!(p, whl("foobar-1.0-py3-py39-manylinux1_x86_64.whl"));
    let distinct = set_of([p.clone(), whl("badbaz-1.0-py3-none-any.whl")]);
    assert_eq!(distinct.len(), 2);
    assert!(matches!(
        Package::new(d, "foobar.jpg", &py),
        Err(PackagerError::InvalidSourceDistributionName(_))
    ));
}

#[test]
fn package_sdist_and_wheel_collide_after_normalisation() {
    let py = python();
    for (sdist_name, wheel) in [
        ("foobar", "foobar-1.0-py3-none-any.whl"),
        ("Foobar", "foobar-1.0-py3-none-any.whl"),
        ("foobar", "Foobar-1.0-py3-none-any.whl"),
    ] {
        let t = tempfile::tempdir().unwrap();
        write_fake_sdist(t.path(), sdist_name, "1.0");
        let pkgs = set_of([
            Package::new(Path::new(""), wheel, &py).unwrap(),
            Package::new(t.path(), &format!("{sdist_name}-1.0.zip"), &py).unwrap(),
        ]);
        assert_eq!(pkgs.len(), 1, "{sdist_name} / {wheel}");
    }
}

/// One recorded `pip.main` call: args, env vars, shim.
type PipCall = (Vec<String>, Option<HashMap<String, String>>, String);
/// A scripted `pip.main` answer: rc, stdout, stderr.
type PipReturn = (i32, Vec<u8>, Vec<u8>);

/// Upstream's unit-test `FakePip`: records every call, answers from a queue, else `(0, "", "")`.
#[derive(Default)]
struct RecordingPip {
    calls: RefCell<Vec<PipCall>>,
    returns: RefCell<VecDeque<PipReturn>>,
}

impl Pip for RecordingPip {
    fn main(
        &self,
        args: &[String],
        env_vars: Option<HashMap<String, String>>,
        shim: &str,
    ) -> (i32, Vec<u8>, Vec<u8>) {
        self.calls
            .borrow_mut()
            .push((args.to_vec(), env_vars, shim.to_string()));
        self.returns
            .borrow_mut()
            .pop_front()
            .unwrap_or((0, vec![], vec![]))
    }
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn pip_runner_build_wheel_args_env_and_shim() {
    // test_does_propagate_env_vars: the original environment is passed through.
    std::env::set_var("LB_TEST_PROPAGATED_VAR", "bar");
    let pip = RecordingPip::default();
    let runner = PipRunner { pip: &pip };
    runner.build_wheel("foobar-1.0-py3-none-any.whl", Path::new("directory"), true);
    runner.build_wheel("foobar-1.0-py3-none-any.whl", Path::new("directory"), false);
    let calls = pip.calls.borrow();
    assert_eq!(calls.len(), 2);
    for (args, _, _) in calls.iter() {
        assert_eq!(
            *args,
            strings(&[
                "wheel",
                "--no-deps",
                "--wheel-dir",
                "directory",
                "foobar-1.0-py3-none-any.whl"
            ])
        );
    }
    let (with_c, without_c) = (calls[0].1.as_ref().unwrap(), calls[1].1.as_ref().unwrap());
    assert_eq!(
        with_c.get("LB_TEST_PROPAGATED_VAR").map(String::as_str),
        Some("bar")
    );
    for k in pip_no_compile_c_env_vars().keys() {
        assert_eq!(
            with_c.get(k),
            std::env::var(k).ok().as_ref(),
            "{k} untouched with C"
        );
        assert_eq!(without_c.get(k), pip_no_compile_c_env_vars().get(k));
    }
    assert_eq!(calls[0].2, "");
    assert_eq!(calls[1].2, PIP_NO_COMPILE_C_SHIM);
}

#[test]
fn pip_runner_download_args() {
    let pip = RecordingPip::default();
    let runner = PipRunner { pip: &pip };
    runner
        .download_all_dependencies(Path::new("requirements.txt"), Path::new("directory"))
        .unwrap();
    let platforms = [
        "any",
        "linux_x86_64",
        "manylinux1_x86_64",
        "manylinux2010_x86_64",
        "manylinux2014_x86_64",
        "manylinux_2_17_x86_64",
    ];
    let packages = strings(&["foo", "bar", "baz"]);
    runner.download_manylinux_wheels(&packages, Path::new("directory"), "abi", &platforms);
    runner.download_manylinux_wheels(&[], Path::new("directory"), "abi", &[]);
    let calls = pip.calls.borrow();
    assert_eq!(calls.len(), 4, "no call for an empty package list");
    assert_eq!(
        calls[0].0,
        strings(&[
            "download",
            "-r",
            "requirements.txt",
            "--dest",
            "directory",
            "--exists-action",
            "i"
        ])
    );
    let mut prefix = strings(&["download", "--only-binary=:all:", "--no-deps"]);
    for p in platforms {
        prefix.extend(strings(&["--platform", p]));
    }
    prefix.extend(strings(&[
        "--implementation",
        "cp",
        "--abi",
        "abi",
        "--dest",
        "directory",
    ]));
    for (i, pkg) in packages.iter().enumerate() {
        let mut want = prefix.clone();
        want.push(pkg.clone());
        assert_eq!(calls[i + 1].0, want);
    }
    for (_, env, _) in calls.iter() {
        assert!(env.is_none(), "downloads keep the original environment");
    }
}

#[test]
fn pip_runner_finds_local_directories() {
    for (stdout, want) in [
        (&b"Processing ../local-dir\n"[..], &["../local-dir"][..]),
        (
            b"Processing ../local-nested-dir (from xyz==123 and other info here)\n",
            &["../local-nested-dir"],
        ),
        (
            b"Processing ../local-dir-1\n\nsome pip output...\nProcessing ../local-dir-2\n  Link is a directory, ignoring download_dirProcessing ../local-dir-3\n",
            &["../local-dir-1", "../local-dir-2", "../local-dir-3"],
        ),
    ] {
        let pip = RecordingPip::default();
        pip.returns.borrow_mut().push_back((0, stdout.to_vec(), vec![]));
        PipRunner { pip: &pip }
            .download_all_dependencies(Path::new("requirements.txt"), Path::new("directory"))
            .unwrap();
        let calls = pip.calls.borrow();
        assert_eq!(calls.len(), want.len() + 1);
        for dir in want {
            let args = strings(&["wheel", "--no-deps", "--wheel-dir", "directory", dir]);
            assert!(calls.iter().any(|c| c.0 == args), "{dir}");
        }
    }
}

#[test]
fn pip_runner_download_errors() {
    for (err, want) in [
        (
            &b"Could not find a version that satisfies the requirement BadPackageName "[..],
            PackagerError::NoSuchPackage("BadPackageName".into()),
        ),
        (
            b"SomeNetworkingError: Details here.",
            PackagerError::PackageDownload("SomeNetworkingError: Details here.".into()),
        ),
        (b"", PackagerError::PackageDownload("Unknown error".into())),
    ] {
        let pip = RecordingPip::default();
        pip.returns
            .borrow_mut()
            .push_back((1, vec![], err.to_vec()));
        let got = PipRunner { pip: &pip }
            .download_all_dependencies(Path::new("requirements.txt"), Path::new("directory"))
            .unwrap_err();
        assert_eq!(got, want);
    }
    assert_eq!(
        PackagerError::NoSuchPackage("BadPackageName".into()).to_string(),
        "Could not satisfy the requirement: BadPackageName"
    );
}

#[test]
fn subprocess_pip_exec_string_and_real_pip() {
    // test_does_use_custom_pip_import_string / test_check_pip_runner_string_pip: the second
    // `;`-separated statement is the import string, the last one calls `main`. A fake "python"
    // prints its `-c` argument so the exec string can be inspected.
    let t = tempfile::tempdir().unwrap();
    let fake = t.path().join("fake-python");
    fs::write(&fake, "#!/bin/sh\nprintf '%s' \"$2\"\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let pip = SubprocessPip {
        python_exe: fake,
        import_string: "foobarbaz".into(),
    };
    let (rc, out, _) = pip.main(&strings(&["--version"]), None, "");
    assert_eq!(rc, 0);
    let exec = String::from_utf8(out).unwrap();
    let parts: Vec<&str> = exec.split(';').collect();
    assert_eq!(parts[1].trim(), "foobarbaz");
    assert!(parts.last().unwrap().contains("main"));
    assert_eq!(exec, "import sys; foobarbaz; sys.exit(main(['--version']))");

    // Functional: a real pip runs, and its error code and stderr propagate.
    let Ok(real) = SubprocessPip::new(&python()) else {
        eprintln!("skipped: python3 with pip not found");
        return;
    };
    assert_eq!(real.main(&strings(&["--version"]), None, "").0, 0);
    let (rc, _, err) = real.main(&strings(&["badcommand"]), None, "");
    assert_ne!(rc, 0);
    assert!(!err.is_empty());
}

/// L4: `ZipFile._extract_member` keeps absolute and `..` members, minus the unsafe parts.
#[test]
fn zip_member_paths_are_sanitised_like_zipfile() {
    for (name, want) in [
        ("/abs/x.py", "abs/x.py"),
        ("../../evil.py", "evil.py"),
        ("a/./b/../c", "a/b/c"),
        ("pkg/", "pkg"),
    ] {
        assert_eq!(zip_member_path(name), Path::new(want), "{name}");
    }
}

/// L5: `filename[:-4]` counts characters, so a non-`.whl` multi-byte name cannot panic.
#[test]
fn wheel_filename_cut_is_char_based() {
    let pip = FakePip::default();
    let b = builder(&pip, "python3.12", Architecture::X86_64);
    assert!(!b
        .is_compatible_wheel_filename("foo-1.0-py3-none-anyé€")
        .unwrap());
    assert!(!b.is_compatible_wheel_filename("é").unwrap());
}
