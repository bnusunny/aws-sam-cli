//! Recognising CloudFormation intrinsic functions in a template value.
//!
//! Resolution (evaluating `Fn::Sub`, `Fn::If`, ... against parameters and pseudo
//! parameters) is a later phase; this module only classifies a node.

use serde_json::Value;

/// An intrinsic function call: a single-key object whose key is `Ref` or `Fn::*`/`Condition`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intrinsic<'a> {
    Ref(&'a Value),
    GetAtt(&'a Value),
    Sub(&'a Value),
    Join(&'a Value),
    If(&'a Value),
    /// Any other `Fn::*` (FindInMap, Select, Split, Base64, GetAZs, ImportValue, ...).
    Other(&'a str, &'a Value),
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
            "Fn::GetAtt" => Intrinsic::GetAtt(arg),
            "Fn::Sub" => Intrinsic::Sub(arg),
            "Fn::Join" => Intrinsic::Join(arg),
            "Fn::If" => Intrinsic::If(arg),
            k if k.starts_with("Fn::") || k == "Condition" => Intrinsic::Other(k, arg),
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
            Some(Intrinsic::Other("Fn::FindInMap", _))
        ));
        assert_eq!(Intrinsic::classify(&json!({"Ref": 1, "x": 2})), None);
        assert_eq!(Intrinsic::classify(&json!({"Foo": 1})), None);
    }
}
