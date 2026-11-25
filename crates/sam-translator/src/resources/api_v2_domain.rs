//! Custom domains shared by `AWS::Serverless::HttpApi` and `AWS::Serverless::WebSocketApi`
//! (upstream `ApiV2Generator._construct_api_domain` and the methods it calls, which
//! `WebSocketApiGenerator` copies), plus the `route53_record_set_groups` entry logic the
//! REST `ApiGenerator` uses as well.

use std::sync::LazyLock;

use regex::Regex;
use sam_template::logical_id::LogicalIdGenerator;
use serde_json::{json, Map, Value};

use crate::error::{resource_err, TResult};
use crate::model::{expect, At, CfnResource, Expected};
use crate::resources::api_state::RecordSetGroups;
use crate::util::truthy;

/// Who the domain belongs to.
pub struct DomainOwner<'a> {
    /// The SAM API's logical id (error messages, ApiMapping ids).
    pub logical_id: &'a str,
    /// Attributes every generated resource carries (`passthrough_resource_attributes`;
    /// empty for WebSocket APIs, whose generator receives none).
    pub attributes: &'a Map<String, Value>,
    /// The `<kind>:createdBy` tag key on the DomainName.
    pub tag_name: &'static str,
}

/// What `_construct_api_domain` returns, plus the domain config with `ApiDomainName` and
/// the defaulted `EndpointConfiguration` written in (upstream mutates `self.domain`).
pub struct DomainV2 {
    pub domain: CfnResource,
    pub basepath_mappings: Vec<CfnResource>,
    pub route53: Option<CfnResource>,
    pub config: Map<String, Value>,
}

fn present(m: &Map<String, Value>, k: &str) -> Option<Value> {
    m.get(k).filter(|v| !v.is_null()).cloned()
}

/// `_construct_api_domain(api, route53_record_set_groups)`. HttpApi passes the
/// template-wide groups; WebSocketApi passes a fresh map (`SamWebSocketApi` reads
/// `kwargs.get("route53setrecordgroups", {})`, a key the translator never passes, so
/// APIs sharing a hosted zone do not merge their record sets there).
pub fn construct_api_domain(
    owner: &DomainOwner<'_>,
    domain: &Value,
    api: &CfnResource,
    groups: &mut RecordSetGroups,
) -> TResult<DomainV2> {
    let err = |msg: &str| resource_err(owner.logical_id, msg);
    let mut cfg = domain.as_object().cloned().unwrap_or_default();
    let (Some(domain_name), Some(certificate_arn)) =
        (present(&cfg, "DomainName"), present(&cfg, "CertificateArn"))
    else {
        return err(
            "Custom Domains only works if both DomainName and CertificateArn are provided.",
        );
    };
    let mut dnc = Map::new();
    dnc.insert("CertificateArn".into(), certificate_arn);
    let api_domain_name = format!(
        "ApiGatewayDomainNameV2{}",
        LogicalIdGenerator::new("", Some(&domain_name), None).gen()
    );
    cfg.insert("ApiDomainName".into(), Value::from(api_domain_name.clone()));
    let mut domain = CfnResource::with_attributes(
        &api_domain_name,
        "AWS::ApiGatewayV2::DomainName",
        owner.attributes,
    );
    domain.set("DomainName", domain_name);
    domain.set("Tags", json!({ owner.tag_name: "SAM" }));

    let endpoint = match present(&cfg, "EndpointConfiguration") {
        None => {
            cfg.insert("EndpointConfiguration".into(), "REGIONAL".into());
            Value::from("REGIONAL")
        }
        Some(e) if e.as_str() == Some("REGIONAL") => e,
        Some(_) => {
            return err("EndpointConfiguration for Custom Domains must be one of ['REGIONAL'].")
        }
    };
    dnc.insert("EndpointType".into(), endpoint);
    for key in ["OwnershipVerificationCertificateArn", "SecurityPolicy"] {
        if let Some(v) = cfg.get(key).filter(|v| truthy(v)) {
            dnc.insert(key.into(), v.clone());
        }
    }
    domain.set("DomainNameConfigurations", json!([dnc]));

    // Unreachable for WebSocket APIs: their `__init__` rejects a truthy one.
    if let Some(mtls) = cfg.get("MutualTlsAuthentication").filter(|v| truthy(v)) {
        let fields = ["TruststoreUri", "TruststoreVersion"];
        let Value::Object(m) = mtls else {
            return err(
                "MutualTlsAuthentication must be a map with at least one of the following fields ['TruststoreUri', 'TruststoreVersion'].",
            );
        };
        let mut invalid: Vec<&str> = m
            .keys()
            .map(String::as_str)
            .filter(|k| !fields.contains(k))
            .collect();
        if !invalid.is_empty() {
            invalid.sort();
            return resource_err(
                &invalid.join(","),
                "Available MutualTlsAuthentication fields are ['TruststoreUri', 'TruststoreVersion'].",
            );
        }
        let mut out = Map::new();
        for f in fields {
            if let Some(v) = m.get(f).filter(|v| truthy(v)) {
                out.insert(f.into(), v.clone());
            }
        }
        domain.set("MutualTlsAuthentication", Value::Object(out));
    }

    let basepaths = match cfg.get("BasePath") {
        Some(Value::String(s)) if !s.is_empty() => Some(vec![Value::from(s.clone())]),
        Some(Value::Array(a)) if !a.is_empty() => Some(a.clone()),
        _ => None,
    };
    let basepath_mappings = basepath_mappings(owner, basepaths, api, &api_domain_name)?;
    let route53 = route53_record_set_group(owner, &cfg, &api_domain_name, groups)?;
    Ok(DomainV2 {
        domain,
        basepath_mappings,
        route53,
        config: cfg,
    })
}

