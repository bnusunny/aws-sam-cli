//! `samcli/lib/package/language_extensions_packaging.py`: with `--language-extensions`,
//! `sam package` exports the *expanded* template, then copies the uploaded artifact URIs
//! back into the original, `Fn::ForEach`-preserving template. An artifact property that
//! uses the loop variable (`CodeUri: ./${Name}`) cannot hold one URI, so it becomes a
//! `Fn::FindInMap` into a generated `SAM<Prop><Loop>` mapping keyed by collection value.
//!
//! The expansion itself lives in the `cfn-language-extensions` crate.

use std::collections::{BTreeSet, HashMap};

use serde_json::{Map, Value};

use cfn_language_extensions::models::{artifact_properties, DynamicArtifactProperty, OuterLoop};
use cfn_language_extensions::sam_integration::{
    contains_loop_variable, get_prop_value, sanitize_resource_key_for_mapping, set_prop_value,
    substitute_loop_variable,
};
use cfn_language_extensions::utils::{is_foreach_key, FOREACH_REQUIRED_ELEMENTS};

use crate::console::Console;
use crate::error::{DeployError, Result};

const AWS_LAMBDA_MICROVMIMAGE: &str = "AWS::Lambda::MicrovmImage";

/// `METADATA_EXPORTS`: metadata type -> exported properties.
const METADATA_EXPORTS: &[(&str, &[&str])] = &[(
    "AWS::ServerlessRepo::Application",
    &["LicenseUrl", "ReadmeUrl"],
)];

/// `wrap_microvm_image_code_artifact_strings`: `CodeArtifact: "./x"` ->
/// `CodeArtifact: {Uri: "./x"}` on `AWS::Lambda::MicrovmImage`, inside `Fn::ForEach`
/// bodies too, so the property has one shape before and after expansion.
pub fn wrap_microvm_image_code_artifact_strings(template: &mut Map<String, Value>) {
    if let Some(Value::Object(resources)) = template.get_mut("Resources") {
        wrap_in(resources);
    }
}

fn wrap_in(resources: &mut Map<String, Value>) {
    for (key, value) in resources.iter_mut() {
        if is_foreach_key(key) {
            if let Value::Array(a) = value {
                if a.len() == FOREACH_REQUIRED_ELEMENTS {
                    if let Value::Object(body) = &mut a[2] {
                        wrap_in(body);
                    }
                }
            }
            continue;
        }
        let Value::Object(r) = value else { continue };
        if r.get("Type").and_then(Value::as_str) != Some(AWS_LAMBDA_MICROVMIMAGE) {
            continue;
        }
        let Some(Value::Object(props)) = r.get_mut("Properties") else {
            continue;
        };
        if let Some(Value::String(s)) = props.get("CodeArtifact") {
            if !s.is_empty() {
                let mut m = Map::new();
                m.insert("Uri".into(), Value::String(s.clone()));
                props.insert("CodeArtifact".into(), Value::Object(m));
            }
        }
    }
}

type PropKeys = BTreeSet<(String, String)>;

/// `merge_language_extensions_s3_uris`: the original template with every artifact URI of
/// the exported (expanded) template copied in, except dynamic properties (left for
/// [`generate_and_apply_artifact_mappings`]).
pub fn merge_language_extensions_s3_uris(
    original: &Map<String, Value>,
    exported: &Map<String, Value>,
    dynamic: &[DynamicArtifactProperty],
) -> Map<String, Value> {
    let mut result = original.clone();
    let keys: PropKeys = dynamic
        .iter()
        .map(|p| (p.foreach_key.clone(), p.property_name.clone()))
        .collect();
    let empty = Map::new();
    let exported_resources = exported
        .get("Resources")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    if let Some(Value::Object(resources)) = result.get_mut("Resources") {
        update_resources(resources, exported_resources, &keys);
    }
    let exported_meta = exported
        .get("Metadata")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    if let Some(Value::Object(meta)) = result.get_mut("Metadata") {
        merge_metadata(meta, exported_meta);
    }
    result
}

