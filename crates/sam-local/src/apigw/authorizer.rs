//! Lambda authorizers (`samcli/local/apigw/authorizers/lambda_authorizer.py`,
//! `samcli/commands/local/lib/validators/identity_source_validator.py`).

use regex::Regex;
use serde_json::{Map, Value};

use super::event::parse_qsl;
use super::{API, HTTP};
use crate::LocalError;

pub const TOKEN: &str = "token";
pub const REQUEST: &str = "request";
pub const PAYLOAD_V1: &str = "1.0";
pub const PAYLOAD_V2: &str = "2.0";

/// `IdentitySourceValidator.validate_identity_source`.
pub fn validate_identity_source(source: &str, event_type: &str) -> bool {
    let prefixes: &[&str] = if event_type == HTTP {
        &[
            "$request.querystring.",
            "$request.header.",
            "$context.",
            "$stageVariables.",
        ]
    } else {
        &[
            "method.request.querystring.",
            "method.request.header.",
            "context.",
            "stageVariables.",
        ]
    };
    prefixes.iter().any(|p| {
        source.strip_prefix(p).is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        })
    })
}

#[derive(Debug, Clone, PartialEq)]
pub enum IdentitySource {
    Header(String),
    Query(String),
    Context(String),
    StageVariable(String),
}

/// What identity sources look at.
pub struct IdentityInput<'a> {
    pub header: &'a dyn Fn(&str) -> Option<String>,
    pub querystring: &'a str,
    pub context: &'a Value,
    pub stage_variables: Option<&'a Map<String, Value>>,
}

fn py_truthy_str(v: Option<&Value>) -> Option<String> {
    match v {
        Some(v) if super::truthy(Some(v)) => Some(super::py_str(v)),
        _ => None,
    }
}

impl IdentitySource {
    /// `find_identity_value`.
    pub fn find(&self, input: &IdentityInput) -> Option<String> {
        match self {
            IdentitySource::Header(h) => (input.header)(h).filter(|v| !v.is_empty()),
            IdentitySource::Query(q) => {
                if input.querystring.is_empty() {
                    return None;
                }
                parse_qsl(input.querystring, false)
                    .into_iter()
                    .find(|(k, v)| k == q && !v.is_empty())
                    .map(|(_, v)| v)
            }
            IdentitySource::Context(c) => py_truthy_str(input.context.get(c)),
            IdentitySource::StageVariable(s) => {
                py_truthy_str(input.stage_variables.and_then(|m| m.get(s)))
            }
        }
    }

    /// `is_valid` (headers also honour the validation expression).
    pub fn is_valid(&self, input: &IdentityInput, validation: Option<&str>) -> bool {
        let v = self.find(input);
        match (self, validation, &v) {
            (IdentitySource::Header(_), Some(expr), Some(val)) if !expr.is_empty() => {
                Regex::new(&format!("^(?:{expr})"))
                    .map(|re| re.is_match(val))
                    .unwrap_or(false)
            }
            _ => v.is_some(),
        }
    }
}

/// `LambdaAuthorizer`.
#[derive(Debug, Clone, PartialEq)]
pub struct LambdaAuthorizer {
    pub authorizer_name: String,
    /// `token` or `request`.
    pub kind: String,
    pub lambda_name: String,
    pub identity_sources: Vec<IdentitySource>,
    pub payload_version: String,
    pub validation_string: Option<String>,
    pub use_simple_response: bool,
}

