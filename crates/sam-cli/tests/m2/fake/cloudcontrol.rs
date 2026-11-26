//! The m2 fake's `cloudcontrolapi` service (awsJson 1.0, `CloudApiService.<Op>`).
//! State: case.json `seed.cloudcontrolapi`:
//! `{"resources": {"<TypeName>": {"<Identifier>": {<properties>}}}}`. `GetResource` returns
//! the properties as the JSON string Cloud Control sends; an unknown resource is a
//! `ResourceNotFoundException`.

use super::*;

pub(super) fn handle(req: &Request, state: &mut Value) -> Response {
    let op = target_op(req);
    let body = body_json(req);
    match op.as_str() {
        "GetResource" => {
            let ty = body["TypeName"].as_str().unwrap_or("");
            let id = body["Identifier"].as_str().unwrap_or("");
            match state["resources"][ty].get(id) {
                Some(props) => json_ok(
                    200,
                    &json!({
                        "TypeName": ty,
                        "ResourceDescription": {"Identifier": id, "Properties": props.to_string()},
                    }),
                ),
                None => aws_json_err(
                    400,
                    "ResourceNotFoundException",
                    &format!("{ty} Handler returned status FAILED: The resource you requested does not exist. (HandlerErrorCode: NotFound)"),
                ),
            }
        }
        _ => aws_json_err(
            400,
            "UnknownOperationException",
            &format!("m2 fake: unsupported cloudcontrol operation {op}"),
        ),
    }
}
