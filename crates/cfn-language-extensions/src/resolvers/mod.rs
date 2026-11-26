//! `samcli/lib/cfn_language_extensions/resolvers/`: the intrinsic-function resolver
//! chain (`base.py`) and one resolver per function family.
//!
//! Upstream registers resolver objects on an `IntrinsicResolver` that holds the shared
//! context; here the resolver is a list of [`ResolverKind`]s and every call takes the
//! context explicitly, so processors and resolvers can share it without aliasing.

mod conditions;
mod functions;

pub(crate) use conditions::is_no_value_ref;

use serde_json::{Map, Value};

use crate::error::Result;
use crate::models::{ResolutionMode, TemplateProcessingContext};
use crate::pyval::single_key;
use crate::utils::is_pseudo_parameter;

/// `RESOLVABLE_INTRINSICS`.
pub const RESOLVABLE_INTRINSICS: [&str; 14] = [
    "Fn::Length",
    "Fn::ToJsonString",
    "Fn::FindInMap",
    "Fn::If",
    "Fn::Sub",
    "Fn::Join",
    "Fn::Split",
    "Fn::Select",
    "Fn::Base64",
    "Fn::Equals",
    "Fn::And",
    "Fn::Or",
    "Fn::Not",
    "Ref",
];

/// `UNRESOLVABLE_INTRINSICS`.
pub const UNRESOLVABLE_INTRINSICS: [&str; 5] = [
    "Fn::GetAtt",
    "Fn::ImportValue",
    "Fn::GetAZs",
    "Fn::Cidr",
    "Ref",
];

/// `IntrinsicResolver.DEFAULT_PRESERVE_FUNCTIONS`.
pub const DEFAULT_PRESERVE_FUNCTIONS: [&str; 4] =
    ["Fn::GetAtt", "Fn::ImportValue", "Fn::GetAZs", "Fn::Cidr"];

/// One upstream `IntrinsicFunctionResolver` subclass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolverKind {
    /// `ConditionResolver`: `Fn::Equals`, `Fn::And`, `Fn::Or`, `Fn::Not`, `Condition`.
    Condition,
    /// `FnIfResolver`.
    If,
    /// `FnRefResolver`.
    Ref,
    /// `FnBase64Resolver`.
    Base64,
    /// `FnJoinResolver`.
    Join,
    /// `FnSplitResolver`.
    Split,
    /// `FnSubResolver`.
    Sub,
    /// `FnSelectResolver`.
    Select,
    /// `FnLengthResolver`.
    Length,
    /// `FnFindInMapResolver`.
    FindInMap,
    /// `FnToJsonStringResolver`.
    ToJsonString,
}

impl ResolverKind {
    /// `FUNCTION_NAMES`.
    pub fn function_names(self) -> &'static [&'static str] {
        match self {
            ResolverKind::Condition => &["Fn::Equals", "Fn::And", "Fn::Or", "Fn::Not", "Condition"],
            ResolverKind::If => &["Fn::If"],
            ResolverKind::Ref => &["Ref"],
            ResolverKind::Base64 => &["Fn::Base64"],
            ResolverKind::Join => &["Fn::Join"],
            ResolverKind::Split => &["Fn::Split"],
            ResolverKind::Sub => &["Fn::Sub"],
            ResolverKind::Select => &["Fn::Select"],
            ResolverKind::Length => &["Fn::Length"],
            ResolverKind::FindInMap => &["Fn::FindInMap"],
            ResolverKind::ToJsonString => &["Fn::ToJsonString"],
        }
    }

    /// `can_resolve`: a one-key mapping whose key this resolver handles.
    pub fn can_resolve(self, value: &Value) -> bool {
        single_key(value).is_some_and(|(k, _)| self.function_names().contains(&k))
    }

    /// The registration order of `create_default_intrinsic_resolver`.
    pub const DEFAULT_ORDER: [ResolverKind; 11] = [
        ResolverKind::Condition,
        ResolverKind::If,
        ResolverKind::Ref,
        ResolverKind::Base64,
        ResolverKind::Join,
        ResolverKind::Split,
        ResolverKind::Sub,
        ResolverKind::Select,
        ResolverKind::Length,
        ResolverKind::FindInMap,
        ResolverKind::ToJsonString,
    ];
}

/// `IntrinsicResolver`: dispatches a value to the first registered resolver that can
/// resolve it, preserves cloud-only intrinsics in PARTIAL mode, and recurses into
/// mappings and lists otherwise.
#[derive(Debug, Clone)]
pub struct IntrinsicResolver {
    resolvers: Vec<ResolverKind>,
    preserve_functions: Vec<String>,
}

