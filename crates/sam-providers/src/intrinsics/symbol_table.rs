//! Port of `samcli/lib/intrinsic_resolver/intrinsics_symbol_table.py` (`IntrinsicsSymbolTable`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use serde_json::{Map, Value};

use super::pystr::{py_str, truthy};
use super::{IntrinsicError, REF};

/// A resolver callable: `(symbol_table, logical_id) -> value`. Upstream stores plain
/// lambdas or bound methods; the table is passed in so defaults can call back into it.
pub type SymbolFn = Arc<dyn Fn(&SymbolTable, &str) -> Result<Value, IntrinsicError> + Send + Sync>;

/// An entry of `default_type_resolver` / `common_attribute_resolver`: a fixed value or a
/// callable (upstream checks `callable(resolver)`).
#[derive(Clone)]
pub enum SymbolResolver {
    Value(Value),
    Func(SymbolFn),
}

impl SymbolResolver {
    /// Wrap a closure.
    pub fn func(
        f: impl Fn(&SymbolTable, &str) -> Result<Value, IntrinsicError> + Send + Sync + 'static,
    ) -> Self {
        SymbolResolver::Func(Arc::new(f))
    }

    /// Python truthiness of the entry (`if resolver:`); callables are always truthy.
    fn is_truthy(&self) -> bool {
        match self {
            SymbolResolver::Value(v) => truthy(v),
            SymbolResolver::Func(_) => true,
        }
    }

    fn call(&self, table: &SymbolTable, logical_id: &str) -> Result<Value, IntrinsicError> {
        match self {
            SymbolResolver::Value(v) => Ok(v.clone()),
            SymbolResolver::Func(f) => f(table, logical_id),
        }
    }
}

impl fmt::Debug for SymbolResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SymbolResolver::Value(v) => f.debug_tuple("Value").field(v).finish(),
            SymbolResolver::Func(_) => f.write_str("Func(..)"),
        }
    }
}

/// `{resource_type: {attribute: resolver}}`.
pub type TypeResolverMap = HashMap<String, HashMap<String, SymbolResolver>>;
/// `{attribute: resolver}`.
pub type AttributeResolverMap = HashMap<String, SymbolResolver>;

/// Symbol table used by [`super::IntrinsicResolver`] for `Ref` / `Fn::GetAtt`
/// (`IntrinsicsSymbolTable`).
///
/// Lookup order in [`SymbolTable::resolve_symbols`]: `logical_id_translator`, pseudo
/// parameters (cached back into the translator), parameter `Default`s,
/// `default_type_resolver`, `common_attribute_resolver`.
pub struct SymbolTable {
    logical_id_translator: RefCell<Map<String, Value>>,
    parameters: Map<String, Value>,
    resources: Map<String, Value>,
    default_type_resolver: TypeResolverMap,
    common_attribute_resolver: AttributeResolverMap,
    /// `os.getenv("AWS_REGION")`, captured at construction (see [`SymbolTable::with_env_region`]).
    env_region: Option<String>,
}

impl fmt::Debug for SymbolTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SymbolTable")
            .field(
                "logical_id_translator",
                &self.logical_id_translator.borrow(),
            )
            .field("env_region", &self.env_region)
            .finish_non_exhaustive()
    }
}

impl Default for SymbolTable {
    /// `IntrinsicsSymbolTable()`: no template, empty translator.
    fn default() -> Self {
        Self::new(&Value::Null, Map::new())
    }
}

impl SymbolTable {
    pub const AWS_ACCOUNT_ID: &'static str = "AWS::AccountId";
    pub const AWS_NOTIFICATION_ARN: &'static str = "AWS::NotificationArn";
    pub const AWS_PARTITION: &'static str = "AWS::Partition";
    pub const AWS_REGION: &'static str = "AWS::Region";
    pub const AWS_STACK_ID: &'static str = "AWS::StackId";
    pub const AWS_STACK_NAME: &'static str = "AWS::StackName";
    pub const AWS_URL_PREFIX: &'static str = "AWS::URLSuffix";
    pub const AWS_NOVALUE: &'static str = "AWS::NoValue";
    pub const SUPPORTED_PSEUDO_TYPES: [&'static str; 8] = [
        Self::AWS_ACCOUNT_ID,
        Self::AWS_NOTIFICATION_ARN,
        Self::AWS_PARTITION,
        Self::AWS_REGION,
        Self::AWS_STACK_ID,
        Self::AWS_STACK_NAME,
        Self::AWS_URL_PREFIX,
        Self::AWS_NOVALUE,
    ];