/// `_construct_basepath_mappings`.
fn basepath_mappings(
    owner: &DomainOwner<'_>,
    basepaths: Option<Vec<Value>>,
    api: &CfnResource,
    api_domain_name: &str,
) -> TResult<Vec<CfnResource>> {
    static INVALID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^0-9a-zA-Z/\-_]+").unwrap());
    static STRIP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\-_/]+").unwrap());
    let mapping = |id: String, key: Option<&str>| {
        let mut m =
            CfnResource::with_attributes(id, "AWS::ApiGatewayV2::ApiMapping", owner.attributes);
        m.set("DomainName", json!({ "Ref": api_domain_name }));
        m.set("ApiId", api.ref_());
        m.set(
            "Stage",
            json!({ "Ref": format!("{}.Stage", api.logical_id) }),
        );
        m.set("ApiMappingKey", key.map(Value::from));
        m
    };
    let Some(paths) = basepaths else {
        return Ok(vec![mapping(
            format!("{}ApiMapping", owner.logical_id),
            None,
        )]);
    };
    let mut out = Vec::new();
    for p in paths {
        let Some(path) = p.as_str() else {
            return resource_err(owner.logical_id, "Basepath must be a string.");
        };
        if INVALID.is_match(path) {
            return resource_err(owner.logical_id, "Invalid Basepath name provided.");
        }
        let id = format!(
            "{}{}ApiMapping",
            owner.logical_id,
            STRIP.replace_all(path, "")
        );
        out.push(mapping(id, Some(path.trim_matches('/'))));
    }
    Ok(out)
}

/// `_construct_route53_recordsetgroup`.
fn route53_record_set_group(
    owner: &DomainOwner<'_>,
    cfg: &Map<String, Value>,
    api_domain_name: &str,
    groups: &mut RecordSetGroups,
) -> TResult<Option<CfnResource>> {
    let Some(r53) = present(cfg, "Route53") else {
        return Ok(None);
    };
    let r53 = expect(
        Some(&r53),
        At::Resource(owner.logical_id),
        "Domain.Route53",
        Expected::Map,
        None,
    )?
    .as_object()
    .unwrap()
    .clone();
    let zone_id = present(&r53, "HostedZoneId");
    let zone_name = present(&r53, "HostedZoneName");
    if zone_id.is_none() && zone_name.is_none() {
        return resource_err(
            owner.logical_id,
            "HostedZoneId or HostedZoneName is required to enable Route53 support on Custom Domains.",
        );
    }
    let zone = zone_id.filter(truthy).or(zone_name).unwrap_or(Value::Null);
    let logical_id = format!(
        "RecordSetGroup{}",
        LogicalIdGenerator::new("", Some(&zone), None).gen()
    );
    let hosted_zone = ["HostedZoneId", "HostedZoneName"]
        .into_iter()
        .find(|k| r53.contains_key(*k))
        .map(|k| (k, r53[k].clone()));
    let sets = record_sets(owner, cfg, &r53, api_domain_name)?;
    Ok(Some(shared_record_set_group(
        groups,
        &logical_id,
        owner.attributes,
        hosted_zone,
        sets,
    )))
}

