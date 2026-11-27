//! The data types of the prepare hook (`hooks/prepare/types.py`).
//!
//! Upstream's `TFModule` tree links children to parents by object reference; here modules
//! live in a [`ModuleArena`] and refer to each other by index.

use indexmap::IndexMap;
use serde_json::Value;

use crate::pyfmt::{repr_str, repr_value};

/// `Expression = Union[ConstantValue, References]`.
#[derive(Debug, Clone, PartialEq)]
pub enum Expression {
    /// `ConstantValue(value)`.
    Constant(Value),
    /// `References(value)`.
    References(Vec<String>),
}

/// `Union[ConstantValue, ResolvedReference]`: what attribute resolution produces.
#[derive(Debug, Clone, PartialEq)]
pub enum Resolved {
    /// `ConstantValue(value)`.
    Constant(Value),
    /// `ResolvedReference(value, module_address)`; the root module address is `None`.
    Reference {
        value: String,
        module_address: Option<String>,
    },
}

impl Resolved {
    /// The dataclass `repr()` (used in linking exception messages).
    pub(crate) fn repr(&self) -> String {
        match self {
            Resolved::Constant(v) => format!("ConstantValue(value={})", repr_value(v)),
            Resolved::Reference {
                value,
                module_address,
            } => format!(
                "ResolvedReference(value={}, module_address={})",
                repr_str(value),
                module_address.as_deref().map_or("None".into(), repr_str)
            ),
        }
    }
}

/// Python `str(list)` of resolved values.
pub(crate) fn repr_resolved_list(items: &[Resolved]) -> String {
    let parts: Vec<String> = items.iter().map(Resolved::repr).collect();
    format!("[{}]", parts.join(", "))
}

/// `TFResource`.
#[derive(Debug, Clone, PartialEq)]
pub struct TfResource {
    pub address: String,
    pub resource_type: String,
    /// Index of the module this resource is defined in.
    pub module: usize,
    pub attributes: IndexMap<String, Expression>,
    /// `module.full_address` (copied here so `full_address` needs no arena).
    pub module_full_address: Option<String>,
}

impl TfResource {
    /// `TFResource.full_address`.
    pub fn full_address(&self) -> String {
        match &self.module_full_address {
            Some(m) if !m.is_empty() => format!("{m}.{}", self.address),
            _ => self.address.clone(),
        }
    }
}

/// `TFModule`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TfModule {
    /// Full path to the module, including parent modules (`None` for the root module).
    pub full_address: Option<String>,
    pub parent_module: Option<usize>,
    pub variables: IndexMap<String, Expression>,
    pub resources: IndexMap<String, TfResource>,
    pub child_modules: IndexMap<String, usize>,
    pub outputs: IndexMap<String, Expression>,
}

impl TfModule {
    /// `TFModule.module_name`.
    pub fn module_name(&self) -> String {
        match &self.full_address {
            Some(a) if !a.is_empty() => a.clone(),
            _ => "root module".into(),
        }
    }
}

/// All the modules of a configuration; index 0 is the root once built.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModuleArena {
    pub modules: Vec<TfModule>,
}

impl ModuleArena {
    pub fn get(&self, idx: usize) -> &TfModule {
        &self.modules[idx]
    }
}

/// `SamMetadataResource`.
#[derive(Debug, Clone, PartialEq)]
pub struct SamMetadataResource {
    pub current_module_address: Option<String>,
    /// The planned-values resource object.
    pub resource: Value,
    pub config_resource: TfResource,
}
