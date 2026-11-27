//! The m2 fake's static file server, for `sam init --location http://…/x.zip` (cookiecutter
//! downloads the zip with `requests`): `GET /m2-static<abs path>` answers the file at that
//! path, but only inside a case work dir (`…/m2-*/sandbox/case/…`), never anything else on
//! the host. A case passes `<FAKE>/m2-static<CASE>/file.zip` in its args.

use super::*;

pub(super) const PREFIX: &str = "/m2-static/";

/// `Some(path)` when `p` resolves to a regular file inside an m2 case work dir.
fn case_file(p: &str) -> Option<std::path::PathBuf> {
    let raw = std::path::Path::new(p);
    if raw
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    let canon = std::fs::canonicalize(raw).ok()?;
    let inside = canon.ancestors().any(|a| {
        a.file_name().is_some_and(|n| n == "case")
            && a.parent()
                .and_then(|s| s.file_name())
                .is_some_and(|n| n == "sandbox")
            && a.parent()
                .and_then(|s| s.parent())
                .and_then(|m| m.file_name())
                .is_some_and(|n| n.to_string_lossy().starts_with("m2-"))
    });
    (inside && canon.is_file()).then_some(canon)
}

pub(super) fn handle(req: &Request) -> Response {
    let rel = &req.path[PREFIX.len() - 1..];
    let path = url_decode(rel);
    match (req.method.as_str(), case_file(&path)) {
        ("GET", Some(f)) => match std::fs::read(&f) {
            Ok(body) => (
                200,
                vec![("Content-Type".into(), "application/zip".into())],
                body,
            ),
            Err(_) => (500, Vec::new(), b"m2 fake: read failed".to_vec()),
        },
        _ => (
            404,
            vec![("Content-Type".into(), "text/plain".into())],
            b"Not Found".to_vec(),
        ),
    }
}
