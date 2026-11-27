//! The m2 fake's `lambda` service (restJson). State: case.json `seed` for this service.

use super::*;

#[path = "lambda_durable.rs"]
mod lambda_durable;
#[path = "lambda_invoke.rs"]
mod lambda_invoke;
#[path = "lambda_layers.rs"]
pub(super) mod lambda_layers;
#[path = "lambda_sync.rs"]
pub(super) mod lambda_sync;

pub(super) fn handle(req: &Request, state: &mut Value) -> Response {
    if req.path.starts_with("/2025-12-01/") {
        return lambda_durable::handle(req, state);
    }
    if let Some(r) = lambda_sync::handle(req, state) {
        return r;
    }
    if let Some(r) = lambda_invoke::handle(req, state) {
        return r;
    }
    if let Some(r) = lambda_layers::handle(req, state) {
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