impl LambdaAuthorizer {
    pub fn new(
        authorizer_name: &str,
        kind: &str,
        lambda_name: &str,
        identity_sources: &[String],
        payload_version: &str,
        validation_string: Option<String>,
        use_simple_response: bool,
    ) -> Result<Self, LocalError> {
        let mut parsed = Vec::new();
        for source in identity_sources {
            if !(validate_identity_source(source, API) || validate_identity_source(source, HTTP)) {
                return Err(LocalError::User(format!(
                    "Invalid identity source '{source}' for Lambda authorizer '{authorizer_name}"
                )));
            }
            type Make = fn(String) -> IdentitySource;
            let table: [(&str, Make); 8] = [
                ("method.request.header.", IdentitySource::Header),
                ("$request.header.", IdentitySource::Header),
                ("method.request.querystring.", IdentitySource::Query),
                ("$request.querystring.", IdentitySource::Query),
                ("context.", IdentitySource::Context),
                ("$context.", IdentitySource::Context),
                ("stageVariables.", IdentitySource::StageVariable),
                ("$stageVariables.", IdentitySource::StageVariable),
            ];
            for (prefix, make) in table {
                if let Some(rest) = source.strip_prefix(prefix) {
                    parsed.push(make(rest.to_string()));
                    break;
                }
            }
        }
        Ok(LambdaAuthorizer {
            authorizer_name: authorizer_name.to_string(),
            kind: kind.to_string(),
            lambda_name: lambda_name.to_string(),
            identity_sources: parsed,
            payload_version: payload_version.to_string(),
            validation_string,
            use_simple_response,
        })
    }

    /// `is_valid_response`. `Err` is `InvalidLambdaAuthorizerResponse`.
    pub fn is_valid_response(&self, response: &[u8], method_arn: &str) -> Result<bool, String> {
        let name = &self.authorizer_name;
        let json: Value = serde_json::from_slice(response)
            .map_err(|_| format!("Authorizer {name} return an invalid response payload"))?;
        if self.payload_version == PAYLOAD_V2 && self.use_simple_response {
            return match json.get("isAuthorized") {
                Some(Value::Bool(b)) => Ok(*b),
                _ => Err(format!(
                    "Authorizer {name} is missing or contains an invalid isAuthorized"
                )),
            };
        }
        let obj = json.as_object().cloned().unwrap_or_default();
        if !matches!(obj.get("principalId"), Some(Value::String(_))) {
            return Err(format!(
                "Authorizer '{name}' contains an invalid or missing 'principalId' from response"
            ));
        }
        let Some(Value::Object(policy)) = obj.get("policyDocument") else {
            return Err(format!(
                "Authorizer '{name}' contains an invalid or missing 'policyDocument' from response"
            ));
        };
        let statements = match policy.get("Statement") {
            Some(Value::Array(a)) if !a.is_empty() => a,
            _ => {
                return Err(format!(
                    "Authorizer '{name}' contains an invalid or missing 'Statement' from response"
                ))
            }
        };
        for st in statements {
            let Value::Object(st) = st else {
                return Err(format!(
                    "Authorizer '{name}' policy document must be a list of objects"
                ));
            };
            for (prop, list_ok) in [("Action", true), ("Effect", false), ("Resource", true)] {
                let ok = match st.get(prop) {
                    Some(Value::String(_)) => true,
                    Some(Value::Array(_)) => list_ok,
                    _ => false,
                };
                if !ok {
                    return Err(format!(
                        "Authorizer '{name}' policy document contains an invalid '{prop}'"
                    ));
                }
            }
        }
        Ok(statements.iter().any(|st| statement_allows(st, method_arn)))
    }

    /// `get_context`. `Err` is `InvalidLambdaAuthorizerResponse`.
    pub fn get_context(&self, response: &[u8]) -> Result<Map<String, Value>, String> {
        let invalid = format!(
            "Authorizer {} return an invalid response payload",
            self.authorizer_name
        );
        let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(response) else {
            return Err(invalid);
        };
        let mut ctx = match obj.get("context") {
            None => Map::new(),
            Some(Value::Object(m)) => m.clone(),
            Some(_) => return Err(invalid),
        };
        if let Some(p) = obj.get("principalId").filter(|p| super::truthy(Some(p))) {
            ctx.insert("principalId".into(), p.clone());
        }
        Ok(ctx)
    }
}

fn as_list(v: Option<&Value>) -> Vec<Value> {
    match v {
        Some(Value::Array(a)) => a.clone(),
        Some(v) => vec![v.clone()],
        None => Vec::new(),
    }
}

