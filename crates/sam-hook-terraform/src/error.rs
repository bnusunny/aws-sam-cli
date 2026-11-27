//! The exceptions the prepare hook raises (`samcli/lib/hook/exceptions.py`,
//! `samcli/hook_packages/terraform/hooks/prepare/exceptions.py`). Every variant's
//! `Display` is the upstream `str(exception)`.

/// `os.linesep` on the platforms sam-rs targets.
pub(crate) const LINE_SEP: &str = "\n";

const ONE_LAMBDA_LAYER_LINKING_ISSUE_LINK: &str = "https://github.com/aws/aws-sam-cli/issues/4395";
const LOCAL_VARIABLES_SUPPORT_ISSUE_LINK: &str = "https://github.com/aws/aws-sam-cli/issues/4396";
const APPLY_WORK_AROUND_MESSAGE: &str = "Run terraform apply to populate these values.";

/// One variant per upstream exception base class the hook raises. Linking limitation
/// subclasses (`OneLambdaLayerLinkingLimitationException`, ...) only differ by name, which is
/// kept in `class`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PrepareError {
    /// `PrepareHookException`.
    #[error("{0}")]
    Prepare(String),
    /// `TerraformCloudException`.
    #[error("{0}")]
    TerraformCloud(String),
    /// `UnallowedEnvironmentVariableArgumentException`.
    #[error("{0}")]
    UnallowedEnvironmentVariableArgument(String),
    /// `InvalidSamMetadataPropertiesException`.
    #[error("{0}")]
    InvalidSamMetadataProperties(String),
    /// `InvalidResourceLinkingException` and its subclass `UnexpectedDestinationResource`;
    /// the message already carries the "An error occurred when attempting to link two
    /// resources: " prefix.
    #[error("{message}")]
    InvalidResourceLinking {
        class: &'static str,
        message: String,
    },
    /// `OneResourceLinkingLimitationException` subclasses.
    #[error("{message}")]
    OneResourceLinkingLimitation {
        class: &'static str,
        message: String,
    },
    /// `LocalVariablesLinkingLimitationException` subclasses.
    #[error("{message}")]
    LocalVariablesLinkingLimitation {
        class: &'static str,
        message: String,
    },
    /// `OpenAPIBodyNotSupportedException`.
    #[error("{0}")]
    OpenApiBodyNotSupported(String),
    /// Where upstream crashes with a non-`UserException`: `class` is the Python exception
    /// type (`KeyError`, `TypeError`, `ValueError`, `JSONDecodeError`), `message` is
    /// `str(exception)`.
    #[error("{message}")]
    Unexpected {
        class: &'static str,
        message: String,
    },
}

impl PrepareError {
    /// The upstream exception class name.
    pub fn class_name(&self) -> &'static str {
        match self {
            PrepareError::Prepare(_) => "PrepareHookException",
            PrepareError::TerraformCloud(_) => "TerraformCloudException",
            PrepareError::UnallowedEnvironmentVariableArgument(_) => {
                "UnallowedEnvironmentVariableArgumentException"
            }
            PrepareError::InvalidSamMetadataProperties(_) => {
                "InvalidSamMetadataPropertiesException"
            }
            PrepareError::InvalidResourceLinking { class, .. }
            | PrepareError::OneResourceLinkingLimitation { class, .. }
            | PrepareError::LocalVariablesLinkingLimitation { class, .. }
            | PrepareError::Unexpected { class, .. } => class,
            PrepareError::OpenApiBodyNotSupported(_) => "OpenAPIBodyNotSupportedException",
        }
    }

    pub(crate) fn unexpected(class: &'static str, message: impl Into<String>) -> Self {
        PrepareError::Unexpected {
            class,
            message: message.into(),
        }
    }

    /// `InvalidResourceLinkingException(message)`.
    pub(crate) fn invalid_linking(message: impl AsRef<str>) -> Self {
        PrepareError::InvalidResourceLinking {
            class: "InvalidResourceLinkingException",
            message: format!(
                "An error occurred when attempting to link two resources: {}",
                message.as_ref()
            ),
        }
    }

    /// `UnexpectedDestinationResource(message)`.
    pub(crate) fn unexpected_destination(message: impl AsRef<str>) -> Self {
        PrepareError::InvalidResourceLinking {
            class: "UnexpectedDestinationResource",
            message: format!(
                "An error occurred when attempting to link two resources: {}",
                message.as_ref()
            ),
        }
    }

    /// `OneResourceLinkingLimitationException(dest_resource_list, source_resource_id)`;
    /// `dest_resource_list` is already Python `str()`-formatted.
    pub(crate) fn one_resource_linking(
        class: &'static str,
        dest_resource_list: &str,
        source_resource_id: &str,
    ) -> Self {
        let msg = format!(
            "AWS SAM CLI could not process a Terraform project that contains a source resource that is linked to more \
             than one destination resource. Destination resource(s) defined by {dest_resource_list} could not be linked to \
             source resource {source_resource_id}.{LINE_SEP}Related issue: {ONE_LAMBDA_LAYER_LINKING_ISSUE_LINK}."
        );
        PrepareError::OneResourceLinkingLimitation {
            class,
            message: apply_limitation(&msg),
        }
    }

    /// `LocalVariablesLinkingLimitationException(local_variable_reference, dest_resource_list)`.
    pub(crate) fn local_variables_linking(
        class: &'static str,
        local_variable_reference: &str,
        dest_resource_list: &str,
    ) -> Self {
        let msg = format!(
            "AWS SAM CLI could not process a Terraform project that uses local variables to define linked resources. \
             Destination resource(s) defined by {local_variable_reference} could not be linked to destination \
             resource {dest_resource_list}.{LINE_SEP}Related issue: {LOCAL_VARIABLES_SUPPORT_ISSUE_LINK}."
        );
        PrepareError::LocalVariablesLinkingLimitation {
            class,
            message: apply_limitation(&msg),
        }
    }

    /// `OpenAPIBodyNotSupportedException(api_id)`.
    pub(crate) fn openapi_body_not_supported(api_id: &str) -> Self {
        let msg = format!(
            "AWS SAM CLI is unable to process a Terraform project that uses an OpenAPI specification to \
             define the API Gateway resource. AWS SAM CLI does not currently support this \
             functionality. Affected resource: {api_id}."
        );
        PrepareError::OpenApiBodyNotSupported(apply_limitation(&msg))
    }
}

/// `ApplyLimitationException.__init__`'s message format.
fn apply_limitation(message: &str) -> String {
    format!("{message}{LINE_SEP}{LINE_SEP}{APPLY_WORK_AROUND_MESSAGE}")
}

/// `str(OSError)` for an `io::Error` raised on `path`: `[Errno 2] No such file or
/// directory: '<path>'`.
pub(crate) fn py_os_error(err: &std::io::Error, path: Option<&str>) -> String {
    let text = err.to_string();
    let text = match text.rfind(" (os error ") {
        Some(i) => text[..i].to_string(),
        None => text,
    };
    match (err.raw_os_error(), path) {
        (Some(code), Some(p)) => {
            format!("[Errno {code}] {text}: {}", crate::pyfmt::repr_str(p))
        }
        (Some(code), None) => format!("[Errno {code}] {text}"),
        (None, _) => text,
    }
}

/// `PrepareHookException(f"OSError: {e}")`, what `hook.prepare` wraps every `OSError` in.
pub(crate) fn os_error(err: &std::io::Error, path: &std::path::Path) -> PrepareError {
    PrepareError::Prepare(format!(
        "OSError: {}",
        py_os_error(err, Some(&path.to_string_lossy()))
    ))
}