    /// `DEFAULT_PSEUDO_PARAM_VALUES`, in upstream order.
    pub const DEFAULT_PSEUDO_PARAM_VALUES: [(&'static str, &'static str); 6] = [
        ("AWS::AccountId", "123456789012"),
        ("AWS::Partition", "aws"),
        ("AWS::Region", "us-east-1"),
        ("AWS::StackName", "local"),
        (
            "AWS::StackId",
            "arn:aws:cloudformation:us-east-1:123456789012:stack/local/51af3dc0-da77-11e4-872e-1234567db123",
        ),
        ("AWS::URLSuffix", "localhost"),
    ];

    /// `REGIONS`, in upstream order.
    pub const REGIONS: [(&'static str, &'static [&'static str]); 19] = [
        (
            "us-east-1",
            &[
                "us-east-1a",
                "us-east-1b",
                "us-east-1c",
                "us-east-1d",
                "us-east-1e",
                "us-east-1f",
            ],
        ),
        ("us-west-1", &["us-west-1b", "us-west-1c"]),
        ("eu-north-1", &["eu-north-1a", "eu-north-1b", "eu-north-1c"]),
        ("ap-northeast-3", &["ap-northeast-3a"]),
        (
            "ap-northeast-2",
            &["ap-northeast-2a", "ap-northeast-2b", "ap-northeast-2c"],
        ),
        (
            "ap-northeast-1",
            &["ap-northeast-1a", "ap-northeast-1c", "ap-northeast-1d"],
        ),
        ("sa-east-1", &["sa-east-1a", "sa-east-1c"]),
        (
            "ap-southeast-1",
            &["ap-southeast-1a", "ap-southeast-1b", "ap-southeast-1c"],
        ),
        ("ca-central-1", &["ca-central-1a", "ca-central-1b"]),
        (
            "ap-southeast-2",
            &["ap-southeast-2a", "ap-southeast-2b", "ap-southeast-2c"],
        ),
        (
            "us-west-2",
            &["us-west-2a", "us-west-2b", "us-west-2c", "us-west-2d"],
        ),
        ("us-east-2", &["us-east-2a", "us-east-2b", "us-east-2c"]),
        ("ap-south-1", &["ap-south-1a", "ap-south-1b", "ap-south-1c"]),
        (
            "eu-central-1",
            &["eu-central-1a", "eu-central-1b", "eu-central-1c"],
        ),
        ("eu-west-1", &["eu-west-1a", "eu-west-1b", "eu-west-1c"]),
        ("eu-west-2", &["eu-west-2a", "eu-west-2b", "eu-west-2c"]),
        ("eu-west-3", &["eu-west-3a", "eu-west-3b", "eu-west-3c"]),
        ("cn-north-1", &[]),
        ("us-gov-west-1", &[]),
    ];

    pub const DEFAULT_PARTITION: &'static str = "aws";
    pub const GOV_PARTITION: &'static str = "aws-us-gov";
    pub const CHINA_PARTITION: &'static str = "aws-cn";
    pub const CHINA_PREFIX: &'static str = "cn";
    pub const GOV_PREFIX: &'static str = "gov";
    pub const CHINA_URL_PREFIX: &'static str = "amazonaws.com.cn";
    pub const DEFAULT_URL_PREFIX: &'static str = "amazonaws.com";
    pub const AWS_NOTIFICATION_SERVICE_NAME: &'static str = "sns";
    pub const ARN_SUFFIX: &'static str = ".Arn";
    pub const CFN_RESOURCE_TYPE: &'static str = "Type";
    pub const CFN_RESOURCE_PROPERTIES: &'static str = "Properties";
    pub const CFN_LAMBDA_FUNCTION_NAME: &'static str = "FunctionName";
    pub const COMMA_DELIMITED_LIST: &'static str = "CommaDelimitedList";

    /// `IntrinsicsSymbolTable(template=template, logical_id_translator=...)` with the
    /// default type and attribute resolvers. `AWS_REGION` is read from the environment
    /// now (upstream reads it on every lookup).
    pub fn new(template: &Value, logical_id_translator: Map<String, Value>) -> Self {
        let section = |name: &str| {
            template
                .get(name)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default()
        };
        SymbolTable {
            logical_id_translator: RefCell::new(logical_id_translator),
            parameters: section("Parameters"),
            resources: section("Resources"),
            default_type_resolver: Self::get_default_type_resolver(),
            common_attribute_resolver: Self::get_default_attribute_resolver(),
            env_region: std::env::var("AWS_REGION").ok(),
        }
    }

    /// Replace `default_type_resolver`. As upstream (`x or default`), an empty map keeps
    /// the defaults.
    pub fn with_default_type_resolver(mut self, resolver: TypeResolverMap) -> Self {
        if !resolver.is_empty() {
            self.default_type_resolver = resolver;
        }
        self
    }

    /// Replace `common_attribute_resolver` (empty keeps the defaults).
    pub fn with_common_attribute_resolver(mut self, resolver: AttributeResolverMap) -> Self {
        if !resolver.is_empty() {
            self.common_attribute_resolver = resolver;
        }
        self
    }

    /// Override the `AWS_REGION` environment value seen by
    /// [`SymbolTable::handle_pseudo_region`] (what upstream tests do with `patch("os")`).
    pub fn with_env_region(mut self, region: Option<&str>) -> Self {
        self.env_region = region.map(str::to_string);
        self
    }

    /// `DEFAULT_PSEUDO_PARAM_VALUES` as a JSON map.
    pub fn default_pseudo_params() -> Map<String, Value> {
        Self::DEFAULT_PSEUDO_PARAM_VALUES
            .iter()
            .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
            .collect()
    }

    /// A snapshot of the translator, including pseudo values cached by lookups.
    pub fn logical_id_translator(&self) -> Map<String, Value> {
        self.logical_id_translator.borrow().clone()
    }

    /// `get_default_attribute_resolver`: `Ref` → the logical id, `Arn` → [`Self::arn_resolver`].
    pub fn get_default_attribute_resolver() -> AttributeResolverMap {
        let mut map = AttributeResolverMap::new();
        map.insert(
            REF.to_string(),
            SymbolResolver::func(|_, logical_id| Ok(Value::String(logical_id.to_string()))),
        );
        map.insert(
            "Arn".to_string(),
            SymbolResolver::func(|table, logical_id| {
                Ok(Value::String(table.arn_resolver(logical_id)))
            }),
        );
        map
    }

    /// `get_default_type_resolver`.
    pub fn get_default_type_resolver() -> TypeResolverMap {
        let layer_ref = || {
            SymbolResolver::func(|_, logical_id| {
                let mut m = Map::new();
                m.insert(REF.to_string(), Value::String(logical_id.to_string()));
                Ok(Value::Object(m))
            })
        };
        let one = |attr: &str, r: SymbolResolver| HashMap::from([(attr.to_string(), r)]);
        HashMap::from([
            (
                "AWS::ApiGateway::RestApi".to_string(),
                one(
                    "RootResourceId",
                    SymbolResolver::Value(Value::String("/".into())),
                ),
            ),
            (
                "AWS::Lambda::LayerVersion".to_string(),
                one(REF, layer_ref()),
            ),
            (
                "AWS::Lambda::Alias".to_string(),
                one(
                    REF,
                    SymbolResolver::func(|table, logical_id| {
                        table.handle_function_alias_type(logical_id)
                    }),
                ),
            ),
            (
                "AWS::Serverless::LayerVersion".to_string(),
                one(REF, layer_ref()),
            ),
        ])
    }

    /// `handle_function_alias_type`: `Ref` of an `AWS::Lambda::Alias` is the ARN of the
    /// function its `FunctionName: {"Ref": ...}` points at.
    ///
    /// Upstream raises `AttributeError` (or formats `None` into the ARN) when the alias
    /// has no `FunctionName` `Ref`; this port returns an [`IntrinsicError::InvalidSymbol`].
    pub fn handle_function_alias_type(&self, logical_id: &str) -> Result<Value, IntrinsicError> {
        let reference = self
            .resources
            .get(logical_id)
            .and_then(|r| r.get(Self::CFN_RESOURCE_PROPERTIES))
            .and_then(|p| p.get(Self::CFN_LAMBDA_FUNCTION_NAME))
            .and_then(|n| n.get(REF))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                IntrinsicError::InvalidSymbol(format!(
                    "The FunctionName of {logical_id} must be a Ref to resolve its Ref"
                ))
            })?;
        let function_id = self.resolve_symbols(reference, REF, false)?;
        Ok(Value::String(self.arn_resolver(&py_str(&function_id))))
    }

