//! The CloudFormation intrinsic-function AST shared by both resolvers.
//!
//! A template value is an intrinsic call when it is a single-key object whose key is
//! `Ref`, `Condition` or starts with `Fn::` (upstream `samtranslator.model.intrinsics.
//! is_intrinsic`). [`Intrinsic::classify`] gives a borrowed, typed view of one call; the
//! arguments stay `&Value` so unknown or malformed shapes pass through untouched, which is
//! what the translator does. The constructors at the bottom build the long form the way
//! `samtranslator/model/intrinsics.py` does.
//!
//! Evaluation (`resolve::passthrough` for the translator, `resolve::evaluate` for
//! `sam local`/`build`) is built on this in later phases (ARCHITECTURE.md §5.3).

use serde_json::{json, Map, Value};

/// An intrinsic function call, borrowed from a template value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Intrinsic<'a> {
    Ref(&'a Value),
    /// `{"Condition": "Name"}` (condition reference inside `Fn::And` etc.).
    Condition(&'a Value),
    GetAtt(&'a Value),
    Sub(&'a Value),
    Join(&'a Value),
    If(&'a Value),
    Select(&'a Value),
    Split(&'a Value),
    FindInMap(&'a Value),
    Base64(&'a Value),
    GetAZs(&'a Value),
    ImportValue(&'a Value),
    Cidr(&'a Value),
    Transform(&'a Value),
    And(&'a Value),
    Or(&'a Value),
    Not(&'a Value),
    Equals(&'a Value),
    /// Any other `Fn::*` (`Fn::Length`, `Fn::ToJsonString`, `Fn::ForEach::*`, ...).
    Other(&'a str, &'a Value),
}

/// Upstream `is_intrinsic`.
pub fn is_intrinsic(value: &Value) -> bool {
    Intrinsic::classify(value).is_some()
}

/// Upstream `is_intrinsic_if`.
pub fn is_intrinsic_if(value: &Value) -> bool {
    matches!(Intrinsic::classify(value), Some(Intrinsic::If(_)))
}

/// Upstream `is_intrinsic_no_value`: `{"Ref": "AWS::NoValue"}`.
pub fn is_intrinsic_no_value(value: &Value) -> bool {
    matches!(Intrinsic::classify(value), Some(Intrinsic::Ref(Value::String(s))) if s == "AWS::NoValue")
}

impl<'a> Intrinsic<'a> {
    pub fn classify(value: &'a Value) -> Option<Self> {
        let obj = value.as_object()?;
        if obj.len() != 1 {
            return None;
        }
        let (key, arg) = obj.iter().next()?;
        Some(match key.as_str() {
            "Ref" => Intrinsic::Ref(arg),
            "Condition" => Intrinsic::Condition(arg),
            "Fn::GetAtt" => Intrinsic::GetAtt(arg),
            "Fn::Sub" => Intrinsic::Sub(arg),
            "Fn::Join" => Intrinsic::Join(arg),
            "Fn::If" => Intrinsic::If(arg),
            "Fn::Select" => Intrinsic::Select(arg),
            "Fn::Split" => Intrinsic::Split(arg),
            "Fn::FindInMap" => Intrinsic::FindInMap(arg),
            "Fn::Base64" => Intrinsic::Base64(arg),
            "Fn::GetAZs" => Intrinsic::GetAZs(arg),
            "Fn::ImportValue" => Intrinsic::ImportValue(arg),
            "Fn::Cidr" => Intrinsic::Cidr(arg),
            "Fn::Transform" => Intrinsic::Transform(arg),
            "Fn::And" => Intrinsic::And(arg),
            "Fn::Or" => Intrinsic::Or(arg),
            "Fn::Not" => Intrinsic::Not(arg),
            "Fn::Equals" => Intrinsic::Equals(arg),
            k if k.starts_with("Fn::") => Intrinsic::Other(k, arg),
            _ => return None,
        })
    }

    /// The function name as written in the template (`Ref`, `Fn::Sub`, ...).
    pub fn name(&self) -> &'a str {
        match self {
            Intrinsic::Ref(_) => "Ref",
            Intrinsic::Condition(_) => "Condition",
            Intrinsic::GetAtt(_) => "Fn::GetAtt",
            Intrinsic::Sub(_) => "Fn::Sub",
            Intrinsic::Join(_) => "Fn::Join",
            Intrinsic::If(_) => "Fn::If",
            Intrinsic::Select(_) => "Fn::Select",
            Intrinsic::Split(_) => "Fn::Split",
            Intrinsic::FindInMap(_) => "Fn::FindInMap",
            Intrinsic::Base64(_) => "Fn::Base64",
            Intrinsic::GetAZs(_) => "Fn::GetAZs",
            Intrinsic::ImportValue(_) => "Fn::ImportValue",
            Intrinsic::Cidr(_) => "Fn::Cidr",
            Intrinsic::Transform(_) => "Fn::Transform",
            Intrinsic::And(_) => "Fn::And",
            Intrinsic::Or(_) => "Fn::Or",
            Intrinsic::Not(_) => "Fn::Not",
            Intrinsic::Equals(_) => "Fn::Equals",
            Intrinsic::Other(k, _) => k,
        }
    }

    /// The argument value.
    pub fn args(&self) -> &'a Value {
        match *self {
            Intrinsic::Ref(a)
            | Intrinsic::Condition(a)
            | Intrinsic::GetAtt(a)
            | Intrinsic::Sub(a)
            | Intrinsic::Join(a)
            | Intrinsic::If(a)
            | Intrinsic::Select(a)
            | Intrinsic::Split(a)
            | Intrinsic::FindInMap(a)
            | Intrinsic::Base64(a)
            | Intrinsic::GetAZs(a)
            | Intrinsic::ImportValue(a)
            | Intrinsic::Cidr(a)
            | Intrinsic::Transform(a)
            | Intrinsic::And(a)
            | Intrinsic::Or(a)
            | Intrinsic::Not(a)
            | Intrinsic::Equals(a)
            | Intrinsic::Other(_, a) => a,
        }
    }

    /// `Ref` target when it is a string.
    pub fn ref_target(&self) -> Option<&'a str> {
        match self {
            Intrinsic::Ref(Value::String(s)) => Some(s),
            _ => None,
        }
    }

    /// `Fn::GetAtt` as `(logical_id, attribute)`: `["A", "B.C"]` or `"A.B.C"` (split at the
    /// first dot, as upstream's YAML short form does). Non-string parts give `None`.
    pub fn get_att(&self) -> Option<(&'a str, &'a str)> {
        let Intrinsic::GetAtt(arg) = self else {
            return None;
        };
        match arg {
            Value::String(s) => s.split_once('.'),
            Value::Array(a) if a.len() == 2 => Some((a[0].as_str()?, a[1].as_str()?)),
            _ => None,
        }
    }

    /// `Fn::Sub` as `(template, variables)`: `"str"` or `["str", {vars}]`.
    pub fn sub(&self) -> Option<(&'a str, Option<&'a Map<String, Value>>)> {
        let Intrinsic::Sub(arg) = self else {
            return None;
        };
        match arg {
            Value::String(s) => Some((s, None)),
            Value::Array(a) if a.len() == 2 => Some((a[0].as_str()?, Some(a[1].as_object()?))),
            _ => None,
        }
    }

    /// `Fn::If` as `(condition, value_if_true, value_if_false)`.
    pub fn if_branches(&self) -> Option<(&'a str, &'a Value, &'a Value)> {
        let Intrinsic::If(Value::Array(a)) = self else {
            return None;
        };
        match a.as_slice() {
            [c, t, f] => Some((c.as_str()?, t, f)),
            _ => None,
        }
    }
}

/// `{"Ref": logical_id}`.
pub fn ref_(logical_id: &str) -> Value {
    json!({ "Ref": logical_id })
}

/// `{"Fn::GetAtt": [logical_id, attribute]}`.
pub fn fn_get_att(logical_id: &str, attribute: &str) -> Value {
    json!({ "Fn::GetAtt": [logical_id, attribute] })
}

/// `{"Fn::Join": [delimiter, values]}`.
pub fn fn_join(delimiter: &str, values: Vec<Value>) -> Value {
    json!({ "Fn::Join": [delimiter, values] })
}

/// `{"Fn::Sub": string}` or `{"Fn::Sub": [string, variables]}`.
pub fn fn_sub(string: &str, variables: Option<Map<String, Value>>) -> Value {
    match variables {
        Some(vars) => json!({ "Fn::Sub": [string, vars] }),
        None => json!({ "Fn::Sub": string }),
    }
}

/// `make_conditional`: `{"Fn::If": [condition, true_data, false_data or AWS::NoValue]}`.
pub fn make_conditional(condition: &str, true_data: Value, false_data: Option<Value>) -> Value {
    json!({ "Fn::If": [condition, true_data, false_data.unwrap_or_else(|| ref_("AWS::NoValue"))] })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_known_and_unknown() {
        let r = json!({"Ref": "AWS::Region"});
        assert_eq!(
            Intrinsic::classify(&r),
            Some(Intrinsic::Ref(&json!("AWS::Region")))
        );
        let f = json!({"Fn::FindInMap": ["M", "a", "b"]});
        assert!(matches!(
            Intrinsic::classify(&f),
            Some(Intrinsic::FindInMap(_))
        ));
        let l = json!({"Fn::Length": [1]});
        assert_eq!(Intrinsic::classify(&l).unwrap().name(), "Fn::Length");
        assert!(is_intrinsic(&json!({"Condition": "C"})));
        assert_eq!(Intrinsic::classify(&json!({"Ref": 1, "x": 2})), None);
        assert_eq!(Intrinsic::classify(&json!({"Foo": 1})), None);
        assert!(is_intrinsic_no_value(&json!({"Ref": "AWS::NoValue"})));
    }

    #[test]
    fn typed_views() {
        let g = json!({"Fn::GetAtt": "Res.Attr.Sub"});
        assert_eq!(
            Intrinsic::classify(&g).unwrap().get_att(),
            Some(("Res", "Attr.Sub"))
        );
        let g = fn_get_att("A", "Arn");
        assert_eq!(
            Intrinsic::classify(&g).unwrap().get_att(),
            Some(("A", "Arn"))
        );
        let s = fn_sub("${x}", Some(Map::from_iter([("x".into(), json!(1))])));
        let (t, vars) = Intrinsic::classify(&s).unwrap().sub().unwrap();
        assert_eq!(t, "${x}");
        assert_eq!(vars.unwrap()["x"], 1);
        let i = make_conditional("C", json!(1), None);
        assert_eq!(
            Intrinsic::classify(&i).unwrap().if_branches(),
            Some(("C", &json!(1), &json!({"Ref": "AWS::NoValue"})))
        );
        assert!(is_intrinsic_if(&i));
    }
}