fn merge_metadata(original: &mut Map<String, Value>, exported: &Map<String, Value>) {
    for (mtype, props) in METADATA_EXPORTS {
        let Some(Value::Object(exp)) = exported.get(*mtype) else {
            continue;
        };
        let Some(Value::Object(orig)) = original.get_mut(*mtype) else {
            continue;
        };
        for p in *props {
            if let Some(v) = exp.get(*p) {
                orig.insert((*p).to_string(), v.clone());
            }
        }
    }
}

fn update_resources(
    original: &mut Map<String, Value>,
    exported: &Map<String, Value>,
    keys: &PropKeys,
) {
    for (key, value) in original.iter_mut() {
        if is_foreach_key(key) {
            update_foreach(key, value, exported, keys, &[]);
        } else if let (Value::Object(r), Some(exp)) = (value, exported.get(key)) {
            let rtype = r
                .get("Type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let exp_props = exp
                .get("Properties")
                .cloned()
                .unwrap_or(Value::Object(Map::new()));
            if let Some(Value::Object(props)) = r.get_mut("Properties") {
                copy_artifact_uris(props, &exp_props, &rtype, None, keys);
            }
        }
    }
}

fn update_foreach(
    foreach_key: &str,
    value: &mut Value,
    exported: &Map<String, Value>,
    keys: &PropKeys,
    outer: &[(String, Vec<String>)],
) {
    let Value::Array(a) = value else { return };
    if a.len() < FOREACH_REQUIRED_ELEMENTS {
        return;
    }
    let Value::String(var) = a[0].clone() else {
        return;
    };
    let collection: Vec<String> = match &a[1] {
        Value::Array(c) => c
            .iter()
            .filter(|v| !v.is_null())
            .map(cfn_language_extensions::pyval::py_str)
            .collect(),
        _ => Vec::new(),
    };
    let Value::Object(body) = &mut a[2] else {
        return;
    };
    let mut current = outer.to_vec();
    current.push((var.clone(), collection.clone()));
    for (tkey, tval) in body.iter_mut() {
        if is_foreach_key(tkey) {
            update_foreach(tkey, tval, exported, keys, &current);
            continue;
        }
        let Value::Object(r) = tval else { continue };
        let Some(expanded) = build_expanded_key(tkey, &var, &collection, outer) else {
            continue;
        };
        let Some(Value::Object(exp)) = exported.get(&expanded) else {
            continue;
        };
        let rtype = r
            .get("Type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let exp_props = exp
            .get("Properties")
            .cloned()
            .unwrap_or(Value::Object(Map::new()));
        // `resource_template.get("Properties", {})`: without Properties the copies land in
        // a dict that is dropped.
        if let Some(Value::Object(props)) = r.get_mut("Properties") {
            copy_artifact_uris(props, &exp_props, &rtype, Some(foreach_key), keys);
        }
    }
}

/// `_build_expanded_key`: the logical ID of the first expansion.
fn build_expanded_key(
    key: &str,
    var: &str,
    collection: &[String],
    outer: &[(String, Vec<String>)],
) -> Option<String> {
    let first = collection.first()?;
    let mut k = key.to_string();
    for (ovar, ocoll) in outer {
        k = substitute_loop_variable(&k, ovar, ocoll.first()?);
    }
    Some(substitute_loop_variable(&k, var, first)).filter(|k| !k.is_empty())
}

/// `_copy_artifact_uris_for_type`.
fn copy_artifact_uris(
    original: &mut Map<String, Value>,
    exported_props: &Value,
    rtype: &str,
    foreach_key: Option<&str>,
    keys: &PropKeys,
) {
    let Some(names) = artifact_properties(rtype) else {
        return;
    };
    let Value::Object(exported_props) = exported_props else {
        return;
    };
    for name in names {
        let Some(v) = get_prop_value(exported_props, name) else {
            continue;
        };
        if let Some(fk) = foreach_key {
            if keys.contains(&(fk.to_string(), (*name).to_string())) {
                continue;
            }
        }
        set_prop_value(original, name, v.clone());
    }
}

fn leaf(prop: &str) -> &str {
    prop.rsplit('.').next().unwrap_or(prop)
}

/// `_nesting_path`: outer loop names then this loop's.
fn nesting_path(p: &DynamicArtifactProperty) -> String {
    let mut s: String = p
        .outer_loops
        .iter()
        .map(|(k, _, _)| k.replace("Fn::ForEach::", ""))
        .collect();
    s.push_str(&p.loop_name);
    s
}

type Identity = (Vec<String>, String, String, String);

fn identity(p: &DynamicArtifactProperty) -> Identity {
    (
        p.outer_loops.iter().map(|(k, _, _)| k.clone()).collect(),
        p.foreach_key.clone(),
        p.property_name.clone(),
        p.resource_key.clone(),
    )
}

/// `_VALID_MAPPING_KEY_PATTERN.match`: `^[a-zA-Z0-9_-]+$` (`$` also before a final `\n`).
fn valid_mapping_key(v: &str) -> bool {
    let v = v.strip_suffix('\n').unwrap_or(v);
    !v.is_empty()
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn invalid_mapping_key(p: &DynamicArtifactProperty, invalid: &[String]) -> DeployError {
    let values = invalid
        .iter()
        .map(|v| format!("\"{v}\""))
        .collect::<Vec<_>>()
        .join(", ");
    DeployError::User(format!(
        "Invalid collection values for CloudFormation Mapping keys in Fn::ForEach '{}'.\n\nThe following collection values contain invalid characters: {values}\n\nCloudFormation Mapping keys can only contain alphanumeric characters (a-z, A-Z, 0-9), hyphens (-), and underscores (_).\n\nPlease update your collection values to use only valid characters.\nFor example, use 'user-service' instead of 'user.service' or 'user/service'.",
        p.loop_name
    ))
}

/// `generate_and_apply_artifact_mappings`: warn about parameter-based collections, build
/// the `SAM<Prop><Loop>` mappings from the exported resources, and point each dynamic
/// property at its mapping.
pub fn generate_and_apply_artifact_mappings(
    template: Map<String, Value>,
    dynamic: &[DynamicArtifactProperty],
    exported_resources: &Map<String, Value>,
    console: &Console,
) -> Result<Map<String, Value>> {
    warn_parameter_based_collections(dynamic, console);
    let (mappings, names) = generate_artifact_mappings(dynamic, exported_resources)?;
    Ok(apply_artifact_mappings(template, mappings, dynamic, &names))
}

/// `warn_parameter_based_collections`.
pub fn warn_parameter_based_collections(dynamic: &[DynamicArtifactProperty], console: &Console) {
    let mut warned: BTreeSet<&str> = BTreeSet::new();
    for p in dynamic {
        if p.collection_is_parameter_ref && warned.insert(p.foreach_key.as_str()) {
            // shortcut: click.secho(fg="yellow") colours the line on a terminal; this is
            // the uncoloured text.
            console.info(&format!(
                "Warning: Fn::ForEach '{}' uses dynamic {} with a parameter-based collection (!Ref {}). Collection values are fixed at package time. If you change the parameter value at deploy time, you must re-package first.",
                p.loop_name,
                p.property_name,
                p.collection_parameter_name.as_deref().unwrap_or("parameter")
            ));
        }
    }
}

type Mappings = Map<String, Value>;

fn generate_artifact_mappings(
    dynamic: &[DynamicArtifactProperty],
    exported: &Map<String, Value>,
) -> Result<(Mappings, HashMap<Identity, String>)> {
    let mut mappings = Map::new();
    let mut names = HashMap::new();
    let mut groups: HashMap<(String, String), usize> = HashMap::new();
    for p in dynamic {
        *groups
            .entry((nesting_path(p), leaf(&p.property_name).to_string()))
            .or_default() += 1;
    }
    for p in dynamic {
        let invalid: Vec<String> = p
            .collection
            .iter()
            .filter(|v| !valid_mapping_key(v))
            .cloned()
            .collect();
        if !invalid.is_empty() {
            return Err(invalid_mapping_key(p, &invalid));
        }
        let npath = nesting_path(p);
        let leaf_name = leaf(&p.property_name).to_string();
        let mut name = format!("SAM{leaf_name}{npath}");
        if groups
            .get(&(npath, leaf_name.clone()))
            .copied()
            .unwrap_or(0)
            > 1
        {
            let suffix = sanitize_resource_key_for_mapping(&p.resource_key)
                .map_err(|e| DeployError::User(e.to_string()))?;
            name.push_str(&suffix);
        }
        let entry = mappings
            .entry(name.clone())
            .or_insert_with(|| Value::Object(Map::new()));
        let Value::Object(entry) = entry else {
            unreachable!("mapping entries are objects")
        };
        let referenced: Vec<&OuterLoop> = p
            .outer_loops
            .iter()
            .filter(|(_, v, _)| contains_loop_variable(&p.property_value, v))
            .collect();
        let mut put = |key: String, resource_key: String| {
            match find_artifact_uri(exported, &resource_key, &p.resource_type, &p.property_name) {
                Some(uri) => {
                    let mut m = Map::new();
                    m.insert(leaf_name.clone(), Value::String(uri));
                    entry.insert(key, Value::Object(m));
                }
                None => {
                    // LOG.warning: not shown without --debug.
                }
            }
        };
        if !referenced.is_empty() {
            let mut colls: Vec<&[String]> =
                referenced.iter().map(|(_, _, c)| c.as_slice()).collect();
            colls.push(&p.collection);
            for combo in product(&colls) {
                let (inner, outers) = combo.split_last().expect("non-empty product");
                let compound = combo.join("-");
                let mut rk = p.resource_key.clone();
                for ((_, var, _), val) in referenced.iter().zip(outers) {
                    rk = substitute_loop_variable(&rk, var, val);
                }
                rk = substitute_loop_variable(&rk, &p.loop_variable, inner);
                put(compound, rk);
            }
        } else {
            for value in &p.collection {
                let mut rk = p.resource_key.clone();
                for (_, var, coll) in &p.outer_loops {
                    if let Some(first) = coll.first() {
                        rk = substitute_loop_variable(&rk, var, first);
                    }
                }
                rk = substitute_loop_variable(&rk, &p.loop_variable, value);
                put(value.clone(), rk);
            }
        }
        names.insert(identity(p), name);
    }
    Ok((mappings, names))
}

/// `itertools.product(*lists)`.
fn product(lists: &[&[String]]) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = vec![Vec::new()];
    for l in lists {
        let mut next = Vec::new();
        for prefix in &out {
            for v in *l {
                let mut p = prefix.clone();
                p.push(v.clone());
                next.push(p);
            }
        }
        out = next;
    }
    out
}

/// `_find_artifact_uri_for_resource`.
fn find_artifact_uri(
    exported: &Map<String, Value>,
    key: &str,
    rtype: &str,
    prop: &str,
) -> Option<String> {
    let r = exported.get(key)?.as_object()?;
    if r.get("Type").and_then(Value::as_str) != Some(rtype) {
        return None;
    }
    let props = match r.get("Properties") {
        None => return None,
        Some(Value::Object(p)) => p,
        Some(_) => return None,
    };
    let s = cfn_language_extensions::pyval::py_str;
    match get_prop_value(props, prop)? {
        Value::String(u) => Some(u.clone()),
        Value::Object(o) => {
            if let (Some(b), Some(k)) = (o.get("S3Bucket"), o.get("S3Key")) {
                return Some(format!("s3://{}/{}", s(b), s(k)));
            }
            if let (Some(b), Some(k)) = (o.get("Bucket"), o.get("Key")) {
                return Some(format!("s3://{}/{}", s(b), s(k)));
            }
            match o.get("ImageUri") {
                Some(Value::Null) | None => None,
                Some(v) => Some(s(v)),
            }
        }
        _ => None,
    }
}

fn apply_artifact_mappings(
    mut template: Map<String, Value>,
    mappings: Mappings,
    dynamic: &[DynamicArtifactProperty],
    names: &HashMap<Identity, String>,
) -> Map<String, Value> {
    if !mappings.is_empty() {
        // The generated mappings are plain `dict`s, which `yaml_dump` writes with sorted
        // keys (parsed template mappings are `OrderedDict`s and keep their order); so is
        // a `Mappings` section created here.
        let sorted = |m: Map<String, Value>| {
            let mut pairs: Vec<(String, Value)> = m.into_iter().collect();
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
            pairs.into_iter().collect::<Map<String, Value>>()
        };
        let mappings: Map<String, Value> = mappings
            .into_iter()
            .map(|(k, v)| match v {
                Value::Object(inner) => (k, Value::Object(sorted(inner))),
                other => (k, other),
            })
            .collect();
        match template.get_mut("Mappings") {
            Some(Value::Object(m)) => m.extend(mappings),
            _ => {
                template.insert("Mappings".into(), Value::Object(sorted(mappings)));
            }
        }
    }
    if let Some(Value::Object(resources)) = template.get_mut("Resources") {
        for p in dynamic {
            replace_with_find_in_map(resources, p, names.get(&identity(p)).cloned());
        }
    }
    template
}

fn foreach_body<'a>(
    scope: &'a mut Map<String, Value>,
    key: &str,
) -> Option<&'a mut Map<String, Value>> {
    match scope.get_mut(key)? {
        Value::Array(a) if a.len() >= FOREACH_REQUIRED_ELEMENTS => a[2].as_object_mut(),
        _ => None,
    }
}

