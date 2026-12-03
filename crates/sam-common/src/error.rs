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

/// Rewrites an OS error on `path` to `str(OSError)` as Python raises it from `open()`
/// / `os.stat()`: `[Errno 2] No such file or directory: '<path>'`. The strerror text is
/// libc's in both. Errors without an errno keep Rust's text.
pub fn py_oserror(e: std::io::Error, path: &str) -> std::io::Error {
    let Some(errno) = e.raw_os_error() else {
        return e;
    };
    let text = e.to_string();
    let strerror = text
        .strip_suffix(&format!(" (os error {errno})"))
        .unwrap_or(&text);
    std::io::Error::new(
        e.kind(),
        format!("[Errno {errno}] {strerror}: {}", py_str_repr(path)),
    )
}

/// Python `repr()` of a str.
// shortcut: escapes only `\\`, the quote and ASCII control characters; Python also
// escapes non-printable non-ASCII (e.g. U+200B). Extend if such paths show up.
fn py_str_repr(s: &str) -> String {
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
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}