    /// `resolve_symbols(logical_id, resource_attribute, ignore_errors)`. `Ref` is
    /// `resource_attribute == "Ref"`.
    pub fn resolve_symbols(
        &self,
        logical_id: &str,
        resource_attribute: &str,
        ignore_errors: bool,
    ) -> Result<Value, IntrinsicError> {
        if let Some(translated) = self.get_translation(logical_id, resource_attribute) {
            if truthy(&translated) {
                return Ok(translated);
            }
        }

        if Self::SUPPORTED_PSEUDO_TYPES.contains(&logical_id) {
            let translated = self.default_pseudo_resolver(logical_id)?;
            self.logical_id_translator
                .borrow_mut()
                .insert(logical_id.to_string(), translated.clone());
            return Ok(translated);
        }

        // Default parameters.
        if let Some(default) = self
            .parameters
            .get(logical_id)
            .and_then(|p| p.get("Default"))
        {
            if !default.is_null() {
                return Ok(default.clone());
            }
        }

        // Default property type resolution.
        let resource_type = self
            .resources
            .get(logical_id)
            .and_then(|r| r.get(Self::CFN_RESOURCE_TYPE))
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty());
        if let Some(resource_type) = resource_type {
            if let Some(resolver) = self
                .default_type_resolver
                .get(resource_type)
                .and_then(|m| m.get(resource_attribute))
            {
                if resolver.is_truthy() {
                    return resolver.call(self, logical_id);
                }
            }
        }