/// `_replace_dynamic_artifact_with_findmap`.
fn replace_with_find_in_map(
    resources: &mut Map<String, Value>,
    p: &DynamicArtifactProperty,
    name: Option<String>,
) -> bool {
    let name = name.unwrap_or_else(|| format!("SAM{}{}", leaf(&p.property_name), nesting_path(p)));
    let mut scope = resources;
    for (outer_key, _, _) in &p.outer_loops {
        let Some(body) = foreach_body(scope, outer_key) else {
            return false;
        };
        scope = body;
    }
    let Some(body) = foreach_body(scope, &p.foreach_key) else {
        return false;
    };
    let Some(Value::Object(def)) = body.get_mut(&p.resource_key) else {
        return false;
    };
    let props = match def.get_mut("Properties") {
        Some(Value::Object(props)) => props,
        // `resource_def.get("Properties", {})` on a missing key: the write is dropped.
        _ => return false,
    };
    let referenced: Vec<&str> = p
        .outer_loops
        .iter()
        .filter(|(_, v, _)| contains_loop_variable(&p.property_value, v))
        .map(|(_, v, _)| v.as_str())
        .collect();
    let reference = |v: &str| {
        let mut m = Map::new();
        m.insert("Ref".into(), Value::String(v.to_string()));
        Value::Object(m)
    };
    let lookup = if referenced.is_empty() {
        reference(&p.loop_variable)
    } else {
        let mut parts: Vec<Value> = referenced.iter().map(|v| reference(v)).collect();
        parts.push(reference(&p.loop_variable));
        let mut j = Map::new();
        j.insert(
            "Fn::Join".into(),
            Value::Array(vec![Value::String("-".into()), Value::Array(parts)]),
        );
        Value::Object(j)
    };
    let mut f = Map::new();
    f.insert(
        "Fn::FindInMap".into(),
        Value::Array(vec![
            Value::String(name),
            lookup,
            Value::String(leaf(&p.property_name).to_string()),
        ]),
    );
    set_prop_value(props, &p.property_name, Value::Object(f));
    true
}

