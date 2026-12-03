//! Lambda runtimes, base images and debug entrypoints.
//!
//! Ports `samcli/local/docker/lambda_image.py::Runtime`, `samcli/lib/utils/architecture.py`
//! and `samcli/local/docker/lambda_debug_settings.py`.

use std::collections::BTreeMap;

use crate::LocalError;

pub const X86_64: &str = "x86_64";
pub const ARM64: &str = "arm64";

/// Every runtime `sam local` can emulate, with the architectures that have an image
/// (`SUPPORTED_RUNTIMES` in `architecture.py`).
pub const SUPPORTED_RUNTIMES: &[(&str, &[&str])] = &[
    ("nodejs16.x", &[ARM64, X86_64]),
    ("nodejs18.x", &[ARM64, X86_64]),
    ("nodejs20.x", &[ARM64, X86_64]),
    ("nodejs22.x", &[ARM64, X86_64]),
    ("nodejs24.x", &[ARM64, X86_64]),
    ("nodejs26.x", &[ARM64, X86_64]),
    ("python3.8", &[ARM64, X86_64]),
    ("python3.9", &[ARM64, X86_64]),
    ("python3.10", &[ARM64, X86_64]),
    ("python3.11", &[ARM64, X86_64]),
    ("python3.12", &[ARM64, X86_64]),
    ("python3.13", &[ARM64, X86_64]),
    ("python3.14", &[ARM64, X86_64]),
    ("python3.15", &[ARM64, X86_64]),
    ("ruby3.2", &[ARM64, X86_64]),
    ("ruby3.3", &[ARM64, X86_64]),
    ("ruby3.4", &[ARM64, X86_64]),
    ("ruby4.0", &[ARM64, X86_64]),
    ("java8.al2", &[ARM64, X86_64]),
    ("java8.al2023", &[ARM64, X86_64]),
    ("java11", &[ARM64, X86_64]),
    ("java11.al2023", &[ARM64, X86_64]),
    ("java17", &[ARM64, X86_64]),
    ("java17.al2023", &[ARM64, X86_64]),
    ("java21", &[ARM64, X86_64]),
    ("java25", &[ARM64, X86_64]),
    ("go1.x", &[X86_64]),
    ("dotnet6", &[ARM64, X86_64]),
    ("dotnet8", &[ARM64, X86_64]),
    ("dotnet10", &[ARM64, X86_64]),
    ("provided", &[X86_64]),
    ("provided.al2", &[ARM64, X86_64]),
    ("provided.al2023", &[ARM64, X86_64]),
];

pub fn is_supported(runtime: &str) -> bool {
    SUPPORTED_RUNTIMES.iter().any(|(r, _)| *r == runtime)
}

fn archs(runtime: &str) -> &'static [&'static str] {
    SUPPORTED_RUNTIMES
        .iter()
        .find(|(r, _)| *r == runtime)
        .map(|(_, a)| *a)
        .unwrap_or(&[])
}

/// `validate_architecture_runtime`.
pub fn validate_architecture(runtime: &str, architecture: &str) -> Result<(), LocalError> {
    let a = archs(runtime);
    if !a.is_empty() && !a.contains(&architecture) {
        return Err(LocalError::User(format!(
            "Runtime {runtime} is not supported on '{architecture}' architecture"
        )));
    }
    Ok(())
}

/// `Runtime.get_image_name_tag`: `python3.13` -> `python:3.13-x86_64`, `provided.al2023` ->
/// `provided:al2023-x86_64`, `nodejs22.x` -> `nodejs:22-x86_64`, `dotnet8` -> `dotnet:8-x86_64`.
pub fn image_name_tag(runtime: &str, architecture: &str) -> String {
    let mut tag = if runtime == "provided" {
        "provided:alami".to_string()
    } else if runtime.starts_with("provided") {
        runtime.replace('.', ":")
    } else if let Some(v) = runtime.strip_prefix("dotnet") {
        format!("dotnet:{v}")
    } else {
        // re.sub(r"^([a-z]+)([0-9][a-z0-9\.]*)$", r"\1:\2", runtime).replace(".x", "")
        let split = runtime.find(|c: char| c.is_ascii_digit());
        let t = match split {
            Some(i)
                if i > 0
                    && runtime[..i].chars().all(|c| c.is_ascii_lowercase())
                    && runtime[i..]
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.') =>
            {
                format!("{}:{}", &runtime[..i], &runtime[i..])
            }
            _ => runtime.to_string(),
        };
        t.replace(".x", "")
    };
    if archs(runtime).len() > 1 {
        tag = format!("{tag}-{architecture}");
    }
    tag
}

