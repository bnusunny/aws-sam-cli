//! Port of aws-sam-cli `tests/unit/lib/intrinsic_resolver/test_intrinsic_resolver.py` and
//! `test_intrinsics_symbol_table.py`. One module per upstream `TestCase` class, one
//! `#[test]` per upstream test method; `parameterized.expand` cases run in a loop and
//! name the failing case.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use sam_providers::intrinsics::{IntrinsicError, IntrinsicResolver, SymbolTable};
use serde_json::{json, Map, Value};

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().expect("object").clone()
}

/// `IntrinsicsSymbolTable(template=..., logical_id_translator=...)` with `AWS_REGION`
/// unset, so results do not depend on the developer's environment.
fn table(template: &Value, translator: Value) -> SymbolTable {
    SymbolTable::new(template, obj(translator)).with_env_region(None)
}

fn resolver(template: Value, translator: Value) -> IntrinsicResolver {
    let symbols = table(&template, translator);
    IntrinsicResolver::new(&template, symbols)
}

fn assert_invalid(result: Result<Value, IntrinsicError>, name: &str) {
    match result {
        Err(IntrinsicError::InvalidIntrinsic(_)) => {}
        other => panic!("{name}: expected InvalidIntrinsic, got {other:?}"),
    }
}

/// `[item] * i`.
fn repeat(item: Value, i: usize) -> Value {
    Value::Array(vec![item; i])
}

fn data_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/intrinsic_resolver")
        .join(rel)
}

fn load_test_data(rel: &str) -> Value {
    let text = std::fs::read_to_string(data_path(rel)).expect("test data");
    serde_json::from_str(&text).expect("json")
}

mod test_intrinsic_fn_join_resolver {
    use super::*;

    fn set_up() -> IntrinsicResolver {
        resolver(json!({}), json!({}))
    }

    #[test]
    fn test_basic_fn_join() {
        let intrinsic = json!({"Fn::Join": [",", ["a", "b", "c", "d"]]});
        let result = set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap();
        assert_eq!(result, json!("a,b,c,d"));
    }

    #[test]
    fn test_nested_fn_join() {
        let base_1 = json!({"Fn::Join": [",", ["a", "b", "c", "d"]]});
        let base_2 = json!({"Fn::Join": [";", ["g", "h", "i", base_1]]});
        let intrinsic = json!({"Fn::Join": [":", [base_1, "e", "f", base_2]]});
        let result = set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap();
        assert_eq!(result, json!("a,b,c,d:e:f:g;h;i;a,b,c,d"));
    }

