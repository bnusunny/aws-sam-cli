//! The m2 fake's Lambda `GetLayerVersion` (`sam local` downloads layers referenced by ARN)
//! and the unsigned download of the layer zip it points at.
//!
//! State (case.json `seed.lambda`):
//! `{"layers": {"<layer ARN without version>": {"<version>": {"files": {"path": "text"}}}}}`.
//! `Content.Location` is `http://127.0.0.1:<fake port>/m2-layer-zips/<version>/<url-encoded
//! layer ARN>`, a zip of `files` built on each download: both sides fetch it from this fake,
//! never from S3.

use std::io::Write as _;

use super::super::*;

const ZIPS: &str = "/m2-layer-zips/";

/// `GET /2018-10-31/layers/<LayerName>/versions/<n>`; `None` for anything else.
pub(crate) fn handle(req: &Request, state: &mut Value) -> Option<Response> {
    let path = url_decode(&req.path);
    let rest = path.strip_prefix("/2018-10-31/layers/")?;
    let (name, version) = rest.rsplit_once("/versions/")?;
    if req.method != "GET" {
        return None;
    }
    let arn = layer_arn(name);
    let Some(layer) = state["layers"][&arn].get(version) else {
        return Some(rest_json_err(
            404,
            "ResourceNotFoundException",
            &format!("Layer version {arn}:{version} does not exist."),
        ));
    };
    let zip = build_zip(layer);
    // The Location always names this fake on loopback (never a host the client chose).
    let port = req
        .header("host")
        .and_then(|h| h.strip_prefix("127.0.0.1:"))
        .filter(|p| p.parse::<u16>().is_ok());
    let Some(port) = port else {
        return Some(rest_json_err(
            500,
            "ServiceException",
            "m2 fake: GetLayerVersion must be called on 127.0.0.1:<port>",
        ));
    };
    let location = format!(
        "http://127.0.0.1:{port}{ZIPS}{version}/{}",
        url_encode(&arn)
    );
    Some(json_ok(
        200,
        &json!({
            "Content": {"Location": location, "CodeSize": zip.len()},
            "LayerArn": arn,
            "LayerVersionArn": format!("{arn}:{version}"),
            "Version": version.parse::<i64>().unwrap_or(0),
        }),
    ))
}

/// The unsigned `GET` of a `Content.Location`; `None` when the path is not one.
pub(crate) fn download(req: &Request, state: &Value) -> Option<Response> {
    let rest = req.path.strip_prefix(ZIPS)?;
    let (version, arn) = rest.split_once('/')?;
    let arn = url_decode(arn);
    Some(match state["layers"][&arn].get(version) {
        Some(layer) => (
            200,
            vec![("Content-Type".into(), "application/zip".into())],
            build_zip(layer),
        ),
        None => (404, vec![], Vec::new()),
    })
}

/// A layer name or ARN as `GetLayerVersion` takes it, as the full layer ARN.
fn layer_arn(name: &str) -> String {
    if name.starts_with("arn:") {
        name.to_owned()
    } else {
        format!("arn:aws:lambda:us-east-1:{ACCOUNT}:layer:{name}")
    }
}

fn build_zip(layer: &Value) -> Vec<u8> {
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(0o644)
        .last_modified_time(zip::DateTime::default());
    for (path, text) in layer["files"].as_object().into_iter().flatten() {
        let _ = w.start_file(path.as_str(), opts);
        let _ = w.write_all(text.as_str().unwrap_or("").as_bytes());
    }
    w.finish().map(|c| c.into_inner()).unwrap_or_default()
}

fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}
