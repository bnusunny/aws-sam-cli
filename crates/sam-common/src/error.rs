//! The user-facing error type. Library crates define their own `thiserror` enums and
//! convert into this one at the command boundary.

/// Errors surfaced by the `sam` binary.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A command or feature that has not been ported yet.
    #[error("`{0}` is not yet implemented in sam-rs")]
    NotImplemented(String),

    /// Bad user input: maps to upstream `UserException` (exit code 1).
    #[error("{0}")]
    User(String),

    /// `samconfig.toml` could not be read or parsed.
    #[error("invalid config file {path}: {message}")]
    Config { path: String, message: String },

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl Error {
    /// Process exit code. User errors exit 1 (as upstream `UserException`), unexpected
    /// failures exit 255, and "not implemented" exits 2 so scripts can tell a missing
    /// port apart from a real failure.
    pub fn exit_code(&self) -> i32 {
        match self {
            Error::NotImplemented(_) => 2,
            Error::User(_) | Error::Config { .. } => 1,
            Error::Io(_) => 255,
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