/// Upstream's base image repo for ZIP functions.
pub const INVOKE_REPO_PREFIX: &str = "public.ecr.aws/lambda";
/// Tag marker of the overlay image that carries RIE.
pub const RAPID_IMAGE_TAG_PREFIX: &str = "rapid";

/// The base image and the rapid overlay tag for a ZIP function, as `LambdaImage.build` names
/// them when there are no layers: `public.ecr.aws/lambda/python:3.13-x86_64` and
/// `public.ecr.aws/lambda/python:3.13-rapid-x86_64`.
pub fn zip_images(runtime: &str, architecture: &str) -> (String, String) {
    let tag = image_name_tag(runtime, architecture);
    let number = tag.split([':', '-']).nth(1).unwrap_or("").to_string();
    let base = format!("{INVOKE_REPO_PREFIX}/{tag}");
    let repo = base.split(':').next().unwrap_or(&base).replace('@', "");
    let rapid = format!("{repo}:{number}-{RAPID_IMAGE_TAG_PREFIX}-{architecture}");
    (base, rapid)
}

/// The rapid tag for an IMAGE function: `<repo>:rapid-<arch>`.
pub fn image_function_rapid(image: &str, architecture: &str) -> String {
    let repo = image.split(':').next().unwrap_or(image).replace('@', "");
    format!("{repo}:{RAPID_IMAGE_TAG_PREFIX}-{architecture}")
}

/// RIE entrypoint (`LambdaContainer._get_default_entry_point`); `SAM_CLI_RIE_DEV=1` switches
/// the log level to debug.
pub fn default_entrypoint() -> Vec<String> {
    let level = if std::env::var("SAM_CLI_RIE_DEV").as_deref() == Ok("1") {
        "debug"
    } else {
        "error"
    };
    vec![
        "/var/rapid/aws-lambda-rie".into(),
        "--log-level".into(),
        level.into(),
    ]
}

/// Debugging options for one invoke (`DebugContext`). `Debug` prints the keys of
/// `container_env_vars` only (r24 F05).
#[derive(Clone, Default)]
pub struct DebugOptions {
    /// `--debug-port`; each one is published `127.0.0.1:<p>` -> `<p>`.
    pub debug_ports: Vec<u16>,
    /// `--debug-args`, split on single spaces as upstream.
    pub debug_args: Option<String>,
    /// `--debugger-path`, mounted read-only at `/tmp/lambci_debug_files`.
    pub debugger_path: Option<String>,
    /// `--container-env-vars`.
    pub container_env_vars: BTreeMap<String, String>,
}

impl std::fmt::Debug for DebugOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DebugOptions")
            .field("debug_ports", &self.debug_ports)
            .field("debug_args", &self.debug_args)
            .field("debugger_path", &self.debugger_path)
            .field(
                "container_env_vars",
                &crate::env_vars::keys(self.container_env_vars.keys()),
            )
            .finish()
    }
}

impl DebugOptions {
    pub fn is_active(&self) -> bool {
        !self.debug_ports.is_empty()
    }
}

pub const DEBUGGER_MOUNT_PATH: &str = "/tmp/lambci_debug_files";