/// `route53_record_set_groups.get(logical_id)` or a new group (with `HostedZoneId` or
/// else `HostedZoneName`, whichever key the Route53 config has), extended by `sets`.
/// Returns the group as it now stands; the caller (re)writes it to the output template.
pub fn shared_record_set_group(
    groups: &mut RecordSetGroups,
    logical_id: &str,
    attributes: &Map<String, Value>,
    hosted_zone: Option<(&str, Value)>,
    sets: Vec<Value>,
) -> CfnResource {
    let g = groups.entry(logical_id.to_owned()).or_insert_with(|| {
        let mut g =
            CfnResource::with_attributes(logical_id, "AWS::Route53::RecordSetGroup", attributes);
        if let Some((k, v)) = hosted_zone {
            g.set(k, v);
        }
        g.set("RecordSets", Value::Array(vec![]));
        g
    });
    if let Some(Value::Array(rs)) = g.properties.get_mut("RecordSets") {
        rs.extend(sets);
    }
    g.clone()
}

/// `_construct_record_sets_for_domain`.
fn record_sets(
    owner: &DomainOwner<'_>,
    cfg: &Map<String, Value>,
    r53: &Map<String, Value>,
    api_domain_name: &str,
) -> TResult<Vec<Value>> {
    let record = |ty: &str| -> TResult<Value> {
        let mut rs = Map::new();
        rs.insert(
            "Name".into(),
            cfg.get("DomainName").cloned().unwrap_or(Value::Null),
        );
        rs.insert("Type".into(), ty.into());
        rs.insert(
            "AliasTarget".into(),
            alias_target(owner, cfg, r53, api_domain_name)?,
        );
        for key in ["Region", "SetIdentifier"] {
            if let Some(v) = present(r53, key) {
                rs.insert(key.into(), v);
            }
        }
        Ok(Value::Object(rs))
    };
    let mut out = vec![record("A")?];
    if r53.get("IpV6") == Some(&Value::Bool(true)) {
        out.push(record("AAAA")?);
    }
    Ok(out)
}

/// `_construct_alias_target`.
fn alias_target(
    owner: &DomainOwner<'_>,
    cfg: &Map<String, Value>,
    r53: &Map<String, Value>,
    api_domain_name: &str,
) -> TResult<Value> {
    let mut at = Map::new();
    if let Some(v) = present(r53, "EvaluateTargetHealth") {
        at.insert("EvaluateTargetHealth".into(), v);
    }
    if cfg.get("EndpointConfiguration").and_then(Value::as_str) != Some("REGIONAL") {
        return resource_err(
            owner.logical_id,
            "Only REGIONAL endpoint is supported on HTTP APIs.",
        );
    }
    at.insert(
        "HostedZoneId".into(),
        json!({"Fn::GetAtt": [api_domain_name, "RegionalHostedZoneId"]}),
    );
    at.insert(
        "DNSName".into(),
        json!({"Fn::GetAtt": [api_domain_name, "RegionalDomainName"]}),
    );
    Ok(Value::Object(at))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_set_groups_merge_by_logical_id() {
        let mut groups = RecordSetGroups::new();
        let zone = Some(("HostedZoneId", json!("Z1")));
        let a =
            shared_record_set_group(&mut groups, "G", &Map::new(), zone.clone(), vec![json!(1)]);
        assert_eq!(a.get("RecordSets"), Some(&json!([1])));
        let b = shared_record_set_group(&mut groups, "G", &Map::new(), zone, vec![json!(2)]);
        assert_eq!(b.get("RecordSets"), Some(&json!([1, 2])));
        assert_eq!(b.get("HostedZoneId"), Some(&json!("Z1")));
        assert_eq!(groups.len(), 1);
    }
}