        // Attribute type resolution.
        if let Some(resolver) = self.common_attribute_resolver.get(resource_attribute) {
            if resolver.is_truthy() {
                return resolver.call(self, logical_id);
            }
        }

        if ignore_errors {
            return Ok(Value::String(format!("${logical_id}.{resource_attribute}")));
        }
        Err(IntrinsicError::InvalidSymbol(format!(
            "The {logical_id}.{resource_attribute} is not supported in the logical_id_translator, \
             default_type_resolver, or the attribute_resolver. It is also not a supported pseudo function"
        )))
    }

    /// `get_default_pseudo_resolver()[logical_id]()`.
    ///
    /// `AWS::NotificationArn` is listed as supported upstream but has no resolver
    /// (calling it raises `TypeError`); here it is an [`IntrinsicError::InvalidSymbol`].
    fn default_pseudo_resolver(&self, logical_id: &str) -> Result<Value, IntrinsicError> {
        let s = |v: &str| Value::String(v.to_string());
        Ok(match logical_id {
            Self::AWS_ACCOUNT_ID => s(Self::handle_pseudo_account_id()),
            Self::AWS_PARTITION => s(self.handle_pseudo_partition()),
            Self::AWS_REGION => s(&self.handle_pseudo_region()),
            Self::AWS_STACK_ID => s(Self::handle_pseudo_stack_id()),
            Self::AWS_STACK_NAME => s(Self::handle_pseudo_stack_name()),
            Self::AWS_NOVALUE => Self::handle_pseudo_no_value(),
            Self::AWS_URL_PREFIX => s(self.handle_pseudo_url_prefix()),
            other => {
                return Err(IntrinsicError::InvalidSymbol(format!(
                    "The pseudo parameter {other} is not supported"
                )))
            }
        })
    }

    /// `arn_resolver(logical_id)` with the default `service_name="lambda"`.
    pub fn arn_resolver(&self, logical_id: &str) -> String {
        self.arn_resolver_for_service(logical_id, "lambda")
    }

    /// `arn_resolver(logical_id, service_name)`:
    /// `arn:{partition}:{service}:{region}:{account}:[function:]{name}`.
    pub fn arn_resolver_for_service(&self, logical_id: &str, service_name: &str) -> String {
        let aws_region = self.handle_pseudo_region();
        let account_id = self
            .logical_id_translator
            .borrow()
            .get(Self::AWS_ACCOUNT_ID)
            .filter(|v| truthy(v))
            .map(py_str)
            .unwrap_or_else(|| Self::handle_pseudo_account_id().to_string());
        let partition_name = self.handle_pseudo_partition();
        let translate = |name: Value| -> String {
            let translated = name.as_str().and_then(|n| {
                self.logical_id_translator
                    .borrow()
                    .get(n)
                    .filter(|v| truthy(v))
                    .cloned()
            });
            py_str(&translated.unwrap_or(name))
        };
        if service_name == "lambda" {
            let resource_name = translate(self.get_function_name(logical_id));
            format!(
                "arn:{partition_name}:{service_name}:{aws_region}:{account_id}:function:{resource_name}"
            )
        } else {
            let resource_name = translate(Value::String(logical_id.to_string()));
            format!("arn:{partition_name}:{service_name}:{aws_region}:{account_id}:{resource_name}")
        }
    }

    /// `_get_function_name`: the resource's `Properties.FunctionName`, else the logical id.
    fn get_function_name(&self, logical_id: &str) -> Value {
        self.resources
            .get(logical_id)
            .filter(|r| truthy(r))
            .and_then(|r| r.get(Self::CFN_RESOURCE_PROPERTIES))
            .filter(|p| truthy(p))
            .and_then(|p| p.get(Self::CFN_LAMBDA_FUNCTION_NAME))
            .filter(|n| truthy(n))
            .cloned()
            .unwrap_or_else(|| Value::String(logical_id.to_string()))
    }

    /// `get_translation(logical_id, resource_attributes)`.
    ///
    /// A scalar/list translation only answers `Ref` (or `""`); a `CommaDelimitedList`
    /// parameter given as a string is split on `,` and stripped. A map translation
    /// answers by attribute. Upstream crashes on `None`/float translator values; here
    /// `null` is "no translation" and floats behave like ints.
    pub fn get_translation(&self, logical_id: &str, resource_attributes: &str) -> Option<Value> {
        let item = self
            .logical_id_translator
            .borrow()
            .get(logical_id)
            .cloned()?;
        match item {
            Value::Null => None,
            Value::Object(map) => map.get(resource_attributes).cloned(),
            scalar => {
                if resource_attributes != REF && !resource_attributes.is_empty() {
                    return None;
                }
                let is_comma_list = self
                    .parameters
                    .get(logical_id)
                    .filter(|p| truthy(p))
                    .and_then(|p| p.get(Self::CFN_RESOURCE_TYPE))
                    .and_then(Value::as_str)
                    == Some(Self::COMMA_DELIMITED_LIST);
                match scalar {
                    Value::String(s) if is_comma_list => Some(Value::Array(
                        s.split(',')
                            .map(|item| Value::String(item.trim().to_string()))
                            .collect(),
                    )),
                    other => Some(other),
                }
            }
        }
    }

    /// `get_availability_zone(region)`.
    pub fn get_availability_zone(region: &str) -> Option<&'static [&'static str]> {
        Self::REGIONS
            .iter()
            .find(|(r, _)| *r == region)
            .map(|(_, azs)| *azs)
    }

    /// `handle_pseudo_account_id`.
    pub fn handle_pseudo_account_id() -> &'static str {
        Self::DEFAULT_PSEUDO_PARAM_VALUES[0].1
    }

    /// `handle_pseudo_region`: translator `AWS::Region`, else `$AWS_REGION`, else `us-east-1`.
    pub fn handle_pseudo_region(&self) -> String {
        if let Some(region) = self
            .logical_id_translator
            .borrow()
            .get(Self::AWS_REGION)
            .filter(|v| truthy(v))
        {
            return py_str(region);
        }
        match self.env_region.as_deref() {
            Some(r) if !r.is_empty() => r.to_string(),
            _ => Self::DEFAULT_PSEUDO_PARAM_VALUES[2].1.to_string(),
        }
    }

    /// `handle_pseudo_url_prefix` (`AWS::URLSuffix`).
    pub fn handle_pseudo_url_prefix(&self) -> &'static str {
        if self.handle_pseudo_region().contains(Self::CHINA_PREFIX) {
            Self::CHINA_URL_PREFIX
        } else {
            Self::DEFAULT_URL_PREFIX
        }
    }

    /// `handle_pseudo_partition`.
    pub fn handle_pseudo_partition(&self) -> &'static str {
        let region = self.handle_pseudo_region();
        if region.contains(Self::CHINA_PREFIX) {
            Self::CHINA_PARTITION
        } else if region.contains(Self::GOV_PREFIX) {
            Self::GOV_PARTITION
        } else {
            Self::DEFAULT_PARTITION
        }
    }

    /// `handle_pseudo_stack_id`.
    pub fn handle_pseudo_stack_id() -> &'static str {
        Self::DEFAULT_PSEUDO_PARAM_VALUES[4].1
    }

    /// `handle_pseudo_stack_name`.
    pub fn handle_pseudo_stack_name() -> &'static str {
        Self::DEFAULT_PSEUDO_PARAM_VALUES[3].1
    }

    /// `handle_pseudo_no_value`: Python `None`.
    pub fn handle_pseudo_no_value() -> Value {
        Value::Null
    }
}
