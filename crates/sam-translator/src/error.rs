//! Translator errors with upstream's exact message text
//! (`samtranslator/model/exceptions.py`). The 321 `error_*` fixtures compare the
//! message upstream's test harness builds (causes sorted by [`Cause::sort_key`]; see
//! `tests/conformance.rs`) byte for byte.

/// One cause of an invalid document. `message` is the full upstream `.message`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cause {
    /// What upstream's test harness sorts causes by (`_exception_sort_key`): the
    /// logical ID, else the event ID, else the message. `None` is an event ID of `None`.
    pub sort_key: Option<String>,
    pub message: String,
    /// An `InvalidEventException` (re-raised by functions as a resource error).
    event: bool,
}

impl Cause {
    /// `InvalidTemplateException(message)`.
    pub fn invalid_template(message: &str) -> Self {
        let message = format!("Structure of the SAM template is invalid. {message}");
        Cause {
            sort_key: Some(message.clone()),
            message,
            event: false,
        }
    }

    /// `InvalidResourceException(logical_id, message)` (and its `...PropertyType` /
    /// `...AttributeType` subclasses, which only pre-format `message`).
    pub fn invalid_resource(logical_id: &str, message: &str) -> Self {
        Cause {
            sort_key: Some(logical_id.to_owned()),
            message: format!("Resource with id [{logical_id}] is invalid. {message}"),
            event: false,
        }
    }

    /// `InvalidEventException(event_id, message)`.
    pub fn invalid_event(event_id: Option<&str>, message: &str) -> Self {
        Cause {
            sort_key: event_id.map(str::to_owned),
            message: format!(
                "Event with id [{}] is invalid. {message}",
                event_id.unwrap_or("None")
            ),
            event: true,
        }
    }

    /// `InvalidResourcePropertyTypeException` default message: `expected` is the
    /// `ExpectedType` description (`map`, `string`, ...), `None` for a generic message.
    pub fn property_type(logical_id: &str, key_path: &str, expected: Option<&str>) -> Self {
        let msg = match expected {
            Some(t) => format!("Property '{key_path}' should be a {t}."),
            None => format!("Type of property '{key_path}' is invalid."),
        };
        Self::invalid_resource(logical_id, &msg)
    }

    /// `InvalidResourceAttributeTypeException` default message.
    pub fn attribute_type(logical_id: &str, key_path: &str, expected: Option<&str>) -> Self {
        let msg = match expected {
            Some(t) => format!("Attribute '{key_path}' should be a {t}."),
            None => format!("Type of attribute '{key_path}' is invalid."),
        };
        Self::invalid_resource(logical_id, &msg)
    }

    /// `InvalidGlobalsSectionException("Globals", message)`.
    pub fn invalid_globals(message: &str) -> Self {
        Cause {
            sort_key: Some("Globals".into()),
            message: format!("'Globals' section is invalid. {message}"),
            event: false,
        }
    }

    /// Re-raise an event or nested error as `InvalidResourceException(logical_id, e.message)`.
    pub fn into_resource(self, logical_id: &str) -> Self {
        Self::invalid_resource(logical_id, &self.message)
    }

    /// `DuplicateLogicalIdException`.
    pub fn duplicate_logical_id(
        logical_id: &str,
        duplicate_id: &str,
        resource_type: &str,
        conflicting_logical_id: Option<&str>,
    ) -> Self {
        let head = format!(
            "Transforming resource with id [{logical_id}] attempts to create a new resource with id [{duplicate_id}] and type \"{resource_type}\"."
        );
        let message = match conflicting_logical_id {
            Some(c) => format!(
                "{head} Resource with id [{c}] already generates a resource with that id. Please use a different id for one of these resources."
            ),
            None => format!(
                "{head} A resource with that id already exists within this template. Please use a different id for that resource."
            ),
        };
        Cause {
            sort_key: Some(logical_id.to_owned()),
            message,
            event: false,
        }
    }

    /// Whether this is an `InvalidEventException`.
    pub fn is_event(&self) -> bool {
        self.event
    }
}

/// `InvalidDocumentException`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidDocument {
    causes: Vec<Cause>,
}

