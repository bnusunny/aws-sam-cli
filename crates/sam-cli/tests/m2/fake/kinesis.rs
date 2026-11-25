//! The m2 fake's `kinesis` service (restJson). State: case.json `seed` for this service.

use super::*;

pub(super) fn handle(req: &Request, _state: &mut Value) -> Response {
    rest_json_err(
        400,
        "UnknownOperationException",
        &format!(
            "m2 fake: unsupported kinesis request {} {}",
            req.method, req.path
        ),
    )
}