// ---------------------------------------------------------------------------------------
// Callers: `PackageContext._export_with_language_extensions` and the nested-stack branch of
// `CloudFormationStackResource._do_export_with_language_extensions`.

/// `IntrinsicsSymbolTable.DEFAULT_PSEUDO_PARAM_VALUES`, in upstream's order.
pub const DEFAULT_PSEUDO_PARAM_VALUES: [(&str, &str); 6] = [
    ("AWS::AccountId", "123456789012"),
    ("AWS::Partition", "aws"),
    ("AWS::Region", "us-east-1"),
    ("AWS::StackName", "local"),
    (
        "AWS::StackId",
        "arn:aws:cloudformation:us-east-1:123456789012:stack/local/51af3dc0-da77-11e4-872e-1234567db123",
    ),
    ("AWS::URLSuffix", "localhost"),
];

fn default_pseudo() -> Map<String, Value> {
    DEFAULT_PSEUDO_PARAM_VALUES
        .iter()
        .map(|(k, v)| ((*k).to_string(), Value::String((*v).to_string())))
        .collect()
}

/// The parameter values `sam package` expands with: the default pseudo parameters, then
/// `--parameter-overrides`, then `{AWS::Region: --region}`.
pub fn package_parameter_values(
    overrides: &Map<String, Value>,
    region: Option<&str>,
) -> Map<String, Value> {
    let mut pv = default_pseudo();
    pv.extend(overrides.iter().map(|(k, v)| (k.clone(), v.clone())));
    if let Some(r) = region.filter(|r| !r.is_empty()) {
        pv.insert("AWS::Region".into(), Value::String(r.to_string()));
    }
    pv
}

