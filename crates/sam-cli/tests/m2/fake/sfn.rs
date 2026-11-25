//! The m2 fake's `sfn` service (awsJson (X-Amz-Target)). State: case.json `seed` for this service.

use super::*;

pub(super) fn handle(req: &Request, _state: &mut Value) -> Response {
    rest_json_err(
        400,
        "UnknownOperationException",
        &format!(
            "m2 fake: unsupported sfn request {} {}",
            req.method, req.path
        ),
    )
}