/// `LambdaDebugSettings.get_debug_settings` (via `_get_debug_settings`): the entrypoint and
/// the extra env vars for a runtime. Without debug ports this is the plain RIE entrypoint.
pub fn debug_settings(
    runtime: Option<&str>,
    debug: Option<&DebugOptions>,
) -> Result<(Vec<String>, BTreeMap<String, String>), LocalError> {
    let entry = default_entrypoint();
    let Some(d) = debug.filter(|d| d.is_active()) else {
        return Ok((entry, BTreeMap::new()));
    };
    let port = d.debug_ports[0];
    let args: Vec<String> = d
        .debug_args
        .as_deref()
        .filter(|a| !a.is_empty())
        .map(|a| a.split(' ').map(str::to_string).collect())
        .unwrap_or_default();
    // Upstream's DebugSettings use a fixed "error" level RIE entry.
    let entry: Vec<String> = vec![
        "/var/rapid/aws-lambda-rie".into(),
        "--log-level".into(),
        "error".into(),
    ];
    let mut env = BTreeMap::new();
    let user_env = d.container_env_vars.clone();
    let joined = args.join(" ");
    let java_old = |addr: String| {
        format!(
            "-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,quiet=y,address={addr} \
             -XX:MaxHeapSize=2834432k -XX:MaxMetaspaceSize=163840k -XX:ReservedCodeCacheSize=81920k \
             -XX:+UseSerialGC -XX:-TieredCompilation -Djava.net.preferIPv4Stack=true"
        )
    };
    let rt = runtime.unwrap_or("");
    let entrypoint = match rt {
        "java8.al2" | "java8.al2023" => {
            env.insert(
                "_JAVA_OPTIONS".into(),
                format!("{} -Xshare:off{joined}", java_old(port.to_string())),
            );
            entry
        }
        "java11" | "java11.al2023" => {
            env.insert(
                "_JAVA_OPTIONS".into(),
                format!("{}{joined}", java_old(format!("*:{port}"))),
            );
            entry
        }
        "java17" | "java17.al2023" | "java21" | "java25" => {
            env.insert(
                "_JAVA_OPTIONS".into(),
                format!(
                    "-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,quiet=y,address=*:{port} \
                     -XX:MaxHeapSize=2834432k -XX:+UseSerialGC -XX:+TieredCompilation \
                     -XX:TieredStopAtLevel=1 -Djava.net.preferIPv4Stack=true{joined}"
                ),
            );
            entry
        }
        "dotnet6" | "dotnet8" | "dotnet10" => {
            env.insert("_AWS_LAMBDA_DOTNET_DEBUGGING".into(), "1".into());
            let mut e = entry;
            e.push("/var/runtime/bootstrap".into());
            e.extend(args);
            e
        }
        "go1.x" => {
            env.insert("_AWS_LAMBDA_GO_DEBUGGING".into(), "1".into());
            env.insert(
                "_AWS_LAMBDA_GO_DELVE_API_VERSION".into(),
                delve_api_version(&args).to_string(),
            );
            env.insert("_AWS_LAMBDA_GO_DELVE_LISTEN_PORT".into(), port.to_string());
            env.insert(
                "_AWS_LAMBDA_GO_DELVE_PATH".into(),
                format!("{DEBUGGER_MOUNT_PATH}/dlv"),
            );
            entry
        }
        r if r.starts_with("nodejs") => {
            let v = r.trim_start_matches("nodejs").trim_end_matches(".x");
            env.insert(
                "NODE_PATH".into(),
                format!(
                    "/opt/nodejs/node_modules:/opt/nodejs/node{v}/node_modules:/var/runtime/node_modules:/var/runtime:/var/task"
                ),
            );
            env.insert(
                "NODE_OPTIONS".into(),
                format!("--inspect-brk=0.0.0.0:{port} --max-http-header-size 81920"),
            );
            env.insert("AWS_EXECUTION_ENV".into(), format!("AWS_Lambda_{r}"));
            let mut e = entry;
            e.push("/var/lang/bin/node".into());
            e.extend(args);
            e.extend(["--no-lazy".into(), "--expose-gc".into()]);
            e.push("/var/runtime/index.mjs".into());
            e
        }
        r if r.starts_with("python3.") => {
            let mut e = entry;
            e.push(format!("/var/lang/bin/{r}"));
            e.extend(args);
            e.push("/var/runtime/bootstrap.py".into());
            e
        }
        "" => {
            let mut e = entry;
            e.extend(args);
            e
        }
        other => {
            return Err(LocalError::User(format!(
                "Debugging is not currently supported for {other}"
            )))
        }
    };
    // `**_container_env_vars` comes last in every upstream mapping, so user values win.
    env.extend(user_env);
    Ok((entrypoint, env))
}

