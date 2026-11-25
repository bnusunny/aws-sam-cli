//! Translator errors with upstream's exact message text
//! (`samtranslator/model/exceptions.py`). The 321 `error_*` fixtures compare
//! [`InvalidDocument::joined_message`] byte for byte.

/// One cause of an invalid document. `message` is the full upstream `.message`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cause {
    /// What upstream's test harness sorts causes by (`_exception_sort_key`): the
    /// logical ID, else the event ID, else the message. `None` is an event ID of `None`.
    pub sort_key: Option<String>,
    pub message: String,
}

impl Cause {
    /// `InvalidTemplateException(message)`.
    pub fn invalid_template(message: &str) -> Self {
        let message = format!("Structure of the SAM template is invalid. {message}");
        Cause {
            sort_key: Some(message.clone()),
            message,
        }
    }

    /// `InvalidResourceException(logical_id, message)` (and its `...PropertyType` /
    /// `...AttributeType` subclasses, which only pre-format `message`).
    pub fn invalid_resource(logical_id: &str, message: &str) -> Self {
        Cause {
            sort_key: Some(logical_id.to_owned()),
            message: format!("Resource with id [{logical_id}] is invalid. {message}"),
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
        }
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
        }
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

    /// `get_exception_error_message` from upstream `test_translator.py`, which is also
    /// what `sam validate` prints: the top message, then each cause's message sorted by
    /// [`Cause::sort_key`] (stable), joined with spaces.
    pub fn joined_message(&self) -> String {
        let mut sorted: Vec<&Cause> = self.causes.iter().collect();
        sorted.sort_by(|a, b| a.sort_key.cmp(&b.sort_key));
        let mut out = self.message();
        for c in sorted {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joined_message_sorts_and_dedups() {
        let doc = InvalidDocument::new(vec![
            Cause::invalid_resource("B", "Bad."),
            Cause::invalid_resource("A", "Worse."),
            Cause::invalid_resource("B", "Bad."),
        ]);
        assert_eq!(
            doc.joined_message(),
            "Invalid Serverless Application Specification document. Number of errors found: 2. \
             Resource with id [A] is invalid. Worse. Resource with id [B] is invalid. Bad."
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
