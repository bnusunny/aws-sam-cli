//! Supported runtimes and architectures. Upstream: `supported_runtimes.py`, `architecture.py`.

use std::fmt;

use serde::{Deserialize, Serialize};

pub const NODEJS_RUNTIMES: &[&str] = &[
    "nodejs16.x",
    "nodejs18.x",
    "nodejs20.x",
    "nodejs22.x",
    "nodejs24.x",
    "nodejs26.x",
];
pub const PYTHON_RUNTIMES: &[&str] = &[
    "python3.8",
    "python3.9",
    "python3.10",
    "python3.11",
    "python3.12",
    "python3.13",
    "python3.14",
    "python3.15",
];
pub const RUBY_RUNTIMES: &[&str] = &["ruby3.2", "ruby3.3", "ruby3.4", "ruby4.0"];
pub const JAVA_RUNTIMES: &[&str] = &["java8", "java11", "java17", "java21", "java25"];
pub const GO_RUNTIMES: &[&str] = &["go1.x"];
pub const DOTNET_RUNTIMES: &[&str] = &["dotnet6", "dotnet8", "dotnet10"];
pub const CUSTOM_RUNTIMES: &[&str] = &["provided", "provided.al2", "provided.al2023"];

pub fn all_runtimes() -> impl Iterator<Item = &'static str> {
    [
        NODEJS_RUNTIMES,
        PYTHON_RUNTIMES,
        RUBY_RUNTIMES,
        JAVA_RUNTIMES,
        GO_RUNTIMES,
        DOTNET_RUNTIMES,
        CUSTOM_RUNTIMES,
    ]
    .into_iter()
    .flatten()
    .copied()
}

/// `RUNTIME_ARCHITECTURES`: every supported runtime supports both architectures today.
pub fn runtime_architectures(runtime: &str) -> Option<&'static [Architecture]> {
    all_runtimes()
        .any(|r| r == runtime)
        .then_some(&[Architecture::Arm64, Architecture::X86_64][..])
}

/// Upstream `architecture.X86_64` / `ARM64`, serialised as `"x86_64"` / `"arm64"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Architecture {
    #[default]
    #[serde(rename = "x86_64")]
    X86_64,
    #[serde(rename = "arm64")]
    Arm64,
}

impl Architecture {
    pub fn as_str(self) -> &'static str {
        match self {
            Architecture::X86_64 => "x86_64",
            Architecture::Arm64 => "arm64",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "x86_64" => Some(Self::X86_64),
            "arm64" => Some(Self::Arm64),
            _ => None,
        }
    }
}

impl fmt::Display for Architecture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