    #[test]
    fn test_fn_join_arguments_invalid_formats() {
        let r = set_up();
        for item in [
            json!(true),
            json!(false),
            json!("Test"),
            json!({}),
            json!(42),
            json!(null),
        ] {
            let name = format!("Fn::Join should fail for values that are not lists: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Join": item}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_join_delimiter_invalid_type() {
        let r = set_up();
        for item in [json!(true), json!(false), json!({}), json!(42), json!(null)] {
            let name = format!(
                "Fn::Join should fail if the first argument does not resolve to a string: {item}"
            );
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Join": [item, []]}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_list_of_objects_invalid_type() {
        let r = set_up();
        for item in [
            json!(true),
            json!(false),
            json!({}),
            json!(42),
            json!("t"),
            json!(null),
        ] {
            let name =
                format!("Fn::Join should fail if the list_of_objects is not a valid list: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Join": ["", item]}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_join_items_all_str() {
        let r = set_up();
        for item in [json!(true), json!(false), json!({}), json!(42), json!(null)] {
            let name = format!(
                "Fn::Join should require that all items in the list_of_objects resolve to string: {item}"
            );
            assert_invalid(
                r.intrinsic_property_resolver(
                    &json!({"Fn::Join": ["", ["test", item, "abcd"]]}),
                    true,
                ),
                &name,
            );
        }
    }
}

mod test_intrinsic_fn_split_resolver {
    use super::*;

    fn set_up() -> IntrinsicResolver {
        resolver(json!({}), json!({}))
    }

    #[test]
    fn test_basic_fn_split() {
        let intrinsic = json!({"Fn::Split": ["|", "a|b|c"]});
        let result = set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap();
        assert_eq!(result, json!(["a", "b", "c"]));
    }

    #[test]
    fn test_nested_fn_split() {
        let base_1 = json!({"Fn::Split": [";", {"Fn::Join": [";", ["a", "b", "c"]]}]});
        let base_2 = json!({"Fn::Join": [",", base_1]});
        let intrinsic =
            json!({"Fn::Split": [",", {"Fn::Join": [",", [base_2, ",e", ",f,", base_2]]}]});
        let result = set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap();
        assert_eq!(
            result,
            json!(["a", "b", "c", "", "e", "", "f", "", "a", "b", "c"])
        );
    }

    #[test]
    fn test_fn_split_arguments_invalid_formats() {
        let r = set_up();
        for item in [
            json!(true),
            json!(false),
            json!("Test"),
            json!({}),
            json!(42),
        ] {
            let name = format!("Fn::Split should fail for values that are not lists: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Split": item}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_split_delimiter_invalid_type() {
        let r = set_up();
        for item in [json!(true), json!(false), json!({}), json!(42)] {
            let name = format!(
                "Fn::Split should fail if the first argument does not resolve to a string: {item}"
            );
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Split": [item, []]}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_split_source_string_invalid_type() {
        let r = set_up();
        for item in [json!(true), json!(false), json!({}), json!(42)] {
            let name = format!(
                "Fn::Split should fail if the second argument does not resolve to a string: {item}"
            );
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Split": ["", item]}), true),
                &name,
            );
        }
    }
}

mod test_intrinsic_fn_base64_resolver {
    use super::*;

    fn set_up() -> IntrinsicResolver {
        resolver(json!({}), json!({}))
    }

    #[test]
    fn test_basic_fn_split() {
        let intrinsic = json!({"Fn::Base64": "AWS CloudFormation"});
        let result = set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap();
        assert_eq!(result, json!("QVdTIENsb3VkRm9ybWF0aW9u"));
    }

    #[test]
    fn test_nested_fn_base64() {
        let base_1 = json!({"Fn::Base64": "AWS CloudFormation"});
        let base_2 = json!({"Fn::Base64": base_1});
        let intrinsic = json!({"Fn::Base64": {"Fn::Join": [",", [base_2, ",e", ",f,", base_2]]}});
        let result = set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap();
        assert_eq!(
            result,
            json!("VVZaa1ZFbEZUbk5pTTFaclVtMDVlV0pYUmpCaFZ6bDEsLGUsLGYsLFVWWmtWRWxGVG5OaU0xWnJVbTA1ZVdKWFJqQmhWemwx")
        );
    }

    #[test]
    fn test_fn_base64_arguments_invalid_formats() {
        let r = set_up();
        for item in [json!(true), json!(false), json!({}), json!(42), json!(null)] {
            let name = format!("Fn::Base64 must have a value that resolves to a string: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Base64": item}), true),
                &name,
            );
        }
    }
}

mod test_intrinsic_fn_select_resolver {
    use super::*;

    fn set_up() -> IntrinsicResolver {
        resolver(json!({}), json!({}))
    }

    #[test]
    fn test_basic_fn_select() {
        let intrinsic = json!({"Fn::Select": [2, ["a", "b", "c", "d"]]});
        let result = set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap();
        assert_eq!(result, json!("c"));
    }

    #[test]
    fn test_fn_select_string_index() {
        let intrinsic = json!({"Fn::Select": ["1", ["apples", "grapes", "oranges", "mangoes"]]});
        let result = set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap();
        assert_eq!(result, json!("grapes"));
    }

    #[test]
    fn test_nested_fn_select() {
        let base_1 = json!({"Fn::Select": [0, ["a", "b", "c", "d"]]});
        let base_2 = json!({"Fn::Join": [";", ["g", "h", "i", base_1]]});
        let intrinsic = json!({"Fn::Select": [3, [base_2, "e", "f", base_2]]});
        let result = set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap();
        assert_eq!(result, json!("g;h;i;a"));
    }

    #[test]
    fn test_fn_select_arguments_invalid_formats() {
        let r = set_up();
        for item in [
            json!(true),
            json!(false),
            json!("Test"),
            json!({}),
            json!(42),
            json!(null),
        ] {
            let name = format!("Fn::Select should fail for values that are not lists: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Select": item}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_select_index_invalid_index_type() {
        let r = set_up();
        for item in [
            json!(true),
            json!(false),
            json!({}),
            json!("three"),
            json!(null),
        ] {
            let name = format!(
                "Fn::Select should fail if the first argument does not resolve to a int: {item}"
            );
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Select": [item, [0]]}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_select_out_of_bounds() {
        let r = set_up();
        for number in [-2, 7] {
            let name = format!("Fn::Select should fail if the index is out of bounds: {number}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Select": [number, []]}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_select_second_argument_invalid_type() {
        let r = set_up();
        for item in [
            json!(true),
            json!(false),
            json!({}),
            json!("3"),
            json!(33),
            json!(null),
        ] {
            let name = format!(
                "Fn::Select should fail if the second argument does not resolve to a list: {item}"
            );
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Select": [0, item]}), true),
                &name,
            );
        }
    }
}

mod test_intrinsic_fn_find_in_map_resolver {
    use super::*;

    fn set_up() -> IntrinsicResolver {
        let template = json!({
            "Mappings": {
                "Basic": {"Test": {"key": "value"}},
                "value": {"anotherkey": {"key": "result"}},
                "result": {"value": {"key": "final"}},
                "NonStrValue": {"Test": {"key": 0}},
            }
        });
        IntrinsicResolver::new(&template, table(&json!({}), json!({})))
    }

    #[test]
    fn test_basic_find_in_map() {
        let intrinsic = json!({"Fn::FindInMap": ["Basic", "Test", "key"]});
        let result = set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap();
        assert_eq!(result, json!("value"));
    }

    #[test]
    fn test_basic_find_in_map_with_non_string_value() {
        let intrinsic = json!({"Fn::FindInMap": ["NonStrValue", "Test", "key"]});
        let result = set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap();
        assert_eq!(result, json!(0));
    }

    #[test]
    fn test_nested_find_in_map() {
        let base_1 = json!({"Fn::FindInMap": ["Basic", "Test", "key"]});
        let base_2 = json!({"Fn::FindInMap": [base_1, "anotherkey", "key"]});
        let intrinsic = json!({"Fn::FindInMap": [base_2, base_1, "key"]});
        let result = set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap();
        assert_eq!(result, json!("final"));
    }

    #[test]
    fn test_fn_find_in_map_arguments_invalid_formats() {
        let r = set_up();
        for item in [
            json!(true),
            json!(false),
            json!("Test"),
            json!({}),
            json!(42),
            json!(null),
        ] {
            let name = format!(
                "Fn::FindInMap should fail if the list does not resolve to a string: {item}"
            );
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::FindInMap": item}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_find_in_map_invalid_number_arguments() {
        let r = set_up();
        for i in [0, 1, 2, 4, 5, 6, 7, 8, 9, 10] {
            let item = repeat(json!(""), i);
            let name =
                format!("Fn::FindInMap should fail if there isn't 3 arguments in the list: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::FindInMap": item}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_find_in_map_invalid_key_entries() {
        let r = set_up();
        for item in [
            json!(["<UNKOWN_VALUE>", "Test", "key"]),
            json!(["Basic", "<UNKOWN_VALUE>", "key"]),
            json!(["Basic", "Test", "<UNKOWN_VALUE>"]),
        ] {
            let name = format!(
                "The arguments in Fn::FindInMap must fail if the arguments are not in the mappings: {item}"
            );
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::FindInMap": item}), true),
                &name,
            );
        }
    }
}

mod test_intrinsic_fn_azs_resolver {
    use super::*;

    fn set_up() -> IntrinsicResolver {
        resolver(json!({}), json!({"AWS::Region": "us-east-1"}))
    }

    const US_EAST_1: [&str; 6] = [
        "us-east-1a",
        "us-east-1b",
        "us-east-1c",
        "us-east-1d",
        "us-east-1e",
        "us-east-1f",
    ];

    #[test]
    fn test_basic_azs() {
        let intrinsic = json!({"Ref": "AWS::Region"});
        let result = set_up()
            .intrinsic_property_resolver(&json!({"Fn::GetAZs": intrinsic}), true)
            .unwrap();
        assert_eq!(result, json!(US_EAST_1));
    }

    #[test]
    fn test_default_get_azs() {
        let result = set_up()
            .intrinsic_property_resolver(&json!({"Fn::GetAZs": ""}), true)
            .unwrap();
        assert_eq!(result, json!(US_EAST_1));
    }

    #[test]
    fn test_fn_azs_arguments_invalid_formats() {
        let r = set_up();
        for item in [json!(true), json!(false), json!({}), json!(42), json!(null)] {
            let name = format!("Fn::GetAZs should fail if it not given a string type: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::GetAZs": item}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_azs_invalid_region() {
        assert_invalid(
            set_up().intrinsic_property_resolver(&json!({"Fn::GetAZs": "UNKOWN REGION"}), true),
            "FN::GetAzs should fail for unknown region",
        );
    }
}

mod test_fn_transform {
    use super::*;

    fn set_up() -> IntrinsicResolver {
        resolver(json!({}), json!({"AWS::Region": "us-east-1"}))
    }

    #[test]
    fn test_basic_fn_transform() {
        let mut r = set_up();
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = calls.clone();
        r.set_template_loader(Arc::new(move |location| {
            seen.lock().unwrap().push(location.to_string());
            Ok(json!({"data": "test"}))
        }));
        let intrinsic =
            json!({"Fn::Transform": {"Name": "AWS::Include", "Parameters": {"Location": "test"}}});
        let result = r.intrinsic_property_resolver(&intrinsic, true).unwrap();
        assert_eq!(*calls.lock().unwrap(), vec!["test".to_string()]);
        assert_eq!(result, json!({"data": "test"}));
    }

    #[test]
    fn test_fn_transform_unsupported_macro() {
        let intrinsic =
            json!({"Fn::Transform": {"Name": "UNKNOWN", "Parameters": {"Location": "test"}}});
        assert_invalid(
            set_up().intrinsic_property_resolver(&intrinsic, true),
            "FN::Transform should fail for unknown region",
        );
    }
}

mod test_intrinsic_fn_ref_resolver {
    use super::*;

    fn set_up() -> IntrinsicResolver {
        let template = json!({"Resources": {"RestApi": {"Type": "AWS::ApiGateway::RestApi", "Properties": {}}}});
        resolver(
            template,
            json!({"RestApi": {"Ref": "NewRestApi"}, "AWS::StackId": "12301230123"}),
        )
    }

    #[test]
    fn test_basic_ref_translation() {
        let result = set_up()
            .intrinsic_property_resolver(&json!({"Ref": "RestApi"}), true)
            .unwrap();
        assert_eq!(result, json!("NewRestApi"));
    }

    #[test]
    fn test_default_ref_translation() {
        let result = set_up()
            .intrinsic_property_resolver(&json!({"Ref": "UnknownApi"}), true)
            .unwrap();
        assert_eq!(result, json!("UnknownApi"));
    }

    #[test]
    fn test_ref_arguments_invalid_formats() {
        let r = set_up();
        for item in [
            json!(true),
            json!(false),
            json!({}),
            json!(42),
            json!(null),
            json!([]),
        ] {
            let name = format!("Ref must have arguments that resolve to a string: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Ref": item}), true),
                &name,
            );
        }
    }
}

mod test_intrinsic_fn_get_att_resolver {
    use super::*;

    fn resources() -> Value {
        json!({
            "RestApi": {"Type": "AWS::ApiGateway::RestApi", "Properties": {}},
            "HelloHandler2E4FBA4D": {"Type": "AWS::Lambda::Function", "Properties": {"handler": "main.handle"}},
            "LambdaFunction": {
                "Type": "AWS::Lambda::Function",
                "Properties": {
                    "Uri": {
                        "Fn::Join": [
                            "",
                            [
                                "arn:",
                                {"Ref": "AWS::Partition"},
                                ":apigateway:",
                                {"Ref": "AWS::Region"},
                                ":lambda:path/2015-03-31/functions/",
                                {"Fn::GetAtt": ["HelloHandler2E4FBA4D", "Arn"]},
                                "/invocations",
                            ],
                        ]
                    }
                },
            },
            "LambdaFunctionWithFunctionName": {
                "Type": "AWS::Lambda::Function",
                "Properties": {"FunctionName": "lambda-function-with-function-name", "handler": "main.handle"},
            },
            "ReferencingLambdaFunctionWithFunctionName": {
                "Type": "AWS::Lambda::Function",
                "Properties": {"Uri": {"Fn::GetAtt": ["LambdaFunctionWithFunctionName", "Arn"]}},
            },
        })
    }

    fn set_up() -> IntrinsicResolver {
        let translator = json!({
            "RestApi": {"Ref": "NewRestApi"},
            "LambdaFunction": {
                "Arn": "arn:aws:apigateway:us-east-1:lambda:path/2015-03-31/functions/arn:aws:lambda:us-east-1:123456789012:LambdaFunction/invocations"
            },
            "AWS::StackId": "12301230123",
            "AWS::Region": "us-east-1",
            "AWS::AccountId": "406033500479",
        });
        resolver(json!({"Resources": resources()}), translator)
    }

    #[test]
    fn test_fn_getatt_basic_translation() {
        let intrinsic = json!({"Fn::GetAtt": ["RestApi", "RootResourceId"]});
        let result = set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap();
        assert_eq!(result, json!("/"));
    }

    #[test]
    fn test_fn_getatt_logical_id_translated() {
        let intrinsic = json!({"Fn::GetAtt": ["LambdaFunction", "Arn"]});
        let result = set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap();
        assert_eq!(
            result,
            json!("arn:aws:apigateway:us-east-1:lambda:path/2015-03-31/functions/arn:aws:lambda:us-east-1:123456789012:LambdaFunction/invocations")
        );
    }

    #[test]
    fn test_fn_getatt_with_fn_join() {
        let intrinsic = resources()["LambdaFunction"]["Properties"]["Uri"].clone();
        let result = set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap();
        assert_eq!(
            result,
            json!("arn:aws:apigateway:us-east-1:lambda:path/2015-03-31/functions/arn:aws:lambda:us-east-1:406033500479:function:HelloHandler2E4FBA4D/invocations")
        );
    }

    #[test]
    fn test_fn_getatt_with_lambda_function_with_function_name() {
        let intrinsic =
            resources()["ReferencingLambdaFunctionWithFunctionName"]["Properties"]["Uri"].clone();
        let result = set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap();
        assert_eq!(
            result,
            json!(
                "arn:aws:lambda:us-east-1:406033500479:function:lambda-function-with-function-name"
            )
        );
    }

    #[test]
    fn test_fn_getatt_arguments_invalid_formats() {
        let r = set_up();
        for item in [
            json!(true),
            json!(false),
            json!({}),
            json!("test"),
            json!(42),
            json!(null),
        ] {
            let name =
                format!("Fn::GetAtt must fail if the argument does not resolve to a list: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::GetAtt": item}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_getatt_invalid_number_arguments() {
        let r = set_up();
        for i in [0, 1, 3, 4, 5, 6, 7, 8, 9, 10] {
            let item = repeat(json!(""), i);
            let name =
                format!("Fn::GetAtt should fail if it doesn't have exactly 2 arguments: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::GetAtt": item}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_getatt_first_arguments_invalid() {
        let r = set_up();
        for item in [
            json!(true),
            json!(false),
            json!({}),
            json!([]),
            json!(42),
            json!(null),
        ] {
            let name = format!("Fn::GetAtt first argument must resolve to a valid string: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(
                    &json!({"Fn::GetAtt": [item, IntrinsicResolver::REF]}),
                    true,
                ),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_getatt_second_arguments_invalid() {
        let r = set_up();
        for item in [
            json!(true),
            json!(false),
            json!({}),
            json!([]),
            json!(42),
            json!(null),
        ] {
            let name = format!("Fn::GetAtt second argument must resolve to a string:{item}");
            assert_invalid(
                r.intrinsic_property_resolver(
                    &json!({"Fn::GetAtt": ["some logical Id", item]}),
                    true,
                ),
                &name,
            );
        }
    }
}

mod test_intrinsic_fn_sub_resolver {
    use super::*;

    fn set_up() -> IntrinsicResolver {
        let template = json!({
            "Resources": {"LambdaFunction": {"Type": "AWS::ApiGateway::RestApi", "Properties": {"Uri": "test"}}}
        });
        resolver(
            template,
            json!({"AWS::Region": "us-east-1", "AWS::AccountId": "123456789012"}),
        )
    }

    #[test]
    fn test_fn_sub_preserves_backslashes_in_parameter_values() {
        for value in [r"C:\project\data", r"\1", r"line\nnext", r"prefix\\suffix"] {
            let template = json!({"Parameters": {"Value": {"Type": "String", "Default": value}}});
            let r = resolver(template, json!({}));
            let result = r
                .intrinsic_property_resolver(&json!({"Fn::Sub": "prefix:${Value}:suffix"}), false)
                .unwrap();
            assert_eq!(result, json!(format!("prefix:{value}:suffix")), "{value}");
        }
    }

    #[test]
    fn test_fn_sub_preserves_backslashes_in_variable_map() {
        let result = set_up()
            .intrinsic_property_resolver(
                &json!({"Fn::Sub": ["${Path}/${AWS::Region}", {"Path": r"C:\project\data"}]}),
                false,
            )
            .unwrap();
        assert_eq!(result, json!(r"C:\project\data/us-east-1"));
    }

    #[test]
    fn test_fn_sub_basic_uri() {
        let intrinsic = json!({
            "Fn::Sub": "arn:aws:apigateway:${AWS::Region}:lambda:path/2015-03-31/functions/${LambdaFunction.Arn}/invocations"
        });
        let result = set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap();
        assert_eq!(
            result,
            json!("arn:aws:apigateway:us-east-1:lambda:path/2015-03-31/functions/arn:aws:lambda:us-east-1:123456789012:function:LambdaFunction/invocations")
        );
    }

    #[test]
    fn test_fn_sub_uri_arguments() {
        let intrinsic = json!({
            "Fn::Sub": [
                "arn:aws:apigateway:${MyItem}:lambda:path/2015-03-31/functions/${MyOtherItem}/invocations",
                {"MyItem": {"Ref": "AWS::Region"}, "MyOtherItem": "LambdaFunction.Arn"},
            ]
        });
        let result = set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap();
        assert_eq!(
            result,
            json!("arn:aws:apigateway:us-east-1:lambda:path/2015-03-31/functions/arn:aws:lambda:us-east-1:123456789012:function:LambdaFunction/invocations")
        );
    }

    #[test]
    fn test_fn_sub_arguments_invalid_formats() {
        let r = set_up();
        for item in [json!(true), json!(false), json!({}), json!(42), json!(null)] {
            let name =
                format!("Fn::Sub arguments must either resolve to a string or a list: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Sub": item}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_sub_first_argument_invalid_formats() {
        let r = set_up();
        for item in [json!(true), json!(false), json!({}), json!(42), json!(null)] {
            let name =
                format!("If Fn::Sub is a list, first argument must resolve to a string: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Sub": [item, {}]}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_sub_second_argument_invalid_formats() {
        let r = set_up();
        for item in [
            json!(true),
            json!(false),
            json!("Another str"),
            json!([]),
            json!(42),
            json!(null),
        ] {
            let name = format!(
                "If Fn::Sub is a list, second argument must resolve to a dictionary {item}"
            );
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Sub": ["some str", item]}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_sub_invalid_number_arguments() {
        let r = set_up();
        for i in [0, 2, 3, 4, 5, 6, 7, 8, 9, 10] {
            let mut args = vec![json!("test")];
            args.extend(vec![json!(""); i]);
            let name = format!("If Fn::Sub is a list, it should only have 2 arguments {i}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Sub": args}), true),
                &name,
            );
        }
    }
}

mod test_intrinsic_fn_import_value_resolver {
    use super::*;

    #[test]
    fn test_fn_import_value_unsupported() {
        assert_invalid(
            resolver(json!({}), json!({}))
                .intrinsic_property_resolver(&json!({"Fn::ImportValue": ""}), true),
            "Fn::ImportValue should be unsupported",
        );
    }
}

mod test_intrinsic_fn_equals_resolver {
    use super::*;

    fn set_up() -> IntrinsicResolver {
        resolver(
            json!({}),
            json!({"EnvironmentType": "prod", "AWS::AccountId": "123456789012"}),
        )
    }

    #[test]
    fn test_fn_equals_basic_true() {
        let intrinsic = json!({"Fn::Equals": [{"Ref": "EnvironmentType"}, "prod"]});
        assert_eq!(
            set_up()
                .intrinsic_property_resolver(&intrinsic, true)
                .unwrap(),
            json!(true)
        );
    }

    #[test]
    fn test_fn_equals_basic_false() {
        let intrinsic = json!({"Fn::Equals": [{"Ref": "EnvironmentType"}, "NotProd"]});
        assert_eq!(
            set_up()
                .intrinsic_property_resolver(&intrinsic, true)
                .unwrap(),
            json!(false)
        );
    }

    #[test]
    fn test_fn_equals_nested_true() {
        let base_1 = json!({"Fn::Equals": [{"Ref": "EnvironmentType"}, "prod"]});
        let base_2 = json!({"Fn::Equals": [{"Ref": "AWS::AccountId"}, "123456789012"]});
        let intrinsic = json!({"Fn::Equals": [base_1, base_2]});
        assert_eq!(
            set_up()
                .intrinsic_property_resolver(&intrinsic, true)
                .unwrap(),
            json!(true)
        );
    }

    #[test]
    fn test_fn_equals_nested_false() {
        let base_1 = json!({"Fn::Equals": [{"Ref": "EnvironmentType"}, "prod"]});
        let base_2 = json!({"Fn::Equals": [{"Ref": "AWS::AccountId"}, "NOT_A_VALID_ACCOUNT_ID"]});
        let intrinsic = json!({"Fn::Equals": [base_1, base_2]});
        assert_eq!(
            set_up()
                .intrinsic_property_resolver(&intrinsic, true)
                .unwrap(),
            json!(false)
        );
    }

    #[test]
    fn test_fn_equals_compares_as_strings() {
        let cases = [
            (json!("true"), json!("true"), true),
            (json!("true"), json!(true), true),
            (json!("false"), json!(false), true),
            (json!("1"), json!(1), true),
            (json!("1.5"), json!(1.5), true),
            (json!("true"), json!(false), false),
            (json!("1"), json!(2), false),
            (json!("True"), json!(true), false),
            (json!("Prod"), json!("prod"), false),
            (json!(true), json!(1), false),
            (json!(1), json!(1.0), false),
        ];
        for (parameter_value, literal, expected) in cases {
            let r = resolver(json!({}), json!({"Flag": parameter_value}));
            let result = r
                .intrinsic_property_resolver(
                    &json!({"Fn::Equals": [{"Ref": "Flag"}, literal]}),
                    true,
                )
                .unwrap();
            assert_eq!(result, json!(expected), "{parameter_value} vs {literal}");
        }
    }

    #[test]
    fn test_fn_equals_arguments_invalid_formats() {
        let r = set_up();
        for item in [
            json!(true),
            json!(false),
            json!({}),
            json!(42),
            json!(null),
            json!("test"),
        ] {
            let name = format!("Fn::Equals must have arguments that resolve to a string: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Equals": item}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_equals_invalid_number_arguments() {
        let r = set_up();
        for i in [0, 1, 3, 4, 5, 6, 7, 8, 9, 10] {
            let item = repeat(json!("t"), i);
            let name = format!("Fn::Equals must have exactly two arguments: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Equals": item}), true),
                &name,
            );
        }
    }
}

fn condition_resolver() -> IntrinsicResolver {
    let template = json!({"Conditions": {
        "TestCondition": {"Fn::Equals": [{"Ref": "EnvironmentType"}, "prod"]},
        "NotTestCondition": {"Fn::Not": [{"Condition": "TestCondition"}]},
    }});
    resolver(
        template,
        json!({"EnvironmentType": "prod", "AWS::AccountId": "123456789012"}),
    )
}

mod test_intrinsic_fn_not_resolver {
    use super::*;

    fn set_up() -> IntrinsicResolver {
        condition_resolver()
    }

    fn eval(intrinsic: Value) -> Value {
        set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap()
    }

    #[test]
    fn test_fn_not_basic_false() {
        assert_eq!(
            eval(json!({"Fn::Not": [{"Fn::Equals": [{"Ref": "EnvironmentType"}, "prod"]}]})),
            json!(false)
        );
    }

    #[test]
    fn test_fn_not_basic_true() {
        assert_eq!(
            eval(json!({"Fn::Not": [{"Fn::Equals": [{"Ref": "EnvironmentType"}, "NotProd"]}]})),
            json!(true)
        );
    }

    #[test]
    fn test_fn_not_nested_true() {
        let base_1 = json!({"Fn::Not": [{"Fn::Equals": [{"Ref": "EnvironmentType"}, "prod"]}]});
        let base_2 = json!({"Fn::Equals": [{"Ref": "AWS::AccountId"}, "123456789012"]});
        // !(True && True)
        assert_eq!(
            eval(json!({"Fn::Not": [{"Fn::Equals": [base_1, base_2]}]})),
            json!(true)
        );
    }

    #[test]
    fn test_fn_not_nested_false() {
        let base_1 = json!({"Fn::Not": [{"Fn::Equals": [{"Ref": "EnvironmentType"}, "prod"]}]});
        let base_2 =
            json!({"Fn::Not": [{"Fn::Equals": [{"Ref": "AWS::AccountId"}, "123456789012"]}]});
        assert_eq!(
            eval(json!({"Fn::Not": [{"Fn::Equals": [base_1, base_2]}]})),
            json!(false)
        );
    }

    #[test]
    fn test_fn_not_condition_false() {
        assert_eq!(
            eval(json!({"Fn::Not": [{"Condition": "TestCondition"}]})),
            json!(false)
        );
    }

    #[test]
    fn test_fn_not_condition_true() {
        assert_eq!(
            eval(json!({"Fn::Not": [{"Condition": "NotTestCondition"}]})),
            json!(true)
        );
    }

    #[test]
    fn test_fn_not_arguments_invalid_formats() {
        let r = set_up();
        for item in [
            json!(true),
            json!(false),
            json!({}),
            json!(42),
            json!(null),
            json!("test"),
        ] {
            let name = format!("Fn::Not must have an argument that resolves to a list: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Not": item}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_not_first_arguments_invalid_formats() {
        let r = set_up();
        for item in [json!({}), json!(42), json!(null), json!("test")] {
            let name = format!("Fn::Not items in the list must resolve to booleans: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Not": [item]}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_not_invalid_number_arguments() {
        let r = set_up();
        for i in [0, 2, 3, 4, 5, 6, 7, 8, 9, 10] {
            let item = repeat(json!(true), i);
            let name = format!("Fn::Not must have exactly 1 argument: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Not": item}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_not_invalid_condition() {
        assert_invalid(
            set_up().intrinsic_property_resolver(
                &json!({"Fn::Not": [{"Condition": "NOT_VALID_CONDITION"}]}),
                true,
            ),
            "Invalid Condition",
        );
    }
}

mod test_intrinsic_fn_and_resolver {
    use super::*;

    fn set_up() -> IntrinsicResolver {
        condition_resolver()
    }

    fn eval(intrinsic: Value) -> Value {
        set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap()
    }

    fn prod_fn_equals() -> Value {
        json!({"Fn::Equals": [{"Ref": "EnvironmentType"}, "prod"]})
    }

    #[test]
    fn test_fn_and_basic_true() {
        let p = prod_fn_equals();
        assert_eq!(
            eval(json!({"Fn::And": [p, {"Condition": "TestCondition"}, p]})),
            json!(true)
        );
    }

    #[test]
    fn test_fn_and_basic_false() {
        let p = prod_fn_equals();
        assert_eq!(
            eval(json!({"Fn::And": [p, {"Condition": "NotTestCondition"}, p]})),
            json!(false)
        );
    }

    #[test]
    fn test_fn_and_nested_true() {
        let p = prod_fn_equals();
        let base = json!({"Fn::And": [p, {"Condition": "TestCondition"}, p]});
        let fn_not = json!({"Fn::Not": [{"Condition": "NotTestCondition"}]});
        assert_eq!(eval(json!({"Fn::And": [base, fn_not, p]})), json!(true));
    }

    #[test]
    fn test_fn_and_nested_false() {
        let p = prod_fn_equals();
        let not_equals = json!({"Fn::Equals": [{"Ref": "EnvironmentType"}, "NOT_EQUAL"]});
        let base = json!({"Fn::And": [p, {"Condition": "NotTestCondition"}, p]});
        assert_eq!(
            eval(json!({"Fn::And": [{"Fn::Not": [base]}, not_equals]})),
            json!(false)
        );
    }

    #[test]
    fn test_fn_and_arguments_invalid_formats() {
        let r = set_up();
        for item in [
            json!(true),
            json!(false),
            json!({}),
            json!(42),
            json!(null),
            json!("test"),
        ] {
            let name = format!("Fn::And must have value that resolves to a list: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::And": item}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_and_all_arguments_bool() {
        let r = set_up();
        for item in [json!({}), json!(42), json!(null), json!("test")] {
            let name = format!("Fn:And must have all arguments that resolves to booleans {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::And": [item, item, item]}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_and_invalid_condition() {
        assert_invalid(
            set_up().intrinsic_property_resolver(
                &json!({"Fn::And": [{"Condition": "NOT_VALID_CONDITION"}]}),
                true,
            ),
            "Invalid Condition",
        );
    }
}

mod test_intrinsic_fn_or_resolver {
    use super::*;

    fn set_up() -> IntrinsicResolver {
        condition_resolver()
    }

    fn eval(intrinsic: Value) -> Value {
        set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap()
    }

    fn prod_fn_equals() -> Value {
        json!({"Fn::Equals": [{"Ref": "EnvironmentType"}, "prod"]})
    }

    fn failed_intrinsic_or() -> Value {
        let p = prod_fn_equals();
        json!({"Fn::Or": [{"Fn::Not": [p]}, {"Condition": "NotTestCondition"}, {"Fn::Not": [p]}]})
    }

    #[test]
    fn test_fn_or_basic_true() {
        let p = prod_fn_equals();
        assert_eq!(
            eval(json!({"Fn::Or": [p, {"Condition": "TestCondition"}, p]})),
            json!(true)
        );
    }

    #[test]
    fn test_fn_or_basic_single_true() {
        assert_eq!(
            eval(json!({"Fn::Or": [false, false, {"Condition": "TestCondition"}, false]})),
            json!(true)
        );
    }

    #[test]
    fn test_fn_or_basic_false() {
        assert_eq!(eval(failed_intrinsic_or()), json!(false));
    }

    #[test]
    fn test_fn_or_nested_true() {
        let p = prod_fn_equals();
        let base = json!({"Fn::Or": [p, {"Condition": "TestCondition"}, p]});
        let fn_not = json!({"Fn::Not": [{"Condition": "NotTestCondition"}]});
        assert_eq!(
            eval(json!({"Fn::Or": [failed_intrinsic_or(), base, fn_not, fn_not]})),
            json!(true)
        );
    }

    #[test]
    fn test_fn_or_nested_false() {
        let p = prod_fn_equals();
        let base = json!({"Fn::Or": [p, {"Condition": "TestCondition"}, p]});
        assert_eq!(
            eval(json!({"Fn::Or": [failed_intrinsic_or(), {"Fn::Not": [base]}]})),
            json!(false)
        );
    }

    #[test]
    fn test_fn_or_arguments_invalid_formats() {
        let r = set_up();
        for item in [
            json!(true),
            json!(false),
            json!({}),
            json!(42),
            json!(null),
            json!("test"),
        ] {
            let name = format!("Fn::Or must have an argument that resolves to a list: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Or": item}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_or_all_arguments_bool() {
        let r = set_up();
        for item in [json!({}), json!(42), json!(null), json!("test")] {
            let name = format!("Fn::Or must have all arguments resolve to booleans: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Or": [item, item, item]}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_or_invalid_condition() {
        assert_invalid(
            set_up().intrinsic_property_resolver(
                &json!({"Fn::Or": [{"Condition": "NOT_VALID_CONDITION"}]}),
                true,
            ),
            "Invalid Condition",
        );
    }
}

mod test_intrinsic_fn_if_resolver {
    use super::*;

    fn set_up() -> IntrinsicResolver {
        let template = json!({"Conditions": {
            "TestCondition": {"Fn::Equals": [{"Ref": "EnvironmentType"}, "prod"]},
            "NotTestCondition": {"Fn::Not": [{"Condition": "TestCondition"}]},
            "InvalidCondition": ["random items"],
        }});
        resolver(
            template,
            json!({"EnvironmentType": "prod", "AWS::AccountId": "123456789012"}),
        )
    }

    fn eval(intrinsic: Value) -> Value {
        set_up()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap()
    }

    #[test]
    fn test_fn_if_basic_true() {
        assert_eq!(
            eval(json!({"Fn::If": ["TestCondition", true, false]})),
            json!(true)
        );
    }

    #[test]
    fn test_fn_if_basic_false() {
        assert_eq!(
            eval(json!({"Fn::If": ["NotTestCondition", true, false]})),
            json!(false)
        );
    }

    #[test]
    fn test_nested_fn_if_true() {
        let base_1 = json!({"Fn::If": ["NotTestCondition", true, false]});
        let base_2 = json!({"Fn::If": ["TestCondition", true, false]});
        assert_eq!(
            eval(json!({"Fn::If": ["TestCondition", base_2, base_1]})),
            json!(true)
        );
    }

    #[test]
    fn test_nested_fn_if_false() {
        let base_1 = json!({"Fn::If": ["NotTestCondition", true, false]});
        let base_2 = json!({"Fn::If": ["TestCondition", true, false]});
        assert_eq!(
            eval(json!({"Fn::If": ["TestCondition", base_1, base_2]})),
            json!(false)
        );
    }

    #[test]
    fn test_fn_if_arguments_invalid_formats() {
        let r = set_up();
        for item in [
            json!(true),
            json!(false),
            json!({}),
            json!(42),
            json!(null),
            json!("test"),
        ] {
            let name = format!("Fn::If must an argument that resolves to a list: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::If": item}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_if_condition_arguments_invalid_type() {
        let r = set_up();
        for item in [
            json!(true),
            json!(false),
            json!({}),
            json!(42),
            json!(null),
            json!("test"),
            json!([]),
        ] {
            let name = format!("Fn::If must have the argument resolve to a string: {item}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::If": [item, true, false]}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_if_invalid_condition() {
        assert_invalid(
            set_up().intrinsic_property_resolver(
                &json!({"Fn::If": ["NOT_VALID_CONDITION", "test", "test"]}),
                true,
            ),
            "Invalid Condition",
        );
    }

    #[test]
    fn test_fn_if_invalid_number_arguments() {
        // Upstream exercises `Fn::Not` here, not `Fn::If`; ported as written.
        let r = set_up();
        for i in [0, 1, 3, 4, 5, 6, 7, 8, 9, 10] {
            let mut args = vec![json!("TestCondition")];
            args.extend(vec![json!(true); i]);
            let name = format!("Fn::If must have exactly 3 arguments: {i}");
            assert_invalid(
                r.intrinsic_property_resolver(&json!({"Fn::Not": args}), true),
                &name,
            );
        }
    }

    #[test]
    fn test_fn_if_condition_not_bool_fail() {
        assert_invalid(
            set_up().intrinsic_property_resolver(
                &json!({"Fn::If": ["InvalidCondition", "test", "test"]}),
                true,
            ),
            "Invalid Condition",
        );
    }
}

mod test_intrinsic_attribte_resolution {
    use super::*;

    struct Fixture {
        translator: Value,
        template: Value,
        resolver: IntrinsicResolver,
    }

    fn set_up() -> Fixture {
        let translator = json!({
            "RestApi": "NewRestApi",
            "LambdaFunction": {
                "Arn": "arn:aws:apigateway:us-east-1:lambda:path/2015-03-31/functions/arn:aws:lambda:us-east-1:123456789012:LambdaFunction/invocations"
            },
            "AWS::StackId": "12301230123",
            "AWS::Region": "us-east-1",
            "AWS::AccountId": "406033500479",
            "RestApi.Deployment": {"Ref": "RestApi"},
        });
        let template = load_test_data("inputs/test_intrinsic_template_resolution.json");
        let resolver = resolver(template.clone(), translator.clone());
        Fixture {
            translator,
            template,
            resolver,
        }
    }

    fn layer_function() -> Value {
        json!({
            "Properties": {
                "Handler": "layer-main.custom_layer_handler",
                "Runtime": "python3.9",
                "CodeUri": ".",
                "Layers": [{"Ref": "MyCustomLambdaLayer"}],
            },
            "Type": "AWS::Serverless::Function",
        })
    }

    #[test]
    fn test_basic_attribte_resolution() {
        let f = set_up();
        let resources = obj(f.template["Resources"].clone());
        let resolved = f.resolver.resolve_attribute(&resources, false).unwrap();
        let expected = json!({
            "HelloHandler2E4FBA4D": {"Properties": {"handler": "main.handle"}, "Type": "AWS::Lambda::Function"},
            "LambdaFunction": {
                "Properties": {
                    "Uri": "arn:aws:apigateway:us-east-1a:lambda:path/2015-03-31/functions/arn:aws:lambda:us-east-1:406033500479:function:HelloHandler2E4FBA4D/invocations"
                },
                "Type": "AWS::Lambda::Function",
            },
            "ReferenceLambdaLayerVersionLambdaFunction": layer_function(),
            "MyCustomLambdaLayer": {"Type": "AWS::Lambda::LayerVersion", "Properties": {"Content": "custom_layer/"}},
            "RestApi": {
                "Properties": {"Body": "YTtlO2Y7ZA==", "BodyS3Location": "https://s3location/"},
                "Type": "AWS::ApiGateway::RestApi",
            },
            "RestApiResource": {"Properties": {"PathPart": "{proxy+}", "RestApiId": "RestApi", "parentId": "/"}},
        });
        assert_eq!(Value::Object(resolved), expected);
    }

    fn broken_template(f: &Fixture) -> (Map<String, Value>, Value) {
        let mut resources = f.template["Resources"].clone();
        resources["RestApi.Deployment"]["Properties"]["BodyS3Location"] =
            json!({"Fn::FindInMap": []});
        let template = json!({
            "Mappings": f.template["Mappings"],
            "Conditions": f.template["Conditions"],
            "Resources": resources,
        });
        (obj(resources), template)
    }

    #[test]
    fn test_template_fail_errors() {
        let f = set_up();
        let (resources, template) = broken_template(&f);
        let r = resolver(template, f.translator.clone());
        match r.resolve_attribute(&resources, false) {
            Err(IntrinsicError::InvalidIntrinsic(_)) => {}
            other => panic!("Invalid Find In Map: {other:?}"),
        }
    }

    #[test]
    fn test_template_ignore_errors() {
        let f = set_up();
        let (resources, template) = broken_template(&f);
        let r = resolver(template, f.translator.clone());
        let result = r.resolve_attribute(&resources, true).unwrap();
        let expected = json!({
            "HelloHandler2E4FBA4D": {"Properties": {"handler": "main.handle"}, "Type": "AWS::Lambda::Function"},
            "ReferenceLambdaLayerVersionLambdaFunction": layer_function(),
            "MyCustomLambdaLayer": {"Type": "AWS::Lambda::LayerVersion", "Properties": {"Content": "custom_layer/"}},
            "LambdaFunction": {
                "Properties": {
                    "Uri": "arn:aws:apigateway:us-east-1a:lambda:path/2015-03-31/functions/arn:aws:lambda:us-east-1:406033500479:function:HelloHandler2E4FBA4D/invocations"
                },
                "Type": "AWS::Lambda::Function",
            },
            "RestApi": {
                "Properties": {"Body": "YTtlO2Y7ZA==", "BodyS3Location": {"Fn::FindInMap": []}},
                "Type": "AWS::ApiGateway::RestApi",
            },
            "RestApiResource": {"Properties": {"PathPart": "{proxy+}", "RestApiId": "RestApi", "parentId": "/"}},
        });
        assert_eq!(expected, Value::Object(result));
    }
}

mod test_resolve_template {
    use super::*;

    fn resolve(template: Value, translator: Value) -> Value {
        resolver(template, translator)
            .resolve_template(false)
            .unwrap()
    }

    #[test]
    fn test_parameter_not_resolved() {
        let template = json!({
            "Parameters": {"TestStageName": {"Default": "test", "Type": "string"}},
            "Resources": {
                "Test": {"Type": "AWS::ApiGateway::RestApi", "Parameters": {"StageName": {"Ref": "TestStageName"}}}
            },
        });
        let expected = json!({
            "Parameters": {"TestStageName": {"Default": "test", "Type": "string"}},
            "Resources": {"Test": {"Type": "AWS::ApiGateway::RestApi", "Parameters": {"StageName": "test"}}},
        });
        assert_eq!(resolve(template, json!({})), expected);
    }

    #[test]
    fn test_mappings_directory_resolved() {
        let template = json!({
            "Mappings": {"TestStageName": {"TestKey": {"key": "StageName"}}},
            "Resources": {
                "Test": {
                    "Type": "AWS::ApiGateway::RestApi",
                    "Parameters": {"StageName": {"Fn::FindInMap": ["TestStageName", "TestKey", "key"]}},
                }
            },
        });
        let expected = json!({
            "Mappings": {"TestStageName": {"TestKey": {"key": "StageName"}}},
            "Resources": {"Test": {"Type": "AWS::ApiGateway::RestApi", "Parameters": {"StageName": "StageName"}}},
        });
        assert_eq!(resolve(template, json!({})), expected);
    }

    #[test]
    fn test_output_resolved() {
        let template = json!({
            "Parameters": {"StageRef": {"Default": "StageName"}},
            "Outputs": {"TestStageName": {"Ref": "Test"}, "ParameterRef": {"Ref": "StageRef"}},
            "Resources": {
                "Test": {"Type": "AWS::ApiGateway::RestApi", "Parameters": {"StageName": {"Ref": "StageRef"}}}
            },
        });
        let expected = json!({
            "Parameters": {"StageRef": {"Default": "StageName"}},
            "Resources": {"Test": {"Type": "AWS::ApiGateway::RestApi", "Parameters": {"StageName": "StageName"}}},
            "Outputs": {"TestStageName": "Test", "ParameterRef": "StageName"},
        });
        assert_eq!(resolve(template, json!({})), expected);
    }

    #[test]
    fn test_output_name_collides_with_comma_delimited_list_parameter() {
        let template = json!({
            "Parameters": {"AppName": {"Type": "CommaDelimitedList", "Default": "hello, world"}},
            "Resources": {
                "MyFunction": {
                    "Type": "AWS::Serverless::Function",
                    "Properties": {"Runtime": "python3.12", "Handler": "index.handler"},
                }
            },
            "Outputs": {"AppName": {"Value": {"Ref": "AppName"}}},
        });
        let processed = resolve(template, json!({"AppName": "hello, world"}));
        assert!(processed["Outputs"].get("AppName").is_some());
        assert_eq!(
            processed["Outputs"]["AppName"],
            json!({"Value": ["hello", "world"]})
        );
    }

    #[test]
    fn test_resource_name_collides_with_comma_delimited_list_parameter() {
        let template = json!({
            "Parameters": {"VpcSubnetIds": {"Type": "CommaDelimitedList", "Default": "subnet-a, subnet-b"}},
            "Resources": {
                "VpcSubnetIds": {
                    "Type": "AWS::SSM::Parameter",
                    "Properties": {"Type": "StringList", "Value": {"Ref": "VpcSubnetIds"}},
                }
            },
        });
        let processed = resolve(template, json!({"VpcSubnetIds": "subnet-a, subnet-b"}));
        assert!(processed["Resources"].get("VpcSubnetIds").is_some());
    }

    #[test]
    fn test_resource_logical_id_renaming_still_works() {
        let template = json!({
            "Resources": {"OldName": {"Type": "AWS::ApiGateway::RestApi", "Properties": {"Name": "api"}}}
        });
        let processed = resolve(template, json!({"OldName": "NewName"}));
        assert!(processed["Resources"].get("NewName").is_some());
        assert!(processed["Resources"].get("OldName").is_none());
    }

    #[test]
    fn test_intrinsic_sample_inputs_outputs() {
        for (input, output) in [
            (
                "inputs/test_intrinsic_template_resolution.json",
                "outputs/output_test_intrinsic_template_resolution.json",
            ),
            (
                "inputs/test_layers_resolution.json",
                "outputs/outputs_test_layers_resolution.json",
            ),
            (
                "inputs/test_methods_resource_resolution.json",
                "outputs/outputs_methods_resource_resolution.json",
            ),
        ] {
            let input_template = load_test_data(input);
            // `patch.dict("os.environ", {"AWS_REGION": ""})` is the `table()` default.
            let processed = resolve(input_template, json!({}));
            let expected = load_test_data(output);
            assert_eq!(processed, expected, "{input}");
        }
    }
}

mod test_intrinsic_resolver_initialization {
    use super::*;
    use sam_providers::intrinsics::IntrinsicHandler;
    use std::collections::HashMap;

    fn lambda_func() -> IntrinsicHandler {
        Arc::new(|_, _, _| Ok(json!(true)))
    }

    #[test]
    fn test_conditional_key_function_map() {
        let mut resolver = IntrinsicResolver::new(&Value::Null, SymbolTable::default());
        let func = lambda_func();
        resolver.set_conditional_function_map(HashMap::from([("key".to_string(), func.clone())]));
        assert!(Arc::ptr_eq(
            &resolver.conditional_key_function_map["key"],
            &func
        ));
    }

    #[test]
    fn test_set_intrinsic_key_function_map() {
        let mut resolver = IntrinsicResolver::new(&Value::Null, SymbolTable::default());
        let func = lambda_func();
        resolver.set_intrinsic_key_function_map(HashMap::from([("key".to_string(), func.clone())]));
        assert!(Arc::ptr_eq(
            &resolver.intrinsic_key_function_map["key"],
            &func
        ));
    }
}

// ---------------------------------------------------------------------------------------
// test_intrinsics_symbol_table.py

mod test_intrinsics_symbol_table_pseudo_properties {
    use super::*;

    fn set_up() -> SymbolTable {
        table(&json!({}), json!({}))
    }

    #[test]
    fn test_handle_account_id_default() {
        assert_eq!(SymbolTable::handle_pseudo_account_id(), "123456789012");
    }

    #[test]
    fn test_pseudo_partition() {
        assert_eq!(set_up().handle_pseudo_partition(), "aws");
    }

    #[test]
    fn test_pseudo_partition_gov() {
        let t = set_up().with_env_region(Some("us-west-gov-1"));
        assert_eq!(t.handle_pseudo_partition(), "aws-us-gov");
    }

    #[test]
    fn test_pseudo_partition_china() {
        let t = set_up().with_env_region(Some("cn-west-1"));
        assert_eq!(t.handle_pseudo_partition(), "aws-cn");
    }

    #[test]
    fn test_pseudo_region_environ() {
        let t = set_up().with_env_region(Some("mytemp"));
        assert_eq!(t.handle_pseudo_region(), "mytemp");
    }

    #[test]
    fn test_pseudo_default_region() {
        let t = set_up().with_env_region(None);
        assert_eq!(t.handle_pseudo_region(), "us-east-1");
    }

    #[test]
    fn test_pseudo_no_value() {
        assert!(SymbolTable::handle_pseudo_no_value().is_null());
    }

    #[test]
    fn test_pseudo_url_prefix_default() {
        assert_eq!(set_up().handle_pseudo_url_prefix(), "amazonaws.com");
    }

    #[test]
    fn test_pseudo_url_prefix_china() {
        let t = set_up().with_env_region(Some("cn-west-1"));
        assert_eq!(t.handle_pseudo_url_prefix(), "amazonaws.com.cn");
    }

    #[test]
    fn test_get_availability_zone() {
        let res = SymbolTable::get_availability_zone("us-east-1").unwrap();
        assert!(res.contains(&"us-east-1a"));
    }

    #[test]
    fn test_handle_pseudo_account_id() {
        assert_eq!(SymbolTable::handle_pseudo_account_id(), "123456789012");
    }

    #[test]
    fn test_handle_pseudo_stack_name() {
        assert_eq!(SymbolTable::handle_pseudo_stack_name(), "local");
    }

    #[test]
    fn test_handle_pseudo_stack_id() {
        assert_eq!(
            SymbolTable::handle_pseudo_stack_id(),
            "arn:aws:cloudformation:us-east-1:123456789012:stack/local/51af3dc0-da77-11e4-872e-1234567db123"
        );
    }
}

mod test_symbol_resolution {
    use super::*;
    use sam_providers::intrinsics::SymbolResolver;
    use std::collections::HashMap;

    const REF: &str = IntrinsicResolver::REF;

    #[test]
    fn test_parameter_symbols() {
        let template = json!({"Resources": {}, "Parameters": {"Test": {"Default": "data"}}});
        let t = table(&template, json!({}));
        assert_eq!(
            t.resolve_symbols("Test", REF, false).unwrap(),
            json!("data")
        );
    }

    #[test]
    fn test_parameter_symbols_for_empty_string() {
        let template = json!({"Resources": {}, "Parameters": {"Test": {"Default": ""}}});
        let t = table(&template, json!({}));
        assert_eq!(t.resolve_symbols("Test", REF, false).unwrap(), json!(""));
    }

    #[test]
    fn test_default_type_resolver_function() {
        let template = json!({"Resources": {"MyApi": {"Type": "AWS::ApiGateway::RestApi"}}});
        let default_type_resolver = HashMap::from([(
            "AWS::ApiGateway::RestApi".to_string(),
            HashMap::from([(
                "RootResourceId".to_string(),
                SymbolResolver::func(|_, logical_id| Ok(json!(logical_id))),
            )]),
        )]);
        let t = table(&template, json!({})).with_default_type_resolver(default_type_resolver);
        assert_eq!(
            t.resolve_symbols("MyApi", "RootResourceId", false).unwrap(),
            json!("MyApi")
        );
    }

    #[test]
    fn test_default_type_resolver_function_alias() {
        let template = json!({
            "Resources": {
                "TestFunction17441592": {"Type": "AWS::Lambda::Function"},
                "TestFunctionAlias31D71541": {
                    "Type": "AWS::Lambda::Alias",
                    "Properties": {"FunctionName": {"Ref": "TestFunction17441592"}},
                },
            }
        });
        let t = table(&template, json!({}));
        assert_eq!(
            t.resolve_symbols("TestFunctionAlias31D71541", "Ref", false)
                .unwrap(),
            json!("arn:aws:lambda:us-east-1:123456789012:function:TestFunction17441592")
        );
    }

    #[test]
    fn test_custom_attribute_resolver() {
        let template = json!({"Resources": {"MyApi": {"Type": "AWS::ApiGateway::RestApi"}}});
        let common = HashMap::from([("Arn".to_string(), SymbolResolver::Value(json!("test")))]);
        let t = table(&template, json!({})).with_common_attribute_resolver(common);
        assert_eq!(
            t.resolve_symbols("MyApi", "Arn", false).unwrap(),
            json!("test")
        );
    }

    #[test]
    fn test_unknown_symbol_translation() {
        let t = table(&json!({}), json!({}));
        assert_eq!(t.get_translation("UNKNOWN MAP", REF), None);
    }

    #[test]
    fn test_comma_delimited_list() {
        for target in [
            json!(["my-origin.com", "my-second-origin.com"]),
            json!("my-origin.com, my-second-origin.com"),
        ] {
            let template = json!({
                "Parameters": {"Test": {"Default": "my-origin.com,my-second-origin.com", "Type": "CommaDelimitedList"}},
            });
            let t = table(&template, json!({"Test": target}));
            assert_eq!(
                t.get_translation("Test", REF),
                Some(json!(["my-origin.com", "my-second-origin.com"])),
                "{target}"
            );
        }
    }

    #[test]
    fn test_basic_symbol_translation() {
        let t = table(&json!({}), json!({"item": "test"}));
        assert_eq!(t.get_translation("item", REF), Some(json!("test")));
    }

    #[test]
    fn test_basic_unknown_translated_string_translation() {
        let t = table(&json!({}), json!({"item": "test"}));
        assert_eq!(t.get_translation("item", "RootResourceId"), None);
    }

    #[test]
    fn test_arn_resolver_default_service_name() {
        let t = SymbolTable::default().with_env_region(None);
        assert_eq!(
            t.arn_resolver("test"),
            "arn:aws:lambda:us-east-1:123456789012:function:test"
        );
    }

    #[test]
    fn test_arn_resolver_lambda() {
        let t = SymbolTable::default().with_env_region(None);
        assert_eq!(
            t.arn_resolver_for_service("test", "lambda"),
            "arn:aws:lambda:us-east-1:123456789012:function:test"
        );
    }

    #[test]
    fn test_arn_resolver_sns() {
        let t = SymbolTable::default().with_env_region(None);
        assert_eq!(
            t.arn_resolver_for_service("test", "sns"),
            "arn:aws:sns:us-east-1:123456789012:test"
        );
    }

    #[test]
    fn test_arn_resolver_lambda_with_function_name() {
        let template = json!({"Resources": {"LambdaFunction": {"Properties": {"FunctionName": "function-name-override"}}}});
        let t = table(&template, json!({}));
        assert_eq!(
            t.arn_resolver_for_service("LambdaFunction", "lambda"),
            "arn:aws:lambda:us-east-1:123456789012:function:function-name-override"
        );
    }

    #[test]
    fn test_resolver_ignore_errors() {
        let t = SymbolTable::default().with_env_region(None);
        assert_eq!(
            t.resolve_symbols("UNKNOWN", "SOME UNKNOWN RESOURCE PROPERTY", true)
                .unwrap(),
            json!("$UNKNOWN.SOME UNKNOWN RESOURCE PROPERTY")
        );
    }

    #[test]
    fn test_symbol_resolver_unknown_fail() {
        let t = SymbolTable::default().with_env_region(None);
        match t.resolve_symbols("UNKNOWN", "SOME UNKNOWN RESOURCE PROPERTY", false) {
            Err(IntrinsicError::InvalidSymbol(_)) => {}
            other => panic!("expected InvalidSymbol, got {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------------------
// Not upstream: the exact exception texts (upstream only asserts the exception type).

mod error_messages {
    use super::*;

    fn message(intrinsic: Value) -> String {
        condition_resolver()
            .intrinsic_property_resolver(&intrinsic, true)
            .unwrap_err()
            .message()
            .to_string()
    }

    #[test]
    fn upstream_message_text() {
        let cases = [
            (
                json!({"Fn::Join": 42}),
                "The  argument to Fn::Join must resolve to a <class 'list'> type",
            ),
            (
                json!({"Fn::Join": [1, []]}),
                "The first argument to Fn::Join must resolve to a <class 'str'> type",
            ),
            (
                json!({"Fn::Join": ["", 1]}),
                "The list of values in Fn::Join after the delimiter must be a list",
            ),
            (
                json!({"Fn::Join": null}),
                "Missing Intrinsic property in Fn::Join",
            ),
            (
                json!({"Fn::Join": ["", [null]]}),
                "Missing Intrinsic property in template",
            ),
            (
                json!({"Fn::GetAtt": [""]}),
                "The arguments to Fn::GetAtt must have 2 arguments instead of 1 arguments",
            ),
            (
                json!({"Fn::Select": [true, [0]]}),
                "The  argument to Fn::Select must resolve to a <class 'int'> type",
            ),
            (
                json!({"Fn::Select": [3, [0]]}),
                "The index of Fn::Select resolved properties must be within the range",
            ),
            (
                json!({"Fn::FindInMap": ["Nope", "a", "b"]}),
                "The MapName is missing in the Mappings dictionary in Fn::FindInMap  for Nope",
            ),
            (
                json!({"Fn::GetAZs": "mars-1"}),
                "Invalid region string passed in to Fn::GetAZs",
            ),
            (
                json!({"Fn::ImportValue": "x"}),
                "Fn::ImportValue is currently not supported by IntrinsicResolver",
            ),
            (
                json!({"Fn::If": ["Missing", 1, 2]}),
                "The condition is missing in the Conditions dictionary for Fn::If",
            ),
            (
                json!({"Fn::Not": ["x"]}),
                "The result of Fn::Not must evaluate to bool",
            ),
            (
                json!({"Fn::Not": [{"Condition": "Missing"}]}),
                "The first argument to Fn::Not is missing from the intrinsic function",
            ),
            (
                json!({"Fn::And": [{"Condition": "Missing"}]}),
                "The 0 th  argument to Fn::And is missing from the intrinsic function",
            ),
            (
                json!({"Fn::Or": [false, {"Condition": "Missing"}]}),
                "The first  argument to Fn::Or is missing from the intrinsic function",
            ),
            (
                json!({"Fn::Sub": 1}),
                "The arguments to a Fn::Sub must be a list or a string",
            ),
            (
                json!({"Fn::Transform": {"Name": "Nope"}}),
                "The type Nope is not currently supported in Fn::Transform",
            ),
        ];
        for (intrinsic, expected) in cases {
            assert_eq!(message(intrinsic.clone()), expected, "{intrinsic}");
        }
    }

    #[test]
    fn resolve_attribute_wraps_the_message() {
        let template = json!({"Outputs": {"Out": {"Fn::Join": 42}}});
        let err = resolver(template, json!({}))
            .resolve_template(false)
            .unwrap_err();
        assert_eq!(
            err.message(),
            "Exception with property of Out.: (\"The  argument to Fn::Join must resolve to a <class 'list'> type\",)"
        );
    }

    #[test]
    fn symbol_table_message() {
        let err = SymbolTable::default()
            .resolve_symbols("X", "Y", false)
            .unwrap_err();
        assert_eq!(
            err.message(),
            "The X.Y is not supported in the logical_id_translator, default_type_resolver, or the \
             attribute_resolver. It is also not a supported pseudo function"
        );
    }
}

mod convenience {
    use super::*;
    use sam_providers::intrinsics::resolve_template;

    #[test]
    fn resolve_template_uses_parameter_values_as_translator() {
        let template = json!({
            "Parameters": {"Stage": {"Type": "String", "Default": "dev"}},
            "Resources": {"Fn": {"Type": "AWS::Serverless::Function", "Properties": {
                "Name": {"Fn::Sub": "${AWS::Region}-${Stage}"},
                "Bad": {"Fn::Select": [9, []]},
            }}},
        });
        let mut params = SymbolTable::default_pseudo_params();
        params.insert("Stage".into(), json!("prod"));
        let resolved = resolve_template(&template, &params, true);
        assert_eq!(
            resolved["Resources"]["Fn"]["Properties"]["Name"],
            json!("us-east-1-prod")
        );
        assert_eq!(
            resolved["Resources"]["Fn"]["Properties"]["Bad"],
            json!({"Fn::Select": [9, []]})
        );
    }
}

// Not upstream: outputs checked against the Python implementation.
mod python_semantics {
    use super::*;
    use sam_providers::intrinsics::pystr::py_str;

    #[test]
    fn fn_sub_unknown_attributes_and_no_value() {
        let r = condition_resolver();
        let result = r
            .intrinsic_property_resolver(
                &json!({"Fn::Sub": ["${A}-${B.c}-${AWS::NoValue}-${}", {"A": "x.y"}]}),
                true,
            )
            .unwrap();
        assert_eq!(result, json!("$x.y-$B.c-None-"));
    }

    #[test]
    fn str_of_containers() {
        assert_eq!(
            py_str(&json!({"a": [1, 1.5, null, true, "it's"]})),
            r#"{'a': [1, 1.5, None, True, "it's"]}"#
        );
    }
}
