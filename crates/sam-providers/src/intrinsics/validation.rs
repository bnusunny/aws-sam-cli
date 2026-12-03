//! Port of `samcli/lib/intrinsic_resolver/invalid_intrinsic_validation.py`.
//!
//! The messages are byte-for-byte the upstream ones, including the Python class names
//! (`<class 'str'>`) that `str.format` prints for the expected primitive type.

use serde_json::Value;

use super::IntrinsicError;

/// The Python primitive a value is checked against (`isinstance(argument, primitive_type)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PyType {
    Bool,
    List,
    Dict,
    Int,
    Str,
}

impl PyType {
    /// `str(primitive_type)` in Python, e.g. `<class 'str'>`.
    pub fn class_repr(self) -> &'static str {
        match self {
            PyType::Bool => "<class 'bool'>",
            PyType::List => "<class 'list'>",
            PyType::Dict => "<class 'dict'>",
            PyType::Int => "<class 'int'>",
            PyType::Str => "<class 'str'>",
        }
    }

    /// `isinstance(value, primitive_type)` for a JSON-loaded value. `Int` is a JSON
    /// integer only (Python floats are not `int`); booleans are never `Int` here, which
    /// is what upstream's explicit bool special case in `verify_intrinsic_type_int` achieves.
    pub fn matches(self, value: &Value) -> bool {
        match self {
            PyType::Bool => value.is_boolean(),
            PyType::List => value.is_array(),
            PyType::Dict => value.is_object(),
            PyType::Int => value.as_i64().is_some() || value.as_u64().is_some(),
            PyType::Str => value.is_string(),
        }
    }
}

fn err(message: &str, default: impl FnOnce() -> String) -> IntrinsicError {
    IntrinsicError::InvalidIntrinsic(if message.is_empty() {
        default()
    } else {
        message.to_string()
    })
}

/// `verify_non_null`.
pub fn verify_non_null(
    argument: Option<&Value>,
    property_type: &str,
    message: &str,
    position_in_list: &str,
) -> Result<(), IntrinsicError> {
    match argument {
        None | Some(Value::Null) => Err(err(message, || {
            format!(
                "The {position_in_list} argument to {property_type} is missing from the intrinsic function"
            )
        })),
        Some(_) => Ok(()),
    }
}

/// `verify_intrinsic_type`: non-null, then `isinstance`.
pub fn verify_intrinsic_type(
    argument: Option<&Value>,
    property_type: &str,
    message: &str,
    position_in_list: &str,
    primitive_type: PyType,
) -> Result<(), IntrinsicError> {
    verify_non_null(argument, property_type, message, position_in_list)?;
    match argument {
        Some(v) if primitive_type.matches(v) => Ok(()),
        _ => Err(err(message, || {
            format!(
                "The {position_in_list} argument to {property_type} must resolve to a {} type",
                primitive_type.class_repr()
            )
        })),
    }
}

macro_rules! typed_verifier {
    ($(#[$doc:meta])* $name:ident, $ty:expr) => {
        $(#[$doc])*
        pub fn $name(
            argument: &Value,
            property_type: &str,
            message: &str,
            position_in_list: &str,
        ) -> Result<(), IntrinsicError> {
            verify_intrinsic_type(Some(argument), property_type, message, position_in_list, $ty)
        }
    };
}

typed_verifier!(
    /// `verify_intrinsic_type_bool`.
    verify_intrinsic_type_bool,
    PyType::Bool
);
typed_verifier!(
    /// `verify_intrinsic_type_list`.
    verify_intrinsic_type_list,
    PyType::List
);
typed_verifier!(
    /// `verify_intrinsic_type_dict`.
    verify_intrinsic_type_dict,
    PyType::Dict
);
typed_verifier!(
    /// `verify_intrinsic_type_int` (booleans rejected, as upstream).
    verify_intrinsic_type_int,
    PyType::Int
);
typed_verifier!(
    /// `verify_intrinsic_type_str`.
    verify_intrinsic_type_str,
    PyType::Str
);

/// `verify_in_bounds`.
pub fn verify_in_bounds(
    objects: &[Value],
    index: i128,
    property_type: &str,
) -> Result<(), IntrinsicError> {
    if index < 0 || index >= objects.len() as i128 {
        return Err(IntrinsicError::InvalidIntrinsic(format!(
            "The index of {property_type} resolved properties must be within the range"
        )));
    }
    Ok(())
}

/// `verify_number_arguments`.
pub fn verify_number_arguments(
    arguments: &[Value],
    property_type: &str,
    num: usize,
) -> Result<(), IntrinsicError> {
    if arguments.len() != num {
        return Err(IntrinsicError::InvalidIntrinsic(format!(
            "The arguments to {property_type} must have {num} arguments instead of {} arguments",
            arguments.len()
        )));
    }
    Ok(())
}

/// `verify_all_list_intrinsic_type`.
pub fn verify_all_list_intrinsic_type(
    arguments: &[Value],
    verification_func: fn(&Value, &str, &str, &str) -> Result<(), IntrinsicError>,
    property_type: &str,
    message: &str,
    position_in_list: &str,
) -> Result<(), IntrinsicError> {
    for argument in arguments {
        verification_func(argument, property_type, message, position_in_list)?;
    }
    Ok(())
}