impl InvalidDocument {
    /// Deduplicates by message like upstream (`{cause.message: cause}`: first position,
    /// last value).
    pub fn new(causes: Vec<Cause>) -> Self {
        let mut out: Vec<Cause> = Vec::new();
        for c in causes {
            match out.iter_mut().find(|x| x.message == c.message) {
                Some(slot) => *slot = c,
                None => out.push(c),
            }
        }
        InvalidDocument { causes: out }
    }

    pub fn causes(&self) -> &[Cause] {
        &self.causes
    }

    pub fn message(&self) -> String {
        format!(
            "Invalid Serverless Application Specification document. Number of errors found: {}.",
            self.causes.len()
        )
    }

    /// Upstream's `reduce(lambda m, e: m + " " + e.message, causes, doc.message)`: the top
    /// message, then each cause's `.message` in raise order, joined with spaces. This is
    /// not byte-for-byte what `sam validate` prints: sam-cli
    /// (`samcli/lib/translate/sam_template_validator.py`) joins `str(e)` and `str(cause)`,
    /// which for these exceptions is the repr of their args (e.g.
    /// `[InvalidResourceException('F', '...')] ('F', '...')`); the `sam validate` port
    /// decides whether to reproduce that.
    pub fn joined_message(&self) -> String {
        let mut out = self.message();
        for c in &self.causes {
            out.push(' ');
            out.push_str(&c.message);
        }
        out
    }
}

impl std::fmt::Display for InvalidDocument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.joined_message())
    }
}

impl std::error::Error for InvalidDocument {}

/// What a translation step can raise. `Cause` is one of upstream's per-resource
/// exceptions (`InvalidResourceException`, `InvalidEventException`,
/// `InvalidTemplateException`, ...), which the translate loop collects; `Document` is an
/// `InvalidDocumentException` raised mid-way (plugins, intrinsics), which aborts the
/// whole transform as it does upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Cause(Cause),
    Document(InvalidDocument),
    /// A feature that a later sam-rs item ports; fails the transform with a clear message.
    NotImplemented(String),
}

pub type TResult<T> = Result<T, Error>;

impl From<Cause> for Error {
    fn from(c: Cause) -> Self {
        Error::Cause(c)
    }
}

impl From<InvalidDocument> for Error {
    fn from(d: InvalidDocument) -> Self {
        Error::Document(d)
    }
}

impl Error {
    /// `except InvalidEventException as e: raise InvalidResourceException(id, e.message)`;
    /// a document error passes through.
    pub fn into_resource(self, logical_id: &str) -> Self {
        match self {
            Error::Cause(c) => Error::Cause(c.into_resource(logical_id)),
            d => d,
        }
    }

    /// `InvalidDocumentException([cause])`.
    pub fn document(cause: Cause) -> Self {
        Error::Document(InvalidDocument::new(vec![cause]))
    }
}

/// `Err(InvalidResourceException(logical_id, message))`.
pub fn resource_err<T>(logical_id: &str, message: impl AsRef<str>) -> TResult<T> {
    Err(Cause::invalid_resource(logical_id, message.as_ref()).into())
}

/// `Err(InvalidEventException(event_id, message))`.
pub fn event_err<T>(event_id: &str, message: impl AsRef<str>) -> TResult<T> {
    Err(Cause::invalid_event(Some(event_id), message.as_ref()).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joined_message_keeps_raise_order_and_dedups() {
        let doc = InvalidDocument::new(vec![
            Cause::invalid_resource("B", "Bad."),
            Cause::invalid_resource("A", "Worse."),
            Cause::invalid_resource("B", "Bad."),
        ]);
        assert_eq!(
            doc.joined_message(),
            "Invalid Serverless Application Specification document. Number of errors found: 2. \
             Resource with id [B] is invalid. Bad. Resource with id [A] is invalid. Worse."
        );
        assert_eq!(
            Cause::invalid_template("Resources is empty").message,
            "Structure of the SAM template is invalid. Resources is empty"
        );
        assert_eq!(
            Cause::invalid_event(Some("E"), "x").message,
            "Event with id [E] is invalid. x"
        );
    }
}
