//! `scripts/upstream_pins.py`, which every Python oracle and harness calls before importing
//! samcli, samtranslator or aws_lambda_builders, refuses a reference that is not the pinned
//! upstream checkout (aws-sam-cli 1.174.1, serverless-application-model 1.118.0,
//! aws-lambda-builders 1.71.0). r20: the M2 oracle ran with `PYTHONPATH=<upstream>/aws-sam-cli`
//! only, so `samtranslator` came from site-packages (1.113.0) and nothing noticed.
//!
//! Each case builds a fake upstream dir of `__init__.py` files holding only `__version__`, so
//! nothing real is imported. Needs `python3`; without it the tests print SKIP, and fail under
//! `SAM_RS_STRICT=1`. The entry-script cases run under `unshare -rn` with an empty environment.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn strict() -> bool {
    std::env::var_os("SAM_RS_STRICT").is_some_and(|v| v == "1")
}

/// `python3` can start; else SKIP (dev run) or panic (`SAM_RS_STRICT=1`).
fn have_python() -> bool {
    let ok = Command::new("python3")
        .args(["-I", "-B", "-c", "pass"])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        assert!(!strict(), "SAM_RS_STRICT=1 and python3 is not available");
        eprintln!("SKIP: python3 is not available");
    }
    ok
}

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// `(checkout, package, version)`; a `None` version leaves the package out of its checkout.
type Pkg = (&'static str, &'static str, Option<&'static str>);

/// A fake upstream dir holding `pkgs`.
fn fake_upstream(name: &str, pkgs: &[Pkg]) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("upstream-pins")
        .join(name);
    let _ = fs::remove_dir_all(&root);
    for (checkout, pkg, version) in pkgs {
        let dir = root.join(checkout);
        fs::create_dir_all(&dir).unwrap();
        if let Some(v) = version {
            fs::create_dir_all(dir.join(pkg)).unwrap();
            fs::write(
                dir.join(pkg).join("__init__.py"),
                format!("__version__ = \"{v}\"\n"),
            )
            .unwrap();
        }
    }
    root
}

const PINNED: [Pkg; 3] = [
    ("aws-sam-cli", "samcli", Some("1.174.1")),
    (
        "serverless-application-model",
        "samtranslator",
        Some("1.118.0"),
    ),
    ("aws-lambda-builders", "aws_lambda_builders", Some("1.71.0")),
];

/// `upstream_pins.pin(<upstream>)`, then print where each package resolves.
fn pin(upstream: &Path) -> Output {
    Command::new("python3")
        .args(["-I", "-B", "-c"])
        .arg(
            "import sys, importlib.util\n\
             sys.path.insert(0, sys.argv[1])\n\
             import upstream_pins\n\
             upstream_pins.pin(sys.argv[2])\n\
             for n in ('samcli', 'samtranslator', 'aws_lambda_builders'):\n\
             \x20   print(n, importlib.util.find_spec(n).origin)\n",
        )
        .arg(repo().join("scripts"))
        .arg(upstream)
        .output()
        .expect("python3")
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn pin_accepts_the_pinned_checkouts_and_puts_them_first() {
    if !have_python() {
        return;
    }
    let up = fake_upstream("ok", &PINNED);
    let o = pin(&up);
    assert!(o.status.success(), "{}", stderr(&o));
    let out = String::from_utf8_lossy(&o.stdout);
    let up = fs::canonicalize(&up).unwrap();
    for (checkout, pkg, _) in PINNED {
        let want = format!("{pkg} {}/{checkout}/{pkg}/__init__.py", up.display());
        assert!(out.lines().any(|l| l == want), "{want} not in:\n{out}");
    }
}

#[test]
fn pin_refuses_a_wrong_translator_version() {
    if !have_python() {
        return;
    }
    let mut pkgs = PINNED;
    pkgs[1].2 = Some("1.113.0");
    let o = pin(&fake_upstream("old-translator", &pkgs));
    assert_eq!(o.status.code(), Some(1), "{}", stderr(&o));
    let err = stderr(&o);
    assert!(
        err.contains("upstream_pins: wrong Python reference"),
        "{err}"
    );
    assert!(err.contains("samtranslator 1.113.0 from "), "{err}");
    assert!(err.contains("want 1.118.0 from "), "{err}");
    assert!(
        !err.contains("samcli "),
        "only the wrong one is named: {err}"
    );
}

#[test]
fn pin_refuses_a_package_from_outside_its_checkout() {
    // The r20 bug: the translator checkout is not where the package resolves, so it comes
    // from site-packages (or nowhere). Either way the pin must refuse it.
    if !have_python() {
        return;
    }
    let mut pkgs = PINNED;
    pkgs[1].2 = None;
    let o = pin(&fake_upstream("no-translator", &pkgs));
    assert_eq!(o.status.code(), Some(1), "{}", stderr(&o));
    let err = stderr(&o);
    assert!(err.contains("samtranslator "), "{err}");
    assert!(err.contains("want 1.118.0 from "), "{err}");
}

/// Each entry script that imports the reference exits on a wrong version before it runs
/// anything: `(script, upstream passed as argv)`.
#[test]
fn entry_scripts_exit_on_a_wrong_version() {
    if !have_python() {
        return;
    }
    let mut old_translator = PINNED;
    old_translator[1].2 = Some("1.113.0");
    let mut old_builders = PINNED;
    old_builders[2].2 = Some("1.70.0");
    let cases: [(&str, &[Pkg], &str, bool); 3] = [
        (
            "crates/sam-cli/tests/m2/sam_oracle.py",
            &old_translator,
            "samtranslator 1.113.0",
            false,
        ),
        (
            "crates/sam-local/tests/m4/sam_py.py",
            &old_translator,
            "samtranslator 1.113.0",
            false,
        ),
        (
            "crates/lambda-builders/tests/oracle/lambda_builders_oracle.py",
            &old_builders,
            "aws_lambda_builders 1.70.0",
            true,
        ),
    ];
    for (i, (script, pkgs, named, upstream_arg)) in cases.into_iter().enumerate() {
        let up = fake_upstream(&format!("entry-{i}"), pkgs);
        let home = up.join("home");
        fs::create_dir_all(&home).unwrap();
        let mut c = Command::new("unshare");
        c.args(["-rn", "python3", "-I", "-B"])
            .arg(repo().join(script));
        if upstream_arg {
            c.arg(&up);
        } else {
            c.args(["--", "--version"]);
        }
        c.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &home)
            .env("SAM_UPSTREAM_DIR", &up);
        let o = c.output().expect("unshare -rn python3");
        let err = stderr(&o);
        assert!(
            !err.contains("unshare:"),
            "unshare -rn failed ({err}); never run without a network namespace"
        );
        assert_eq!(o.status.code(), Some(1), "{script}: {err}");
        assert!(err.contains(named), "{script}: {err}");
        assert!(o.stdout.is_empty(), "{script} printed before the pin");
    }
}
