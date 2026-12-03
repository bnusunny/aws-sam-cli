//! Port of `samcli/lib/intrinsic_resolver/intrinsic_property_resolver.py` (`IntrinsicResolver`).

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, LazyLock};

use base64::Engine as _;
use regex::Regex;
use serde_json::{Map, Value};

use super::pystr::{py_repr_str, py_str, truthy};
use super::symbol_table::SymbolTable;
use super::validation::{
    verify_all_list_intrinsic_type, verify_in_bounds, verify_intrinsic_type_bool,
    verify_intrinsic_type_dict, verify_intrinsic_type_int, verify_intrinsic_type_list,
    verify_intrinsic_type_str, verify_non_null, verify_number_arguments,
};
use super::{IntrinsicError, REF};

/// An intrinsic handler: `(resolver, intrinsic_value, ignore_errors) -> resolved`.
pub type IntrinsicHandler =
    Arc<dyn Fn(&IntrinsicResolver, &Value, bool) -> Result<Value, IntrinsicError> + Send + Sync>;

/// Loads the template an `Fn::Transform` `AWS::Include` points at (`get_template_data`).
pub type TemplateLoader = Arc<dyn Fn(&str) -> Result<Value, IntrinsicError> + Send + Sync>;

const PSEUDO_REGEX: &str = r"AWS::.*?";
const ATTRIBUTE_REGEX: &str = r"[a-zA-Z0-9]*?\.?[a-zA-Z0-9]*?";

/// `_REGEX_SUB_FUNCTION`: `\$\{(AWS::.*?||[a-zA-Z0-9]*?\.?[a-zA-Z0-9]*?)\}` (the empty
/// middle alternative is upstream's).
static REGEX_SUB_FUNCTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"\$\{{({PSEUDO_REGEX}||{ATTRIBUTE_REGEX})\}}"))
        .expect("valid Fn::Sub regex")
});

/// Resolves CloudFormation intrinsics in a template the way `sam local` does.
pub struct IntrinsicResolver {
    template: Map<String, Value>,
    resources: Map<String, Value>,
    mapping: Map<String, Value>,
    parameters: Map<String, Value>,
    conditions: Map<String, Value>,
    outputs: Map<String, Value>,
    symbol_resolver: SymbolTable,
    /// `intrinsic_key_function_map` (dispatch on the first key of a map).
    pub intrinsic_key_function_map: HashMap<String, IntrinsicHandler>,
    /// `conditional_key_function_map`.
    pub conditional_key_function_map: HashMap<String, IntrinsicHandler>,
    template_loader: TemplateLoader,
}

impl fmt::Debug for IntrinsicResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IntrinsicResolver")
            .field("template", &self.template)
            .field("symbol_resolver", &self.symbol_resolver)
            .finish_non_exhaustive()
    }
}

