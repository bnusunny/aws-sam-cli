//! The m2 fake's `lambda` service (restJson). State: case.json `seed` for this service.

use super::*;

pub(super) fn handle(req: &Request, _state: &mut Value) -> Response {
    rest_json_err(
        400,
        "UnknownOperationException",
        &format!(
            "m2 fake: unsupported lambda request {} {}",
            req.method, req.path
        ),
    )
}
