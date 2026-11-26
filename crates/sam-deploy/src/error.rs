//! Errors with upstream's user-facing messages (`samcli/commands/package/exceptions.py`,
//! `samcli/commands/deploy/exceptions.py`, `samcli/commands/delete/exceptions.py`).

use sam_common::aws::AwsError;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeployError {
    /// click's `Abort` (end of input at a prompt): the CLI prints `Aborted!`, exit 1.
    #[error("Aborted!")]
    Aborted,
    // ---- package
    #[error("Parameter {property_name} of resource {resource_id} refers to a file or folder that does not exist {local_path}")]
    InvalidLocalPath {
        resource_id: String,
        property_name: String,
        local_path: String,
    },
    #[error("{property_name} parameter of {resource_id} resource is invalid. It must be a S3 URL or path to CloudFormation template file. Actual: {template_path}")]
    InvalidTemplateUrlParameter {
        resource_id: String,
        property_name: String,
        template_path: String,
    },
    #[error("Unable to upload artifact {property_value} referenced by {property_name} parameter of {resource_id} resource.\n{ex}")]
    ExportFailed {
        resource_id: String,
        property_name: String,
        property_value: String,
        ex: String,
    },
    #[error("Unable to delete artifact referenced by {property_name} parameter of {resource_id} resource.\n{ex}")]
    DeleteArtifactFailed {
        resource_id: String,
        property_name: String,
        ex: String,
    },
    #[error("Image not found for {property_name} parameter of {resource_id} resource. \n")]
    ImageNotFound {
        resource_id: String,
        property_name: String,
    },
    #[error("{0}")]
    EcrAuthorization(String),
    #[error("{0}")]
    DockerPushFailed(String),
    /// `TemplateNotFoundException` (`get_template_data`).
    #[error("Template file not found at {0}")]
    TemplateNotFound(String),
    #[error("Failed to package template: {template_file}. \n {ex}")]
    PackageFailed { template_file: String, ex: String },
    #[error("\nS3 Bucket does not exist.")]
    NoSuchBucket,
    #[error("\nS3 Bucket not specified, use --s3-bucket to specify a bucket name, or use --resolve-s3 to create a managed default bucket, or run sam deploy --guided")]
    BucketNotSpecified,
    #[error("Cannot use both --resolve-s3 and --s3-bucket parameters. Please use only one.")]
    PackageResolveS3AndS3Set,
    #[error("Failed to initiate signing job: {0}")]
    CodeSigningInitiation(String),

    // ---- deploy
    #[error("No changes to deploy. Stack {stack_name} is up to date")]
    ChangeEmpty { stack_name: String },
    #[error("Failed to create changeset for the stack: {stack_name}, {msg}")]
    ChangeSet { stack_name: String, msg: String },
    #[error("Failed to create/update the stack: {stack_name}, {msg}")]
    DeployFailed { stack_name: String, msg: String },
    #[error("Failed to get outputs from stack: {stack_name}, {msg}")]
    DeployStackOutputFailed { stack_name: String, msg: String },
    #[error("{0} : deployment s3 bucket is in a different region, try sam deploy --guided")]
    DeployBucketInDifferentRegion(String),
    #[error("Templates with a size greater than 51,200 bytes must be deployed via an S3 Bucket. Please add the --s3-bucket parameter to your command. The local template will be copied to that S3 bucket and then deployed.")]
    DeployBucketRequired,
    #[error("Cannot use both --resolve-s3 and --s3-bucket parameters in non-guided deployments. Please use only one or use the --guided option for a guided deployment.")]
    DeployResolveS3AndS3Set,
    #[error("Was not able to find a stack with the name: {0}, please check your parameters and try again.")]
    DeployStackStatusMissing(String),
    #[error("Failed to create managed resources: {0}")]
    ManagedStack(String),
    /// `UserException` with a free-form message.
    #[error("{0}")]
    User(String),
    #[error("{0}")]
    Usage(String),

    // ---- delete
    #[error("Failed to delete the stack: {stack_name}, msg: {msg}{}", status_suffix(.stack_status))]
    DeleteFailed {
        stack_name: String,
        msg: String,
        stack_status: Option<String>,
    },
    #[error("Stack {stack_name} could not be deleted as it encountered DELETE_FAILED, msg: {msg}{}", status_suffix(.stack_status))]
    CfDeleteFailedStatus {
        stack_name: String,
        msg: String,
        stack_status: Option<String>,
    },
    #[error("Failed to fetch the template for the stack: {stack_name}, {msg}")]
    FetchTemplateFailed { stack_name: String, msg: String },
    #[error("Failed to complete an API call to fetch stack information for {stack_name}: {msg}")]
    StackFetch { stack_name: String, msg: String },
    #[error("Stack {0} cannot be deleted while TerminationProtection is enabled.")]
    StackProtectionEnabled(String),

    // ---- plumbing
    #[error("{0}")]
    Aws(String),
    #[error("{0}")]
    Io(String),
    #[error("{0}")]
    Template(String),
}

impl DeployError {
    /// The process exit code upstream ends with: click's 2 for a usage error, 1 for
    /// every `UserException`.
    pub fn exit_code(&self) -> i32 {
        match self {
            DeployError::Usage(_) => 2,
            _ => 1,
        }
    }
}

fn status_suffix(s: &Option<String>) -> String {
    match s {
        Some(s) if !s.is_empty() => format!(", status: {s}"),
        _ => String::new(),
    }
}

impl From<std::io::Error> for DeployError {
    fn from(e: std::io::Error) -> Self {
        DeployError::Io(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, DeployError>;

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

/// `str(botocore.exceptions.ClientError)`:
/// `An error occurred (<Code>) when calling the <Operation> operation: <Message>`.
pub fn client_error(operation: &str, e: &AwsError) -> String {
    match e {
        AwsError::Service { code, message } => {
            format!("An error occurred ({code}) when calling the {operation} operation: {message}")
        }
        other => other.to_string(),
    }
}

/// The service error code, if any.
pub fn error_code(e: &AwsError) -> Option<&str> {
    match e {
        AwsError::Service { code, .. } => Some(code),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // F6: click exits 2 on a UsageError; UserException exits 1.
    #[test]
    fn usage_errors_exit_2_like_click() {
        let usage =
            DeployError::Usage("--confirm-changeset is not compatible with --output json".into());
        assert_eq!(usage.exit_code(), 2);
        assert_eq!(DeployError::NoSuchBucket.exit_code(), 1);
        assert_eq!(DeployError::Io("x".into()).exit_code(), 1);
    }
}
