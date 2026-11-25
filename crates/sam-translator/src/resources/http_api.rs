//! `AWS::Serverless::HttpApi` (upstream `SamHttpApi`, `model/api/http_api_generator.py`).
//!
//! Not ported yet: an empty property table makes `from_dict` report NotImplemented.

use crate::error::{Error, TResult};
use crate::model::{CfnResource, Parsed};
use crate::resources::ResourceKind;
use crate::translator::Ctx;

fn translate(p: &mut Parsed, _: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    Err(Error::NotImplemented(format!(
        "resource type {}",
        p.resource_type
    )))
}

pub static KIND: ResourceKind = ResourceKind {
    resource_type: "AWS::Serverless::HttpApi",
    properties: &[],
    translate,
    referable: &[],
};