/// `_resolve_nested_stack_parameters`: the nested stack's `Parameters` resolved against
/// the parent's values; anything still an intrinsic (or failing) is dropped.
fn resolve_nested_stack_parameters(
    nested: &Map<String, Value>,
    parent: &Map<String, Value>,
) -> Map<String, Value> {
    use cfn_language_extensions::{
        create_default_intrinsic_resolver, ResolutionMode, TemplateProcessingContext,
    };
    let mut ctx = TemplateProcessingContext::new(Map::new())
        .with_parameters(parent.clone())
        .with_mode(ResolutionMode::Partial);
    let resolver = create_default_intrinsic_resolver();
    let mut out = Map::new();
    for (name, value) in nested {
        let Ok(v) = resolver.resolve_value(&mut ctx, value) else {
            continue;
        };
        if let Some((k, _)) = cfn_language_extensions::pyval::single_key(&v) {
            if k == "Ref" || k.starts_with("Fn::") {
                continue;
            }
        }
        out.insert(name.clone(), v);
    }
    out
}

/// `_build_child_parameter_values`: pseudo parameters (parent overrides for those names
/// only) plus the parent's rebindings through the nested stack's `Parameters`.
pub fn build_child_parameter_values(
    parent: Option<&Map<String, Value>>,
    nested: &Map<String, Value>,
) -> Map<String, Value> {
    let mut pv = default_pseudo();
    let empty = Map::new();
    let parent = parent.unwrap_or(&empty);
    for (name, _) in DEFAULT_PSEUDO_PARAM_VALUES {
        if let Some(v) = parent.get(name) {
            pv.insert(name.to_string(), v.clone());
        }
    }
    pv.extend(resolve_nested_stack_parameters(nested, parent));
    pv
}