/// `parse_go_delve_api_version`: `-delveAPI <n>` (default 1).
fn delve_api_version(args: &[String]) -> i64 {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if let Some(v) = a.strip_prefix("-delveAPI=") {
            return v.parse().unwrap_or(1);
        }
        if a == "-delveAPI" {
            return it.next().and_then(|v| v.parse().ok()).unwrap_or(1);
        }
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// r24 F05: `Debug` of the debug options lists `--container-env-vars` keys only.
    #[test]
    fn debug_options_debug_hides_env_values() {
        let mut d = DebugOptions {
            debug_ports: vec![5858],
            ..Default::default()
        };
        d.container_env_vars
            .insert("API_KEY".into(), "fake-api-value".into());
        let out = format!("{d:?}");
        assert!(!out.contains("fake-"), "{out}");
        assert!(out.contains(r#"container_env_vars: ["API_KEY"]"#), "{out}");
        assert!(out.contains("debug_ports: [5858]"), "{out}");
    }

    // tests/unit/local/docker/test_lambda_image.py::test_get_image_name_tag (subset)
    #[test]
    fn image_name_tags() {
        assert_eq!(image_name_tag("python3.13", X86_64), "python:3.13-x86_64");
        assert_eq!(image_name_tag("nodejs22.x", ARM64), "nodejs:22-arm64");
        assert_eq!(image_name_tag("java8.al2", X86_64), "java:8.al2-x86_64");
        assert_eq!(image_name_tag("java21", X86_64), "java:21-x86_64");
        assert_eq!(image_name_tag("dotnet8", X86_64), "dotnet:8-x86_64");
        assert_eq!(image_name_tag("ruby3.4", X86_64), "ruby:3.4-x86_64");
        assert_eq!(image_name_tag("go1.x", X86_64), "go:1");
        assert_eq!(image_name_tag("provided", X86_64), "provided:alami");
        assert_eq!(
            image_name_tag("provided.al2023", X86_64),
            "provided:al2023-x86_64"
        );
    }

    #[test]
    fn zip_image_names() {
        assert_eq!(
            zip_images("python3.13", X86_64),
            (
                "public.ecr.aws/lambda/python:3.13-x86_64".into(),
                "public.ecr.aws/lambda/python:3.13-rapid-x86_64".into()
            )
        );
        assert_eq!(
            zip_images("provided.al2023", ARM64).1,
            "public.ecr.aws/lambda/provided:al2023-rapid-arm64"
        );
        assert_eq!(
            image_function_rapid("myimage:v1", X86_64),
            "myimage:rapid-x86_64"
        );
    }

    #[test]
    fn arch_validation() {
        assert!(validate_architecture("python3.13", ARM64).is_ok());
        assert!(validate_architecture("go1.x", ARM64).is_err());
    }

    // tests/unit/local/docker/test_lambda_debug_settings.py (shape checks)
    #[test]
    fn debug_entrypoints() {
        let d = DebugOptions {
            debug_ports: vec![5858],
            debug_args: Some("-m debugpy --listen 0.0.0.0:5858".into()),
            ..Default::default()
        };
        let (e, env) = debug_settings(Some("python3.13"), Some(&d)).unwrap();
        assert_eq!(
            e,
            [
                "/var/rapid/aws-lambda-rie",
                "--log-level",
                "error",
                "/var/lang/bin/python3.13",
                "-m",
                "debugpy",
                "--listen",
                "0.0.0.0:5858",
                "/var/runtime/bootstrap.py"
            ]
        );
        assert!(env.is_empty());
        let (_, env) = debug_settings(Some("nodejs22.x"), Some(&d)).unwrap();
        assert_eq!(
            env["NODE_OPTIONS"],
            "--inspect-brk=0.0.0.0:5858 --max-http-header-size 81920"
        );
        assert!(debug_settings(Some("ruby3.4"), Some(&d)).is_err());
        let (e, env) = debug_settings(Some("ruby3.4"), None).unwrap();
        assert_eq!(e.len(), 3);
        assert!(env.is_empty());
        let go = DebugOptions {
            debug_ports: vec![1],
            debug_args: Some("-delveAPI 2".into()),
            ..Default::default()
        };
        let (_, env) = debug_settings(Some("go1.x"), Some(&go)).unwrap();
        assert_eq!(env["_AWS_LAMBDA_GO_DELVE_API_VERSION"], "2");
    }
}
