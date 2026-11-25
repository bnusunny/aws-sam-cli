//! The m2 fake's `lambda` service (restJson). State: case.json `seed` for this service.

use super::*;

#[path = "lambda_invoke.rs"]
mod lambda_invoke;

pub(super) fn handle(req: &Request, _state: &mut Value) -> Response {
    if let Some(r) = lambda_invoke::handle(req, _state) {
        return r;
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