/// `_is_resource_authorized` for one statement.
fn statement_allows(st: &Value, method_arn: &str) -> bool {
    if st.get("Effect").and_then(Value::as_str) != Some("Allow") {
        return false;
    }
    if !as_list(st.get("Action"))
        .iter()
        .any(|a| a.as_str() == Some("execute-api:Invoke"))
    {
        return false;
    }
    as_list(st.get("Resource")).iter().any(|r| {
        let Some(r) = r.as_str() else { return false };
        let pattern = regex::escape(r).replace("\\*", ".*").replace("\\?", ".");
        Regex::new(&format!("^(?:{pattern})$"))
            .map(|re| re.is_match(method_arn))
            .unwrap_or(false)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn auth(kind: &str, payload: &str, simple: bool) -> LambdaAuthorizer {
        LambdaAuthorizer::new(
            "A",
            kind,
            "AuthFn",
            &["method.request.header.X-Token".to_string()],
            payload,
            None,
            simple,
        )
        .unwrap()
    }

    fn policy(effect: &str, resource: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "principalId": "u",
            "context": {"k": "v"},
            "policyDocument": {"Statement": [{"Action": "execute-api:Invoke", "Effect": effect, "Resource": resource}]}
        }))
        .unwrap()
    }

    const ARN: &str = "arn:aws:execute-api:us-east-1:123456789012:1234567890/Prod/GET/hello";

    #[test]
    fn identity_sources_validate_like_upstream() {
        assert!(validate_identity_source("method.request.header.Auth", API));
        assert!(validate_identity_source("$request.querystring.q", HTTP));
        assert!(!validate_identity_source("$request.header.Auth", API));
        assert!(!validate_identity_source("method.request.header.", API));
        assert!(!validate_identity_source("method.request.header.a b", API));
        assert!(
            LambdaAuthorizer::new("A", TOKEN, "F", &["bogus".into()], "1.0", None, false).is_err()
        );
    }

    #[test]
    fn iam_policy_responses() {
        let a = auth(REQUEST, PAYLOAD_V1, false);
        assert_eq!(a.is_valid_response(&policy("Allow", ARN), ARN), Ok(true));
        assert_eq!(a.is_valid_response(&policy("Deny", ARN), ARN), Ok(false));
        assert_eq!(
            a.is_valid_response(&policy("Allow", "arn:aws:execute-api:*:*:*/Prod/*"), ARN),
            Ok(true)
        );
        assert_eq!(
            a.is_valid_response(&policy("Allow", "arn:aws:execute-api:*:*:*/Dev/*"), ARN),
            Ok(false)
        );
        assert!(a.is_valid_response(b"nope", ARN).is_err());
        assert!(a
            .is_valid_response(br#"{"principalId": "u"}"#, ARN)
            .is_err());
        let ctx = a.get_context(&policy("Allow", ARN)).unwrap();
        assert_eq!(Value::Object(ctx), json!({"k": "v", "principalId": "u"}));
    }

    #[test]
    fn simple_responses() {
        let a = auth(REQUEST, PAYLOAD_V2, true);
        assert_eq!(
            a.is_valid_response(br#"{"isAuthorized": true}"#, ARN),
            Ok(true)
        );
        assert!(a
            .is_valid_response(br#"{"isAuthorized": "yes"}"#, ARN)
            .is_err());
    }

    #[test]
    fn header_and_query_sources() {
        let header = |n: &str| (n.eq_ignore_ascii_case("x-token")).then(|| "abc".to_string());
        let ctx = json!({});
        let input = IdentityInput {
            header: &header,
            querystring: "q=1&e=",
            context: &ctx,
            stage_variables: None,
        };
        let h = IdentitySource::Header("X-Token".into());
        assert!(h.is_valid(&input, None));
        assert!(h.is_valid(&input, Some("a.c")));
        assert!(!h.is_valid(&input, Some("z")));
        assert!(IdentitySource::Query("q".into()).is_valid(&input, None));
        assert!(!IdentitySource::Query("e".into()).is_valid(&input, None));
        assert!(!IdentitySource::Context("x".into()).is_valid(&input, None));
    }
}