fn section(template: &Map<String, Value>, name: &str) -> Map<String, Value> {
    template
        .get(name)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// `arguments[i]`; Python raises `IndexError` here.
fn nth(arguments: &[Value], i: usize) -> Result<&Value, IntrinsicError> {
    arguments
        .get(i)
        .ok_or_else(|| IntrinsicError::InvalidIntrinsic("list index out of range".into()))
}

fn as_list(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or(&[])
}

/// Python `int(str)` for base-10 text: surrounding whitespace, a sign, `_` between digits.
fn py_int(s: &str) -> Option<i128> {
    let t = s.trim();
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || !digits.chars().all(|c| c.is_ascii_digit() || c == '_')
    {
        return None;
    }
    let n: i128 = digits.replace('_', "").parse().ok()?;
    Some(if neg { -n } else { n })
}

/// Default `get_template_data`: read the file and parse it as JSON, then YAML.
fn default_template_loader(path: &str) -> Result<Value, IntrinsicError> {
    if !std::path::Path::new(path).exists() {
        return Err(IntrinsicError::InvalidIntrinsic(format!(
            "Template file not found at {path}"
        )));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| IntrinsicError::InvalidIntrinsic(format!("Failed to parse template: {e}")))?;
    sam_template::yaml::load_template(&text, sam_template::yaml::LoadMode::Cli)
        .map_err(|e| IntrinsicError::InvalidIntrinsic(format!("Failed to parse template: {e}")))
}

macro_rules! handler {
    ($method:ident) => {
        Arc::new(|r: &IntrinsicResolver, v: &Value, ignore: bool| r.$method(v, ignore))
            as IntrinsicHandler
    };
}

impl IntrinsicResolver {
    pub const AWS_INCLUDE: &'static str = "AWS::Include";
    pub const SUPPORTED_MACRO_TRANSFORMATIONS: [&'static str; 1] = [Self::AWS_INCLUDE];

    pub const FN_JOIN: &'static str = "Fn::Join";
    pub const FN_SPLIT: &'static str = "Fn::Split";
    pub const FN_SUB: &'static str = "Fn::Sub";
    pub const FN_SELECT: &'static str = "Fn::Select";
    pub const FN_BASE64: &'static str = "Fn::Base64";
    pub const FN_FIND_IN_MAP: &'static str = "Fn::FindInMap";
    pub const FN_TRANSFORM: &'static str = "Fn::Transform";
    pub const FN_GET_AZS: &'static str = "Fn::GetAZs";
    pub const REF: &'static str = REF;
    pub const FN_GET_ATT: &'static str = "Fn::GetAtt";
    pub const FN_IMPORT_VALUE: &'static str = "Fn::ImportValue";
    pub const SUPPORTED_INTRINSIC_FUNCTIONS: [&'static str; 11] = [
        Self::FN_JOIN,
        Self::FN_SPLIT,
        Self::FN_SUB,
        Self::FN_SELECT,
        Self::FN_BASE64,
        Self::FN_FIND_IN_MAP,
        Self::FN_TRANSFORM,
        Self::FN_GET_AZS,
        Self::REF,
        Self::FN_GET_ATT,
        Self::FN_IMPORT_VALUE,
    ];

    pub const FN_AND: &'static str = "Fn::And";
    pub const FN_OR: &'static str = "Fn::Or";
    pub const FN_IF: &'static str = "Fn::If";
    pub const FN_EQUALS: &'static str = "Fn::Equals";
    pub const FN_NOT: &'static str = "Fn::Not";
    pub const CONDITIONAL_FUNCTIONS: [&'static str; 5] = [
        Self::FN_AND,
        Self::FN_OR,
        Self::FN_IF,
        Self::FN_EQUALS,
        Self::FN_NOT,
    ];

    /// `IntrinsicResolver(template, symbol_resolver)`. The template is copied; a
    /// non-object template is treated as `{}`.
    pub fn new(template: &Value, symbol_resolver: SymbolTable) -> Self {
        let template = template.as_object().cloned().unwrap_or_default();
        IntrinsicResolver {
            resources: section(&template, "Resources"),
            mapping: section(&template, "Mappings"),
            parameters: section(&template, "Parameters"),
            conditions: section(&template, "Conditions"),
            outputs: section(&template, "Outputs"),
            template,
            symbol_resolver,
            intrinsic_key_function_map: Self::default_intrinsic_function_map(),
            conditional_key_function_map: Self::default_conditional_key_map(),
            template_loader: Arc::new(default_template_loader),
        }
    }

    /// The symbol table this resolver looks `Ref`/`Fn::GetAtt` up in.
    pub fn symbol_resolver(&self) -> &SymbolTable {
        &self.symbol_resolver
    }

    /// The template's `Parameters` section.
    pub fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    /// `default_intrinsic_function_map`.
    pub fn default_intrinsic_function_map() -> HashMap<String, IntrinsicHandler> {
        HashMap::from([
            (Self::FN_JOIN.to_string(), handler!(handle_fn_join)),
            (Self::FN_SPLIT.to_string(), handler!(handle_fn_split)),
            (Self::FN_SUB.to_string(), handler!(handle_fn_sub)),
            (Self::FN_SELECT.to_string(), handler!(handle_fn_select)),
            (Self::FN_BASE64.to_string(), handler!(handle_fn_base64)),
            (
                Self::FN_FIND_IN_MAP.to_string(),
                handler!(handle_find_in_map),
            ),
            (
                Self::FN_TRANSFORM.to_string(),
                handler!(handle_fn_transform),
            ),
            (Self::FN_GET_AZS.to_string(), handler!(handle_fn_get_azs)),
            (Self::REF.to_string(), handler!(handle_fn_ref)),
            (Self::FN_GET_ATT.to_string(), handler!(handle_fn_getatt)),
            (
                Self::FN_IMPORT_VALUE.to_string(),
                handler!(handle_fn_import_value),
            ),
        ])
    }

    /// `default_conditional_key_map`.
    pub fn default_conditional_key_map() -> HashMap<String, IntrinsicHandler> {
        HashMap::from([
            (Self::FN_AND.to_string(), handler!(handle_fn_and)),
            (Self::FN_OR.to_string(), handler!(handle_fn_or)),
            (Self::FN_IF.to_string(), handler!(handle_fn_if)),
            (Self::FN_EQUALS.to_string(), handler!(handle_fn_equals)),
            (Self::FN_NOT.to_string(), handler!(handle_fn_not)),
        ])
    }

    /// `set_intrinsic_key_function_map`.
    pub fn set_intrinsic_key_function_map(
        &mut self,
        function_map: HashMap<String, IntrinsicHandler>,
    ) {
        self.intrinsic_key_function_map = function_map;
    }

    /// `set_conditional_function_map`.
    pub fn set_conditional_function_map(
        &mut self,
        function_map: HashMap<String, IntrinsicHandler>,
    ) {
        self.conditional_key_function_map = function_map;
    }

    /// Replace how `Fn::Transform` / `AWS::Include` loads its `Location` (upstream
    /// `get_template_data`, which reads the path as JSON or YAML).
    pub fn set_template_loader(&mut self, loader: TemplateLoader) {
        self.template_loader = loader;
    }

    /// `intrinsic_property_resolver(intrinsic, ignore_errors)` with
    /// `parent_function="template"`.
    pub fn intrinsic_property_resolver(
        &self,
        intrinsic: &Value,
        ignore_errors: bool,
    ) -> Result<Value, IntrinsicError> {
        self.intrinsic_property_resolver_in(intrinsic, ignore_errors, "template")
    }

    /// `intrinsic_property_resolver(intrinsic, ignore_errors, parent_function)`.
    ///
    /// Lists resolve element-wise; a map whose first key is a known function is
    /// dispatched to it; other maps resolve every value, and with `ignore_errors` a
    /// failing entry is kept as it was.
    pub fn intrinsic_property_resolver_in(
        &self,
        intrinsic: &Value,
        ignore_errors: bool,
        parent_function: &str,
    ) -> Result<Value, IntrinsicError> {
        let map = match intrinsic {
            Value::Null => {
                return Err(IntrinsicError::InvalidIntrinsic(format!(
                    "Missing Intrinsic property in {parent_function}"
                )))
            }
            Value::Array(items) => {
                return items
                    .iter()
                    .map(|item| self.intrinsic_property_resolver(item, ignore_errors))
                    .collect::<Result<Vec<_>, _>>()
                    .map(Value::Array)
            }
            Value::Object(map) if !map.is_empty() => map,
            other => return Ok(other.clone()),
        };

        let (key, value) = map.iter().next().expect("non-empty map");
        if let Some(handler) = self.intrinsic_key_function_map.get(key) {
            return handler(self, value, ignore_errors);
        }
        if let Some(handler) = self.conditional_key_function_map.get(key) {
            return handler(self, value, ignore_errors);
        }

        let mut sanitized = Map::new();
        for (key, val) in map {
            match self.intrinsic_property_resolver_in(val, ignore_errors, parent_function) {
                Ok(v) => {
                    sanitized.insert(key.clone(), v);
                }
                Err(e) => {
                    if ignore_errors {
                        tracing::debug!(
                            "Unable to resolve property {}: {}. Leaving as is.",
                            key,
                            val
                        );
                        sanitized.insert(key.clone(), val.clone());
                    } else {
                        return Err(e);
                    }
                }
            }
        }
        Ok(Value::Object(sanitized))
    }

    /// `resolve_template(ignore_errors)`: a copy of the template with `Resources` and
    /// `Outputs` resolved (other sections are left as they are).
    pub fn resolve_template(&self, ignore_errors: bool) -> Result<Value, IntrinsicError> {
        let mut processed = self.template.clone();
        if !self.resources.is_empty() {
            let resolved = self.resolve_attribute(&self.resources, ignore_errors)?;
            processed.insert("Resources".into(), Value::Object(resolved));
        }
        if !self.outputs.is_empty() {
            let resolved = self.resolve_attribute(&self.outputs, ignore_errors)?;
            processed.insert("Outputs".into(), Value::Object(resolved));
        }
        Ok(Value::Object(processed))
    }

    /// `resolve_attribute(cloud_formation_property, ignore_errors)`: resolve each entry of
    /// a top-level section. A key the translator maps to a string is renamed. With
    /// `ignore_errors` an entry that fails keeps its original key and value; otherwise the
    /// error becomes `Exception with property of {key}.{Type}: ('{message}',)`.
    pub fn resolve_attribute(
        &self,
        cloud_formation_property: &Map<String, Value>,
        ignore_errors: bool,
    ) -> Result<Map<String, Value>, IntrinsicError> {
        let mut processed = Map::new();
        for (key, val) in cloud_formation_property {
            let processed_key = match self.symbol_resolver.get_translation(key, REF) {
                Some(Value::String(s)) => s,
                _ => key.clone(),
            };
            match self.intrinsic_property_resolver_in(val, ignore_errors, &processed_key) {
                Ok(v) => {
                    processed.insert(processed_key, v);
                }
                Err(e) => {
                    let resource_type = val
                        .as_object()
                        .and_then(|m| m.get("Type"))
                        .map(py_str)
                        .unwrap_or_default();
                    if ignore_errors {
                        tracing::error!(
                            "Unable to process properties of {}.{}",
                            key,
                            resource_type
                        );
                        processed.insert(key.clone(), val.clone());
                    } else {
                        return Err(IntrinsicError::InvalidIntrinsic(format!(
                            "Exception with property of {key}.{resource_type}: ({},)",
                            py_repr_str(e.message())
                        )));
                    }
                }
            }
        }
        Ok(processed)
    }

    /// `{ "Fn::Join" : [ "delimiter", [ values ] ] }`.
    pub fn handle_fn_join(
        &self,
        intrinsic_value: &Value,
        ignore_errors: bool,
    ) -> Result<Value, IntrinsicError> {
        let f = Self::FN_JOIN;
        let arguments = self.intrinsic_property_resolver_in(intrinsic_value, ignore_errors, f)?;
        verify_intrinsic_type_list(&arguments, f, "", "")?;
        let arguments = as_list(&arguments);

        let delimiter = nth(arguments, 0)?;
        verify_intrinsic_type_str(delimiter, f, "", "first")?;

        let value_list =
            self.intrinsic_property_resolver_in(nth(arguments, 1)?, ignore_errors, f)?;
        verify_intrinsic_type_list(
            &value_list,
            f,
            &format!("The list of values in {f} after the delimiter must be a list"),
            "",
        )?;

        let sanitized = as_list(&value_list)
            .iter()
            .map(|item| self.intrinsic_property_resolver_in(item, ignore_errors, f))
            .collect::<Result<Vec<_>, _>>()?;
        verify_all_list_intrinsic_type(&sanitized, verify_intrinsic_type_str, f, "", "")?;

        let parts: Vec<&str> = sanitized.iter().filter_map(Value::as_str).collect();
        Ok(Value::String(
            parts.join(delimiter.as_str().unwrap_or_default()),
        ))
    }

    /// `{ "Fn::Split" : [ "delimiter", "source string" ] }`.
    ///
    /// An empty delimiter is an error (Python's `str.split("")` raises `ValueError`).
    pub fn handle_fn_split(
        &self,
        intrinsic_value: &Value,
        ignore_errors: bool,
    ) -> Result<Value, IntrinsicError> {
        let f = Self::FN_SPLIT;
        let arguments = self.intrinsic_property_resolver_in(intrinsic_value, ignore_errors, f)?;
        verify_intrinsic_type_list(&arguments, f, "", "")?;
        let arguments = as_list(&arguments);

        let delimiter = nth(arguments, 0)?;
        verify_intrinsic_type_str(delimiter, f, "", "first")?;

        let source_string =
            self.intrinsic_property_resolver_in(nth(arguments, 1)?, ignore_errors, f)?;
        verify_intrinsic_type_str(&source_string, f, "", "second")?;

        let delimiter = delimiter.as_str().unwrap_or_default();
        if delimiter.is_empty() {
            return Err(IntrinsicError::InvalidIntrinsic("empty separator".into()));
        }
        Ok(Value::Array(
            source_string
                .as_str()
                .unwrap_or_default()
                .split(delimiter)
                .map(|s| Value::String(s.to_string()))
                .collect(),
        ))
    }

    /// `{ "Fn::Base64" : valueToEncode }` (UTF-8, standard alphabet, padded).
    pub fn handle_fn_base64(
        &self,
        intrinsic_value: &Value,
        ignore_errors: bool,
    ) -> Result<Value, IntrinsicError> {
        let f = Self::FN_BASE64;
        let data = self.intrinsic_property_resolver_in(intrinsic_value, ignore_errors, f)?;
        verify_intrinsic_type_str(&data, f, "", "")?;
        Ok(Value::String(
            base64::engine::general_purpose::STANDARD.encode(data.as_str().unwrap_or_default()),
        ))
    }

    /// `{ "Fn::Select" : [ index, listOfObjects ] }` (the index may be a numeric string).
    pub fn handle_fn_select(
        &self,
        intrinsic_value: &Value,
        ignore_errors: bool,
    ) -> Result<Value, IntrinsicError> {
        let f = Self::FN_SELECT;
        let arguments = self.intrinsic_property_resolver_in(intrinsic_value, ignore_errors, f)?;
        verify_intrinsic_type_list(&arguments, f, "", "")?;
        let arguments = as_list(&arguments);

        let mut index =
            self.intrinsic_property_resolver_in(nth(arguments, 0)?, ignore_errors, f)?;
        if let Some(n) = index.as_str().and_then(py_int) {
            if let Ok(n) = i64::try_from(n) {
                index = Value::from(n);
            }
        }
        verify_intrinsic_type_int(&index, f, "", "")?;
        let index = index
            .as_i64()
            .map(i128::from)
            .or_else(|| index.as_u64().map(i128::from))
            .unwrap_or(i128::MAX);

        let list_of_objects =
            self.intrinsic_property_resolver_in(nth(arguments, 1)?, ignore_errors, f)?;
        verify_intrinsic_type_list(&list_of_objects, f, "", "")?;

        let sanitized = as_list(&list_of_objects)
            .iter()
            .map(|item| self.intrinsic_property_resolver_in(item, ignore_errors, f))
            .collect::<Result<Vec<_>, _>>()?;
        verify_in_bounds(&sanitized, index, f)?;
        Ok(sanitized[index as usize].clone())
    }

    /// `{ "Fn::FindInMap" : [ "MapName", "TopLevelKey", "SecondLevelKey"] }`.
    pub fn handle_find_in_map(
        &self,
        intrinsic_value: &Value,
        ignore_errors: bool,
    ) -> Result<Value, IntrinsicError> {
        let f = Self::FN_FIND_IN_MAP;
        let arguments = self.intrinsic_property_resolver_in(intrinsic_value, ignore_errors, f)?;
        verify_intrinsic_type_list(&arguments, f, "", "")?;
        let arguments = as_list(&arguments);
        verify_number_arguments(arguments, f, 3)?;

        let map_name = self.intrinsic_property_resolver_in(&arguments[0], ignore_errors, f)?;
        let top_level_key = self.intrinsic_property_resolver_in(&arguments[1], ignore_errors, f)?;
        let second_level_key =
            self.intrinsic_property_resolver_in(&arguments[2], ignore_errors, f)?;

        verify_intrinsic_type_str(&map_name, f, "", "first")?;
        verify_intrinsic_type_str(&top_level_key, f, "", "second")?;
        verify_intrinsic_type_str(&second_level_key, f, "", "third")?;
        let (map_name, top_level_key, second_level_key) = (
            map_name.as_str().unwrap_or_default(),
            top_level_key.as_str().unwrap_or_default(),
            second_level_key.as_str().unwrap_or_default(),
        );

        let map_value = self.mapping.get(map_name).cloned().unwrap_or(Value::Null);
        verify_intrinsic_type_dict(
            &map_value,
            f,
            &format!("The MapName is missing in the Mappings dictionary in Fn::FindInMap  for {map_name}"),
            "first",
        )?;

        let top_level_value = map_value.get(top_level_key).cloned().unwrap_or(Value::Null);
        verify_intrinsic_type_dict(
            &top_level_value,
            f,
            &format!("The TopLevelKey is missing in the Mappings dictionary in Fn::FindInMap for {top_level_key}"),
            "",
        )?;

        let second_level_value = top_level_value.get(second_level_key);
        verify_non_null(
            second_level_value,
            f,
            &format!(
                "The SecondLevelKey is missing in the Mappings dictionary in Fn::FindInMap  for {second_level_key}"
            ),
            "",
        )?;
        Ok(second_level_value.cloned().unwrap_or(Value::Null))
    }

    /// `{ "Fn::GetAZs" : "" | "region" | {"Ref": "AWS::Region"} }`.
    pub fn handle_fn_get_azs(
        &self,
        intrinsic_value: &Value,
        ignore_errors: bool,
    ) -> Result<Value, IntrinsicError> {
        let f = Self::FN_GET_AZS;
        let value = self.intrinsic_property_resolver_in(intrinsic_value, ignore_errors, f)?;
        verify_intrinsic_type_str(&value, f, "", "")?;
        let mut region = value.as_str().unwrap_or_default().to_string();
        if region.is_empty() {
            region = self.symbol_resolver.handle_pseudo_region();
        }
        match SymbolTable::get_availability_zone(&region) {
            Some(azs) => Ok(Value::Array(
                azs.iter().map(|az| Value::String(az.to_string())).collect(),
            )),
            None => Err(IntrinsicError::InvalidIntrinsic(format!(
                "Invalid region string passed in to {f}"
            ))),
        }
    }

    /// `{ "Fn::Transform" : { "Name" : "AWS::Include", "Parameters" : { "Location": ... } } }`:
    /// the included template's content.
    pub fn handle_fn_transform(
        &self,
        intrinsic_value: &Value,
        ignore_errors: bool,
    ) -> Result<Value, IntrinsicError> {
        let f = Self::FN_TRANSFORM;
        let body = intrinsic_value.as_object().ok_or_else(|| {
            IntrinsicError::InvalidIntrinsic(format!("The arguments to {f} must be a dictionary"))
        })?;
        let macro_name = body.get("Name").cloned().unwrap_or(Value::Null);
        let name = self.intrinsic_property_resolver_in(&macro_name, ignore_errors, f)?;
        if !name
            .as_str()
            .is_some_and(|n| Self::SUPPORTED_MACRO_TRANSFORMATIONS.contains(&n))
        {
            return Err(IntrinsicError::InvalidIntrinsic(format!(
                "The type {} is not currently supported in {f}",
                py_str(&name)
            )));
        }

        let parameters = body.get("Parameters").cloned().unwrap_or(Value::Null);
        verify_intrinsic_type_dict(
            &parameters,
            f,
            " Fn::Transform requires parameters section",
            "",
        )?;

        let location = parameters.get("Location").cloned().unwrap_or(Value::Null);
        let location = self.intrinsic_property_resolver(&location, ignore_errors)?;
        let location = location.as_str().ok_or_else(|| {
            IntrinsicError::InvalidIntrinsic(format!(
                "The Location of {f} must resolve to a string: {}",
                py_str(&location)
            ))
        })?;
        (self.template_loader)(location)
    }

    /// `{ "Fn::ImportValue" : ... }`: always unsupported (needs other stacks).
    pub fn handle_fn_import_value(
        &self,
        _intrinsic_value: &Value,
        _ignore_errors: bool,
    ) -> Result<Value, IntrinsicError> {
        Err(IntrinsicError::InvalidIntrinsic(
            "Fn::ImportValue is currently not supported by IntrinsicResolver".into(),
        ))
    }

    /// `{ "Fn::GetAtt" : [ "logicalNameOfResource", "attributeName" ] }`.
    pub fn handle_fn_getatt(
        &self,
        intrinsic_value: &Value,
        ignore_errors: bool,
    ) -> Result<Value, IntrinsicError> {
        let f = Self::FN_GET_ATT;
        let arguments = self.intrinsic_property_resolver_in(intrinsic_value, ignore_errors, f)?;
        verify_intrinsic_type_list(&arguments, f, "", "")?;
        let arguments = as_list(&arguments);
        verify_number_arguments(arguments, f, 2)?;

        let logical_id = self.intrinsic_property_resolver_in(&arguments[0], ignore_errors, f)?;
        let resource_type = self.intrinsic_property_resolver_in(&arguments[1], ignore_errors, f)?;
        verify_intrinsic_type_str(&logical_id, f, "", "")?;
        verify_intrinsic_type_str(&resource_type, f, "", "")?;

        self.symbol_resolver.resolve_symbols(
            logical_id.as_str().unwrap_or_default(),
            resource_type.as_str().unwrap_or_default(),
            false,
        )
    }

    /// `{"Ref": "Logical ID"}`.
    pub fn handle_fn_ref(
        &self,
        intrinsic_value: &Value,
        ignore_errors: bool,
    ) -> Result<Value, IntrinsicError> {
        let arguments = self.intrinsic_property_resolver_in(intrinsic_value, ignore_errors, REF)?;
        verify_intrinsic_type_str(&arguments, REF, "", "")?;
        self.symbol_resolver
            .resolve_symbols(arguments.as_str().unwrap_or_default(), REF, false)
    }

    /// `{ "Fn::Sub" : [ String, { Var: Value } ] }` or `{ "Fn::Sub" : String }`.
    ///
    /// Each `${X}` / `${X.Attr}` / `${AWS::...}` is looked up (after mapping it through
    /// the variables) as a symbol with `ignore_errors=True`, so unknown ones become
    /// `$X.Attr`. Upstream crashes on a non-string variable value; this port errors.
    pub fn handle_fn_sub(
        &self,
        intrinsic_value: &Value,
        ignore_errors: bool,
    ) -> Result<Value, IntrinsicError> {
        let f = Self::FN_SUB;
        let intrinsic_value = match intrinsic_value {
            Value::String(s) => {
                Value::Array(vec![Value::String(s.clone()), Value::Object(Map::new())])
            }
            other => other.clone(),
        };
        verify_intrinsic_type_list(
            &intrinsic_value,
            f,
            "The arguments to a Fn::Sub must be a list or a string",
            "",
        )?;
        let arguments = as_list(&intrinsic_value);
        verify_number_arguments(arguments, f, 2)?;

        let sub_str = self.intrinsic_property_resolver_in(&arguments[0], ignore_errors, f)?;
        verify_intrinsic_type_str(&sub_str, f, "", "first")?;
        let mut sub_str = sub_str.as_str().unwrap_or_default().to_string();

        let variables = &arguments[1];
        verify_intrinsic_type_dict(variables, f, "", "second")?;
        let sanitized_variables =
            self.intrinsic_property_resolver_in(variables, ignore_errors, f)?;

        let subable_props: Vec<String> = REGEX_SUB_FUNCTION
            .captures_iter(&sub_str)
            .map(|c| c.get(1).map_or("", |m| m.as_str()).to_string())
            .collect();
        for sub_item in subable_props {
            let sanitized_item = match sanitized_variables
                .as_object()
                .and_then(|m| m.get(&sub_item))
            {
                Some(Value::String(s)) => s.clone(),
                Some(other) => {
                    return Err(IntrinsicError::InvalidIntrinsic(format!(
                        "The variable {sub_item} in {f} must resolve to a string instead of {}",
                        py_str(other)
                    )))
                }
                None => sub_item.clone(),
            };
            let (logical_id, attribute_type) = sanitized_item
                .rsplit_once('.')
                .unwrap_or((sanitized_item.as_str(), REF));
            let result = self
                .symbol_resolver
                .resolve_symbols(logical_id, attribute_type, true)?;
            sub_str = sub_str.replace(&format!("${{{sub_item}}}"), &py_str(&result));
        }
        Ok(Value::String(sub_str))
    }

    /// `{"Fn::If": [condition_name, value_if_true, value_if_false]}` (both branches are
    /// resolved before the condition, as upstream).
    pub fn handle_fn_if(
        &self,
        intrinsic_value: &Value,
        ignore_errors: bool,
    ) -> Result<Value, IntrinsicError> {
        let f = Self::FN_IF;
        let arguments = self.intrinsic_property_resolver_in(intrinsic_value, ignore_errors, f)?;
        verify_intrinsic_type_list(&arguments, f, "", "")?;
        let arguments = as_list(&arguments);
        verify_number_arguments(arguments, f, 3)?;

        let condition_name =
            self.intrinsic_property_resolver_in(&arguments[0], ignore_errors, f)?;
        verify_intrinsic_type_str(&condition_name, f, "", "")?;

        let value_if_true = self.intrinsic_property_resolver_in(&arguments[1], ignore_errors, f)?;
        let value_if_false =
            self.intrinsic_property_resolver_in(&arguments[2], ignore_errors, f)?;

        let condition = self
            .conditions
            .get(condition_name.as_str().unwrap_or_default())
            .cloned()
            .unwrap_or(Value::Null);
        verify_intrinsic_type_dict(
            &condition,
            f,
            &format!("The condition is missing in the Conditions dictionary for {f}"),
            "",
        )?;

        let evaluated = self.intrinsic_property_resolver_in(&condition, ignore_errors, f)?;
        verify_intrinsic_type_bool(
            &evaluated,
            f,
            &format!("The result of {f} must evaluate to bool"),
            "",
        )?;

        Ok(if evaluated.as_bool() == Some(true) {
            value_if_true
        } else {
            value_if_false
        })
    }

    /// `{"Fn::Equals" : ["value_1", "value_2"]}`, compared as strings (`str()`, with
    /// booleans lower-cased) like CloudFormation.
    pub fn handle_fn_equals(
        &self,
        intrinsic_value: &Value,
        ignore_errors: bool,
    ) -> Result<Value, IntrinsicError> {
        let f = Self::FN_EQUALS;
        let arguments = self.intrinsic_property_resolver_in(intrinsic_value, ignore_errors, f)?;
        verify_intrinsic_type_list(&arguments, f, "", "")?;
        let arguments = as_list(&arguments);
        verify_number_arguments(arguments, f, 2)?;

        let value_1 = self.intrinsic_property_resolver_in(&arguments[0], ignore_errors, f)?;
        let value_2 = self.intrinsic_property_resolver_in(&arguments[1], ignore_errors, f)?;
        Ok(Value::Bool(
            Self::equals_as_string(&value_1) == Self::equals_as_string(&value_2),
        ))
    }

    /// `_equals_as_string`.
    fn equals_as_string(value: &Value) -> String {
        match value {
            Value::Bool(b) => b.to_string(),
            other => py_str(other),
        }
    }

    /// `{"Fn::Not": [{condition}]}`.
    pub fn handle_fn_not(
        &self,
        intrinsic_value: &Value,
        ignore_errors: bool,
    ) -> Result<Value, IntrinsicError> {
        let f = Self::FN_NOT;
        let arguments = self.intrinsic_property_resolver_in(intrinsic_value, ignore_errors, f)?;
        verify_intrinsic_type_list(&arguments, f, "", "")?;
        let arguments = as_list(&arguments);
        verify_number_arguments(arguments, f, 1)?;

        let mut argument = self.intrinsic_property_resolver_in(&arguments[0], ignore_errors, f)?;
        let names_condition = arguments[0]
            .as_object()
            .is_some_and(|m| m.contains_key("Condition"));
        if argument.is_object() && names_condition {
            let condition_name = argument.get("Condition").cloned().unwrap_or(Value::Null);
            verify_intrinsic_type_str(&condition_name, f, "", "")?;
            let condition = self
                .conditions
                .get(condition_name.as_str().unwrap_or_default());
            verify_non_null(condition, f, "", "first")?;
            argument = self.intrinsic_property_resolver_in(
                condition.unwrap_or(&Value::Null),
                ignore_errors,
                f,
            )?;
        }
        verify_intrinsic_type_bool(
            &argument,
            f,
            &format!("The result of {f} must evaluate to bool"),
            "",
        )?;
        Ok(Value::Bool(argument.as_bool() != Some(true)))
    }

    /// `get_prefix_position_in_list(i)`: `"first "`, `"second "`, `"third "`, else `"{i} th "`.
    pub fn get_prefix_position_in_list(i: usize) -> String {
        match i {
            1 => "first ".into(),
            2 => "second ".into(),
            3 => "third ".into(),
            i => format!("{i} th "),
        }
    }

    /// Shared body of `Fn::And` (`short_circuit_on = false`) and `Fn::Or` (`true`).
    fn handle_bool_list(
        &self,
        f: &str,
        intrinsic_value: &Value,
        ignore_errors: bool,
        short_circuit_on: bool,
    ) -> Result<Value, IntrinsicError> {
        let arguments = self.intrinsic_property_resolver_in(intrinsic_value, ignore_errors, f)?;
        verify_intrinsic_type_list(&arguments, f, "", "")?;
        for (i, argument) in as_list(&arguments).iter().enumerate() {
            let evaluated = match argument.as_object().and_then(|m| m.get("Condition")) {
                Some(condition_name) => {
                    verify_intrinsic_type_str(condition_name, f, "", "")?;
                    let condition = self
                        .conditions
                        .get(condition_name.as_str().unwrap_or_default());
                    verify_non_null(condition, f, "", &Self::get_prefix_position_in_list(i))?;
                    self.intrinsic_property_resolver_in(
                        condition.unwrap_or(&Value::Null),
                        ignore_errors,
                        f,
                    )?
                }
                None => self.intrinsic_property_resolver_in(argument, ignore_errors, f)?,
            };
            verify_intrinsic_type_bool(&evaluated, f, "", "")?;
            if truthy(&evaluated) == short_circuit_on {
                return Ok(Value::Bool(short_circuit_on));
            }
        }
        Ok(Value::Bool(!short_circuit_on))
    }

    /// `{"Fn::And": [{condition}, {...}]}`; items may be `{"Condition": name}`.
    pub fn handle_fn_and(
        &self,
        intrinsic_value: &Value,
        ignore_errors: bool,
    ) -> Result<Value, IntrinsicError> {
        self.handle_bool_list(Self::FN_AND, intrinsic_value, ignore_errors, false)
    }

    /// `{"Fn::Or": [{condition}, {...}]}`; items may be `{"Condition": name}`.
    pub fn handle_fn_or(
        &self,
        intrinsic_value: &Value,
        ignore_errors: bool,
    ) -> Result<Value, IntrinsicError> {
        self.handle_bool_list(Self::FN_OR, intrinsic_value, ignore_errors, true)
    }
}
