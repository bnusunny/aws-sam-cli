//! The m2 fake's `apigateway` service (restJson; v1 and v2 share the signing name).
//! State: case.json `seed.apigateway`:
//! `{"stages": {"<api id>": ["Prod", ...]}}`. `GET /restapis/{id}/stages` (v1) and
//! `GET /v2/apis/{id}/stages` (v2) list them; an unknown API is a 404 `NotFoundException`.
//! `{"v2_stages": {"<api id>": {"<stage>": {...}}}}` answers v2 `GetStage`.
//!
//! `sam sync`'s API flows (W6): v1 `PutRestApi`, `CreateDeployment` (ids `m2dep1`, ...),
//! `GetStage` / `UpdateStage` (`deploymentId`, `m2dep` until patched), the two stage cache
//! flushes and `DeleteDeployment`; v2 `ReimportApi`. An API not under `stages` is a 404.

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
    if let Some(r) = sync_op(req, &parts, state) {
        return r;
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

/// `sam sync`'s REST / HTTP API calls; `None` for anything else.
fn sync_op(req: &Request, parts: &[&str], state: &mut Value) -> Option<Response> {
    let api = match parts {
        ["restapis", id, ..] | ["v2", "apis", id, ..] if parts.len() > 2 || req.method == "PUT" => {
            *id
        }
        _ => return None,
    };
    let known = state["stages"].get(api).is_some();
    let missing = || {
        rest_json_err(
            404,
            "NotFoundException",
            &format!("Invalid API identifier specified {ACCOUNT}:{api}"),
        )
    };
    let stage_dep = |state: &Value, stage: &str| {
        state["deployments"][api][stage]
            .as_str()
            .unwrap_or("m2dep")
            .to_owned()
    };
    Some(match (req.method.as_str(), parts) {
        ("PUT", ["restapis", _]) if known => json_ok(200, &json!({"id": api, "name": api})),
        ("PUT", ["v2", "apis", _]) if known => json_ok(
            201,
            &json!({"apiId": api, "name": api, "protocolType": "HTTP"}),
        ),
        ("POST", ["restapis", _, "deployments"]) if known => {
            let n = state["deployment_count"].as_u64().unwrap_or(0) + 1;
            state["deployment_count"] = json!(n);
            json_ok(
                201,
                &json!({"id": format!("m2dep{n}"), "description": "Created by SAM Sync"}),
            )
        }
        ("GET", ["restapis", _, "stages", stage]) if known => json_ok(
            200,
            &json!({"stageName": stage, "deploymentId": stage_dep(state, stage)}),
        ),
        ("PATCH", ["restapis", _, "stages", stage]) if known => {
            let body = body_json(req);
            let dep = body["patchOperations"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|op| op["path"] == "/deploymentId")
                .and_then(|op| op["value"].as_str())
                .unwrap_or("")
                .to_owned();
            if !state["deployments"][api].is_object() {
                state["deployments"][api] = json!({});
            }
            state["deployments"][api][*stage] = json!(dep);
            json_ok(200, &json!({"stageName": stage, "deploymentId": dep}))
        }
        ("DELETE", ["restapis", _, "stages", _, "cache", "data" | "authorizers"]) if known => {
            (202, Vec::new(), Vec::new())
        }
        ("DELETE", ["restapis", _, "deployments", _]) if known => (202, Vec::new(), Vec::new()),
        ("GET", ["restapis", _, "stages"] | ["v2", "apis", _, "stages", ..]) => return None,
        _ if !known => missing(),
        _ => return None,
    })
}
