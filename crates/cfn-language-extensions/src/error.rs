//! `samcli/lib/cfn_language_extensions/exceptions.py`.

/// Every failure the library raises. `Display` is upstream's `str(e)`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// `InvalidTemplateException(message)`. Upstream never sets `cause`, so `str(e)` is
    /// the message.
    #[error("{0}")]
    InvalidTemplate(String),
    /// `UnresolvableReferenceError(reference_type, reference_target)` (FULL mode only).
    #[error("Cannot resolve {reference_type} to '{reference_target}'")]
    UnresolvableReference {
        reference_type: String,
        reference_target: String,
    },
    /// A Python built-in exception upstream lets escape on malformed input (`TypeError:
    /// unhashable type: 'dict'`, `AttributeError: ...`). `class` is the Python class name.
    #[error("{message}")]
    Internal {
        class: &'static str,
        message: String,
    },
}

impl Error {
    pub fn invalid(message: impl Into<String>) -> Self {
        Error::InvalidTemplate(message.into())
    }

    pub fn unresolvable(reference_type: &str, reference_target: &str) -> Self {
        Error::UnresolvableReference {
            reference_type: reference_type.into(),
            reference_target: reference_target.into(),
        }
    }

    /// `TypeError: unhashable type: '<type>'`.
    pub fn unhashable(type_name: &str) -> Self {
        Error::Internal {
            class: "TypeError",
            message: format!("unhashable type: '{type_name}'"),
        }
    }

    /// `AttributeError: '<type>' object has no attribute '<attr>'`.
    pub fn no_attribute(type_name: &str, attr: &str) -> Self {
        Error::Internal {
            class: "AttributeError",
            message: format!("'{type_name}' object has no attribute '{attr}'"),
        }
    }

    /// The Python exception class name upstream raises for this error.
    pub fn class_name(&self) -> &'static str {
        match self {
            Error::InvalidTemplate(_) => "InvalidTemplateException",
            Error::UnresolvableReference { .. } => "UnresolvableReferenceError",
            Error::Internal { class, .. } => class,
        }
    }

    pub fn is_invalid_template(&self) -> bool {
        matches!(self, Error::InvalidTemplate(_))
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// `PublicFacingErrorMessages`.
pub mod messages {
    pub const INTERNAL_FAILURE: &str = "Internal Failure";
    pub const INVALID_INPUT: &str = "Invalid input passed to the AWS::LanguageExtensions Transform";
    pub const UNRESOLVED_CONDITIONS: &str = "Unable to resolve Conditions section";
    pub const ERROR_PARSING_TEMPLATE: &str = "Error parsing the template";

    pub fn not_supported_for_policies(logical_id: &str) -> String {
        format!("{logical_id} is not supported for DeletionPolicy or UpdateReplacePolicy")
    }

    pub fn unresolved_policy(attr_name: &str, logical_id: &str) -> String {
        format!("Unsupported expression for {attr_name} in resource {logical_id}")
    }

    pub fn resolution_error(logical_id: &str) -> String {
        format!("Error resolving resource {logical_id} in template")
    }

    pub fn resolve_type_mismatch(fn_type: &str) -> String {
        format!("{fn_type} resolve value type mismatch")
    }

    pub fn invalid_policy_string(attr_name: &str) -> String {
        format!("Every {attr_name} member must be a string")
    }

    pub fn layout_incorrect(fn_name: &str) -> String {
        format!("{fn_name} layout is incorrect")
    }
}
