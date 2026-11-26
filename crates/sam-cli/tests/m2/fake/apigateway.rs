//! The m2 fake's `apigateway` service (restJson; v1 and v2 share the signing name).
//! State: case.json `seed.apigateway`:
//! `{"stages": {"<api id>": ["Prod", ...]}}`. `GET /restapis/{id}/stages` (v1) and
//! `GET /v2/apis/{id}/stages` (v2) list them; an unknown API is a 404 `NotFoundException`.
//! `{"v2_stages": {"<api id>": {"<stage>": {...}}}}` answers v2 `GetStage`.

use super::*;

pub(super) fn handle(req: &Request, state: &mut Value) -> Response {
    let path = url_decode(&req.path);
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    // v2 `GetStage`: `seed.apigateway.v2_stages.<api id>.<stage>` is the stage body
    // (`accessLogSettings`, ...).
    if let ("GET", ["v2", "apis", id, "stages", name]) = (req.method.as_str(), parts.as_slice()) {
        return match state["v2_stages"][*id].get(*name) {
            Some(s) => {
                let mut s = s.clone();
                s["stageName"] = json!(name);
                json_ok(200, &s)
            }
            None => rest_json_err(
                404,
                "NotFoundException",
                "Invalid stage identifier specified",
            ),
        };
    }
    let (api, v2) = match (req.method.as_str(), parts.as_slice()) {
        ("GET", ["restapis", id, "stages"]) => (*id, false),
        ("GET", ["v2", "apis", id, "stages"]) => (*id, true),
        _ => {
            return rest_json_err(
                400,
                "UnknownOperationException",
                &format!(
                    "m2 fake: unsupported apigateway request {} {}",
                    req.method, req.path
                ),
            )
        }
    };
    let Some(stages) = state["stages"][api].as_array() else {
        return rest_json_err(
            404,
            "NotFoundException",
            &format!("Invalid API identifier specified {ACCOUNT}:{api}"),
        );
    };
    let names: Vec<&str> = stages.iter().filter_map(Value::as_str).collect();
    if v2 {
        let items: Vec<Value> = names
            .iter()
            .map(|n| json!({"stageName": n, "autoDeploy": true}))
            .collect();
        json_ok(200, &json!({"items": items}))
    } else {
        let items: Vec<Value> = names
            .iter()
            .map(|n| json!({"stageName": n, "deploymentId": "m2dep"}))
            .collect();
        json_ok(200, &json!({"item": items}))
    }
}