impl crate::exporter::ExportContext {
    /// `CloudFormationStackResource._do_export_with_language_extensions`: the exported
    /// child template.
    pub(crate) async fn stack_export_with_language_extensions(
        &self,
        template_path: &str,
        parent_dir: &str,
        abs_template_path: &str,
        resource_id: &str,
        resource: &Map<String, Value>,
        parent_params: Option<&Map<String, Value>>,
    ) -> Result<Map<String, Value>> {
        use crate::exporter::TemplateExport;
        let text = std::fs::read_to_string(abs_template_path)?;
        let value = sam_template::yaml::load_template(&text, sam_template::LoadMode::Cli)
            .map_err(|e| DeployError::Template(e.to_string()))?;
        let mut child = match value {
            Value::Object(m) => m,
            _ => {
                return Err(DeployError::Template(format!(
                    "{abs_template_path} is not a mapping"
                )))
            }
        };
        let child_dir = crate::paths::dirname(abs_template_path);
        self.global_artifacts_pass(&mut child, &child_dir).await?;
        wrap_microvm_image_code_artifact_strings(&mut child);
        let nested = resource
            .get("Parameters")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let pv = build_child_parameter_values(parent_params, &nested);
        let result = match cfn_language_extensions::expand_language_extensions(
            &child,
            Some(&pv),
            true,
        ) {
            Ok(r) => Some(r),
            Err(e) if e.is_invalid_template() => {
                self.console.info(&format!(
                    "Language extensions expansion failed for {abs_template_path}. CloudFormation will process the AWS::LanguageExtensions transform server-side; artifact URIs inside Fn::ForEach blocks will NOT be uploaded. Error: {e}"
                ));
                None
            }
            Err(e) => {
                self.console.info(&format!(
                    "Internal error expanding language extensions for {abs_template_path}. This is a SAM CLI bug; please report at https://github.com/aws/aws-sam-cli/issues with the template. Falling back to server-side transform. Error: {e}"
                ));
                None
            }
        };
        match result {
            Some(r) if r.had_language_extensions => {
                let template = TemplateExport::from_value(
                    self,
                    template_path,
                    parent_dir,
                    Value::Object(r.expanded_template.clone()),
                )?
                .with_parent_stack_id(resource_id)
                .with_parameter_values(Some(pv));
                let exported = template.export().await?;
                let merged = merge_language_extensions_s3_uris(
                    &r.original_template,
                    &exported,
                    &r.dynamic_artifact_properties,
                );
                if r.dynamic_artifact_properties.is_empty() {
                    return Ok(merged);
                }
                let empty = Map::new();
                let resources = exported
                    .get("Resources")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty);
                generate_and_apply_artifact_mappings(
                    merged,
                    &r.dynamic_artifact_properties,
                    resources,
                    &self.console,
                )
            }
            _ => {
                TemplateExport::from_file(self, template_path, parent_dir, resource_id)?
                    .with_parameter_values(Some(pv))
                    .export()
                    .await
            }
        }
    }
}

