//! The m2 fake's `lambda` service (restJson). State: case.json `seed` for this service.

use super::*;

#[path = "lambda_durable.rs"]
mod lambda_durable;

pub(super) fn handle(req: &Request, _state: &mut Value) -> Response {
    if req.path.starts_with("/2025-12-01/") {
        return lambda_durable::handle(req, _state);
    }
    rest_json_err(
        400,
        "UnknownOperationException",
        &format!(
            "m2 fake: unsupported lambda request {} {}",
            req.method, req.path
        ),
    )
}
