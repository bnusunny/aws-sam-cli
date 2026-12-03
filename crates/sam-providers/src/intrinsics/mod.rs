//! CLI-side intrinsic resolver: a port of `samcli/lib/intrinsic_resolver`
//! (aws-sam-cli `1c7f80ac1dc0272f399860835c050e47448de17e`).
//!
//! This is what `sam local` uses to simplify a (translated) template before reading
//! functions, APIs and layers out of it. It is deliberately the CLI's resolver, not
//! CloudFormation's: unknown references fall back to their logical id, `Fn::GetAtt ...
//! Arn` fabricates a Lambda ARN, and errors can be ignored per property.
//!
//! # API
//!
//! - [`SymbolTable`] (`IntrinsicsSymbolTable`): `Ref` / `Fn::GetAtt` lookup. Built with
//!   [`SymbolTable::new`]`(template, logical_id_translator)`; the translator holds
//!   parameter values, pseudo-parameter overrides (`AWS::Region`, ...) and per-resource
//!   attribute overrides (`{"Fn": {"Arn": "..."}}`). Pseudo defaults are
//!   [`SymbolTable::default_pseudo_params`]. Custom resolvers:
//!   [`SymbolTable::with_default_type_resolver`], [`SymbolTable::with_common_attribute_resolver`].
//! - [`IntrinsicResolver`]: [`IntrinsicResolver::new`]`(template, symbols)`, then
//!   [`IntrinsicResolver::intrinsic_property_resolver`]`(value, ignore_errors)` for one
//!   value, or [`IntrinsicResolver::resolve_template`]`(ignore_errors)` for the template's
//!   `Resources` and `Outputs`.
//! - [`resolve_template`]: what the providers call (`SamBaseProvider.get_template`):
//!   translator = parameter values, errors ignored per property.
//! - [`IntrinsicError`]: `InvalidIntrinsicException` / `InvalidSymbolException`, with the
//!   upstream message text.
//!
//! Supported: `Ref`, `Fn::GetAtt`, `Fn::Sub`, `Fn::Join`, `Fn::Split`, `Fn::Select`,
//! `Fn::Base64`, `Fn::FindInMap`, `Fn::GetAZs`, `Fn::Transform` (`AWS::Include`),
//! `Fn::If`, `Fn::Equals`, `Fn::And`, `Fn::Or`, `Fn::Not`, `{"Condition": name}` inside
//! `Fn::And`/`Fn::Or`/`Fn::Not`. `Fn::ImportValue` always errors. Upstream has no
//! `Fn::Cidr`, `Fn::Length` or `Fn::ToJsonString` here; maps keyed by them are resolved
//! as plain maps.
//!
//! # Deviations from upstream
//!
//! Places where Python raises a non-`InvalidIntrinsicException` error (`IndexError`,
//! `TypeError`, `AttributeError`, `ValueError`) return an [`IntrinsicError`] instead, so
//! `ignore_errors` and `resolve_attribute` treat them like any other resolution error:
//! too few `Fn::Join`/`Fn::Split`/`Fn::Select` arguments (`list index out of range`), an
//! empty `Fn::Split` delimiter, a non-string `Fn::Sub` variable value, a non-map
//! `Fn::Transform`, `Ref AWS::NotificationArn`, an `AWS::Lambda::Alias` whose
//! `FunctionName` is not a `Ref`. A `null` translator value is "no translation" and a
//! float one behaves like an int (both crash upstream). `AWS_REGION` is read once when
//! the [`SymbolTable`] is built ([`SymbolTable::with_env_region`] overrides it).

use serde_json::{Map, Value};

pub mod pystr;
mod resolver;
mod symbol_table;
pub mod validation;

pub use resolver::{IntrinsicHandler, IntrinsicResolver, TemplateLoader};
pub use symbol_table::{
    AttributeResolverMap, SymbolFn, SymbolResolver, SymbolTable, TypeResolverMap,
};

/// `IntrinsicResolver.REF`.
pub const REF: &str = "Ref";

/// `InvalidIntrinsicException` / `InvalidSymbolException`. `Display` is the message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IntrinsicError {
    /// `InvalidIntrinsicException`.
    #[error("{0}")]
    InvalidIntrinsic(String),
    /// `InvalidSymbolException` (raised by the symbol table).
    #[error("{0}")]
    InvalidSymbol(String),
}

impl IntrinsicError {
    /// The exception message (`e.args[0]`).
    pub fn message(&self) -> &str {
        match self {
            IntrinsicError::InvalidIntrinsic(m) | IntrinsicError::InvalidSymbol(m) => m,
        }
    }
}

/// Resolve a template's `Resources` and `Outputs` the way `SamBaseProvider.get_template`
/// does: the symbol table's `logical_id_translator` is `parameter_values` (parameter
/// values plus pseudo parameters). With `ignore_errors` a property that fails to resolve
/// is kept as written; an error without it is logged and the template returned as is
/// (use [`try_resolve_template`] to see it).
pub fn resolve_template(
    template: &Value,
    parameter_values: &Map<String, Value>,
    ignore_errors: bool,
) -> Value {
    match try_resolve_template(template, parameter_values, ignore_errors) {
        Ok(resolved) => resolved,
        Err(e) => {
            tracing::warn!("Unable to resolve intrinsics in the template: {e}");
            template.clone()
        }
    }
}

/// [`resolve_template`], returning the error instead of the unresolved template.
pub fn try_resolve_template(
    template: &Value,
    parameter_values: &Map<String, Value>,
    ignore_errors: bool,
) -> Result<Value, IntrinsicError> {
    let symbols = SymbolTable::new(template, parameter_values.clone());
    IntrinsicResolver::new(template, symbols).resolve_template(ignore_errors)
}