/// `PackageContext._export_with_language_extensions` on an already-parsed template.
pub(crate) async fn export_with_language_extensions(
    ctx: &crate::exporter::ExportContext,
    template_path: &str,
    abs_template_path: &str,
    mut original: Map<String, Value>,
    parameter_values: Map<String, Value>,
) -> Result<Map<String, Value>> {
    use crate::exporter::TemplateExport;
    let template_dir = crate::paths::dirname(abs_template_path);
    ctx.global_artifacts_pass(&mut original, &template_dir)
        .await?;
    wrap_microvm_image_code_artifact_strings(&mut original);
    let result = cfn_language_extensions::expand_language_extensions(
        &original,
        Some(&parameter_values),
        true,
    )
    .map_err(|e| DeployError::PackageFailed {
        template_file: template_path.to_string(),
        ex: e.to_string(),
    })?;
    let template = TemplateExport::from_value(
        ctx,
        template_path,
        &ctx.cwd,
        Value::Object(result.expanded_template.clone()),
    )?
    .with_parameter_values(Some(parameter_values));
    let exported = template.export().await?;
    if !result.had_language_extensions {
        return Ok(exported);
    }
    let merged = merge_language_extensions_s3_uris(
        &result.original_template,
        &exported,
        &result.dynamic_artifact_properties,
    );
    if result.dynamic_artifact_properties.is_empty() {
        return Ok(merged);
    }
    let empty = Map::new();
    let resources = exported
        .get("Resources")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    generate_and_apply_artifact_mappings(
        merged,
        &result.dynamic_artifact_properties,
        resources,
        &ctx.console,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn dynamic_template() -> Map<String, Value> {
        obj(json!({
            "Transform": ["AWS::LanguageExtensions", "AWS::Serverless-2016-10-31"],
            "Resources": {
                "Fn::ForEach::Services": ["Name", ["Users", "Orders"], {
                    "${Name}Function": {
                        "Type": "AWS::Serverless::Function",
                        "Properties": {"CodeUri": "./services/${Name}", "Handler": "app.handler"}
                    }
                }],
                "Shared": {"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": "./shared"}}
            }
        }))
    }

    #[test]
    fn mappings_replace_dynamic_code_uri() {
        let original = dynamic_template();
        let dynamic = cfn_language_extensions::sam_integration::detect_dynamic_artifact_properties(
            &original, None,
        );
        let exported = obj(json!({"Resources": {
            "UsersFunction": {"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": "s3://b/u"}},
            "OrdersFunction": {"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": "s3://b/o"}},
            "Shared": {"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": "s3://b/s"}}
        }}));
        let merged = merge_language_extensions_s3_uris(&original, &exported, &dynamic);
        assert_eq!(
            merged["Resources"]["Shared"]["Properties"]["CodeUri"],
            "s3://b/s"
        );
        let console = Console::capture([]);
        let out = generate_and_apply_artifact_mappings(
            merged,
            &dynamic,
            exported["Resources"].as_object().unwrap(),
            &console,
        )
        .unwrap();
        assert_eq!(
            out["Mappings"],
            json!({"SAMCodeUriServices": {"Users": {"CodeUri": "s3://b/u"}, "Orders": {"CodeUri": "s3://b/o"}}})
        );
        assert_eq!(
            out["Resources"]["Fn::ForEach::Services"][2]["${Name}Function"]["Properties"]
                ["CodeUri"],
            json!({"Fn::FindInMap": ["SAMCodeUriServices", {"Ref": "Name"}, "CodeUri"]})
        );
    }

    #[test]
    fn static_code_uri_in_foreach_is_copied() {
        let original = obj(json!({"Resources": {"Fn::ForEach::L": ["N", ["a", "b"], {
            "${N}Fn": {"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": "./src"}}
        }]}}));
        let exported = obj(json!({"Resources": {
            "aFn": {"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": "s3://b/k"}}
        }}));
        let merged = merge_language_extensions_s3_uris(&original, &exported, &[]);
        assert_eq!(
            merged["Resources"]["Fn::ForEach::L"][2]["${N}Fn"]["Properties"]["CodeUri"],
            "s3://b/k"
        );
    }

    #[test]
    fn invalid_mapping_keys_are_rejected() {
        let original = obj(json!({"Resources": {"Fn::ForEach::L": ["N", ["a.b", "c"], {
            "${N}Fn": {"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": "./${N}"}}
        }]}}));
        let dynamic = cfn_language_extensions::sam_integration::detect_dynamic_artifact_properties(
            &original, None,
        );
        let err = generate_and_apply_artifact_mappings(
            original,
            &dynamic,
            &Map::new(),
            &Console::capture([]),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("contain invalid characters: \"a.b\""),
            "{err}"
        );
    }

    #[test]
    fn microvm_code_artifact_is_wrapped() {
        let mut t = obj(json!({"Resources": {"Fn::ForEach::L": ["N", ["a"], {
            "${N}Img": {"Type": "AWS::Lambda::MicrovmImage", "Properties": {"CodeArtifact": "./img"}}
        }]}}));
        wrap_microvm_image_code_artifact_strings(&mut t);
        assert_eq!(
            t["Resources"]["Fn::ForEach::L"][2]["${N}Img"]["Properties"]["CodeArtifact"],
            json!({"Uri": "./img"})
        );
    }
}