impl Default for IntrinsicResolver {
    /// `IntrinsicResolver(context)`: no resolvers, the default preserve set.
    fn default() -> Self {
        IntrinsicResolver {
            resolvers: Vec::new(),
            preserve_functions: DEFAULT_PRESERVE_FUNCTIONS
                .iter()
                .map(|s| s.to_string())
                .collect(),
        }
    }
}

impl IntrinsicResolver {
    /// `create_default_intrinsic_resolver`: every resolver, in upstream's order.
    pub fn with_default_resolvers() -> Self {
        let mut r = IntrinsicResolver::default();
        for k in ResolverKind::DEFAULT_ORDER {
            r.register(k);
        }
        r
    }

    /// `register_resolver`.
    pub fn register(&mut self, kind: ResolverKind) -> &mut Self {
        self.resolvers.push(kind);
        self
    }

    pub fn resolvers(&self) -> &[ResolverKind] {
        &self.resolvers
    }

    pub fn preserve_functions(&self) -> &[String] {
        &self.preserve_functions
    }

    /// `set_preserve_functions`.
    pub fn set_preserve_functions<I: IntoIterator<Item = S>, S: Into<String>>(
        &mut self,
        f: I,
    ) -> &mut Self {
        self.preserve_functions.clear();
        for name in f {
            self.add_preserve_function(name);
        }
        self
    }

    /// `add_preserve_function`.
    pub fn add_preserve_function(&mut self, name: impl Into<String>) -> &mut Self {
        let name = name.into();
        if !self.preserve_functions.contains(&name) {
            self.preserve_functions.push(name);
        }
        self
    }

    /// `remove_preserve_function`.
    pub fn remove_preserve_function(&mut self, name: &str) -> &mut Self {
        self.preserve_functions.retain(|n| n != name);
        self
    }

    fn should_preserve(&self, ctx: &TemplateProcessingContext, name: &str, args: &Value) -> bool {
        if ctx.resolution_mode != ResolutionMode::Partial {
            return false;
        }
        if self.preserve_functions.iter().any(|p| p == name) {
            return true;
        }
        name == "Ref" && is_resource_ref(ctx, args)
    }

    /// `resolve_value`.
    pub fn resolve_value(
        &self,
        ctx: &mut TemplateProcessingContext,
        value: &Value,
    ) -> Result<Value> {
        if let Some((name, args)) = single_key(value) {
            if crate::utils::is_intrinsic_key(name) && self.should_preserve(ctx, name, args) {
                let resolved = self.resolve_value(ctx, args)?;
                return Ok(one(name, resolved));
            }
            for kind in &self.resolvers {
                if kind.function_names().contains(&name) {
                    return self.resolve_kind(*kind, ctx, name, args);
                }
            }
        }
        match value {
            Value::Object(m) => {
                let mut out = Map::with_capacity(m.len());
                for (k, v) in m {
                    out.insert(k.clone(), self.resolve_value(ctx, v)?);
                }
                Ok(Value::Object(out))
            }
            Value::Array(a) => Ok(Value::Array(
                a.iter()
                    .map(|v| self.resolve_value(ctx, v))
                    .collect::<Result<_>>()?,
            )),
            other => Ok(other.clone()),
        }
    }

    fn resolve_kind(
        &self,
        kind: ResolverKind,
        ctx: &mut TemplateProcessingContext,
        name: &str,
        args: &Value,
    ) -> Result<Value> {
        match kind {
            ResolverKind::Condition => self.resolve_condition_fn(ctx, name, args),
            ResolverKind::If => self.resolve_if(ctx, args),
            ResolverKind::Ref => self.resolve_ref(ctx, args),
            ResolverKind::Base64 => self.resolve_base64(ctx, args),
            ResolverKind::Join => self.resolve_join(ctx, args),
            ResolverKind::Split => self.resolve_split(ctx, args),
            ResolverKind::Sub => self.resolve_sub(ctx, args),
            ResolverKind::Select => self.resolve_select(ctx, args),
            ResolverKind::Length => self.resolve_length(ctx, args),
            ResolverKind::FindInMap => self.resolve_find_in_map(ctx, args),
            ResolverKind::ToJsonString => self.resolve_to_json_string(ctx, args),
        }
    }
}

/// `_is_resource_ref`: a `Ref` to something that is neither a pseudo parameter nor a
/// template parameter nor a supplied parameter value.
fn is_resource_ref(ctx: &TemplateProcessingContext, target: &Value) -> bool {
    let Value::String(t) = target else {
        return false;
    };
    !(is_pseudo_parameter(t)
        || ctx.has_template_parameter(t)
        || ctx.parameter_values.contains_key(t))
}

/// `{name: value}`.
pub(crate) fn one(name: &str, value: Value) -> Value {
    let mut m = Map::with_capacity(1);
    m.insert(name.to_string(), value);
    Value::Object(m)
}
