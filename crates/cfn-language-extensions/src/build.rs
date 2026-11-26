//! `sam build` output for Language Extensions templates: a port of `BuildContext.
//! _get_template_for_output` and its `_update_*` helpers (`samcli/commands/build/
//! build_context.py`, aws-sam-cli 1.174.1).
//!
//! The build runs on the expanded template; the template written to the build dir is the
//! original `Fn::ForEach` form with the built artifact paths copied back in. A static
//! artifact property takes the first iteration's path; one that uses the loop variable
//! becomes `Fn::FindInMap` into a generated `SAM<Prop><Loops>` mapping.

use std::collections::{BTreeSet, HashMap};

use serde_json::{json, Map, Value};

use crate::models::artifact_properties;
use crate::sam_integration::{
    contains_loop_variable, get_prop_value, resolve_collection, resolve_property_paths,
    sanitize_resource_key_for_mapping, set_prop_value, substitute_loop_variable,
};
use crate::utils::{is_foreach_key, FOREACH_REQUIRED_ELEMENTS};
use crate::Result;

/// `NESTED_STACK_NAME`: the auto dependency layer nested stack.
pub const NESTED_STACK_NAME: &str = "AwsSamAutoDependencyLayerNestedStack";

/// What the build produced, keyed by resource full path (`get_full_path`).
pub struct BuildOutputs<'a> {
    /// `build_result.artifacts` keys.
    pub artifacts: &'a BTreeSet<String>,
    /// `stack_output_template_path_by_stack_path` keys.
    pub stack_outputs: &'a BTreeSet<String>,
    /// The owning stack's path (`""` for the root).
    pub stack_path: &'a str,
}

impl BuildOutputs<'_> {
    fn built(&self, key: &str) -> bool {
        self.artifacts.contains(&full_path(self.stack_path, key))
    }
}

fn full_path(stack_path: &str, key: &str) -> String {
    if stack_path.is_empty() {
        key.to_owned()
    } else {
        format!("{stack_path}/{key}")
    }
}

fn leaf(prop: &str) -> &str {
    prop.rsplit('.').next().unwrap_or(prop)
}

/// `name in _ARTIFACT_PATH_PROPERTIES` (`samcli/commands/_utils/template.py`): an artifact
/// property path or its leaf.
pub fn is_artifact_path_property(name: &str) -> bool {
    crate::PACKAGEABLE_RESOURCE_ARTIFACT_PROPERTIES
        .iter()
        .flat_map(|(_, props)| props.iter())
        .any(|p| *p == name || leaf(p) == name)
}

/// A plain `dict` built by upstream is dumped with sorted keys (`yaml.dump` default);
/// the template's own mappings keep their order.
fn sorted(m: Map<String, Value>) -> Map<String, Value> {
    let mut items: Vec<(String, Value)> = m.into_iter().collect();
    items.sort_by(|a, b| a.0.cmp(&b.0));
    items.into_iter().collect()
}

type Mappings = Map<String, Value>;
type Outer = Vec<(String, Vec<String>)>;

/// `_get_template_for_output` for a stack with an original template: a copy of `original`
/// with artifact paths from `modified` (the expanded, built template) merged in.
pub fn template_for_output(
    original: &Map<String, Value>,
    modified: &Map<String, Value>,
    parameters: &Map<String, Value>,
    outputs: &BuildOutputs,
) -> Result<Map<String, Value>> {
    let mut out = original.clone();
    let empty = Map::new();
    let modified_resources = modified
        .get("Resources")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    // `_update_original_template_paths`.
    let mut generated = Mappings::new();
    if let Some(Value::Object(resources)) = out.get("Resources").cloned() {
        let mut resources = resources;
        for (key, value) in resources.iter_mut() {
            if is_foreach_key(key) {
                let g = update_foreach(
                    key,
                    value,
                    modified_resources,
                    &Vec::new(),
                    original,
                    parameters,
                    "",
                    outputs,
                )?;
                generated.extend(g);
            } else if value.is_object() && modified_resources.contains_key(key) {
                let fp = full_path(outputs.stack_path, key);
                if !outputs.artifacts.contains(&fp) && !outputs.stack_outputs.contains(&fp) {
                    continue;
                }
                copy_artifact_paths(value, &modified_resources[key]);
            }
        }
        out.insert("Resources".into(), Value::Object(resources));
    }
    if !generated.is_empty() {
        match out.get_mut("Mappings") {
            Some(Value::Object(m)) => m.extend(generated),
            // shortcut: a non-mapping `Mappings` makes upstream's `.update` raise; it is
            // replaced here.
            _ => {
                out.insert("Mappings".into(), Value::Object(sorted(generated)));
            }
        }
    }
    if let Some(nested) = modified_resources.get(NESTED_STACK_NAME) {
        if let Value::Object(r) = out
            .entry("Resources")
            .or_insert_with(|| Value::Object(Map::new()))
        {
            r.insert(NESTED_STACK_NAME.into(), nested.clone());
        }
    }
    Ok(out)
}

/// `_update_foreach_artifact_paths`: rewrites `foreach_value`'s body in place and returns
/// the mappings it generated.
#[allow(clippy::too_many_arguments)]
fn update_foreach(
    foreach_key: &str,
    foreach_value: &mut Value,
    modified: &Map<String, Value>,
    outer: &Outer,
    template: &Map<String, Value>,
    parameters: &Map<String, Value>,
    parent_nesting_path: &str,
    outputs: &BuildOutputs,
) -> Result<Mappings> {
    let mut generated = Mappings::new();
    let Some(items) = foreach_value
        .as_array_mut()
        .filter(|a| a.len() >= FOREACH_REQUIRED_ELEMENTS)
    else {
        return Ok(generated);
    };
    let Some(loop_var) = items[0].as_str().map(str::to_owned) else {
        return Ok(generated);
    };
    if !items[2].is_object() {
        return Ok(generated);
    }
    let collection = resolve_collection(&items[1], template, Some(parameters));
    let nesting_path = format!(
        "{parent_nesting_path}{}",
        foreach_key.replacen("Fn::ForEach::", "", 1)
    );
    let mut current_outer = outer.clone();
    current_outer.push((loop_var.clone(), collection.clone()));
    let Value::Object(body) = &mut items[2] else {
        unreachable!()
    };
    let dynamic_count = count_dynamic_properties(body, &loop_var, &collection);

    for (rkey, rtemplate) in body.iter_mut() {
        if is_foreach_key(rkey) {
            let g = update_foreach(
                rkey,
                rtemplate,
                modified,
                &current_outer,
                template,
                parameters,
                &nesting_path,
                outputs,
            )?;
            generated.extend(g);
            continue;
        }
        let Some(r) = rtemplate.as_object_mut() else {
            continue;
        };
        let rtype = r
            .get("Type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        // A missing `Properties` is a detached `{}` upstream: nothing written to it survives,
        // but the layer mapping below is still generated. A non-mapping one is skipped.
        let mut detached = Map::new();
        let props = match r.get_mut("Properties") {
            None => &mut detached,
            Some(Value::Object(p)) => p,
            Some(_) => continue,
        };
        let candidates = artifact_properties(&rtype).unwrap_or(&[]);
        for prop in resolve_property_paths(candidates, props) {
            let Some(value) = get_prop_value(props, prop).cloned() else {
                continue;
            };
            let leaf_name = leaf(prop);
            if contains_loop_variable(&value, &loop_var) && !collection.is_empty() {
                let referenced: Outer = outer
                    .iter()
                    .filter(|(v, _)| contains_loop_variable(&value, v))
                    .cloned()
                    .collect();
                let entries = dynamic_mapping_entries(
                    rkey,
                    prop,
                    &loop_var,
                    &collection,
                    modified,
                    outer,
                    &referenced,
                    outputs,
                );
                if entries.is_empty() {
                    // No iteration produced a build artifact (inline `ZipFile`): the
                    // property stays as written (#9029).
                    continue;
                }
                let mut mapping_name = format!("SAM{leaf_name}{nesting_path}");
                if dynamic_count.get(leaf_name).copied().unwrap_or(0) > 1 {
                    mapping_name.push_str(&sanitize_resource_key_for_mapping(rkey)?);
                }
                generated.insert(mapping_name.clone(), Value::Object(sorted(entries)));
                let lookup = lookup_key(&referenced, &loop_var);
                set_prop_value(
                    props,
                    prop,
                    json!({"Fn::FindInMap": [mapping_name, lookup, leaf_name]}),
                );
            } else {
                // `_merge_static_artifact_path`.
                let Some(expanded) = expanded_key(rkey, &loop_var, &collection, outer) else {
                    continue;
                };
                if !outputs.built(&expanded) {
                    continue;
                }
                if let Some(v) = artifact_value(modified, &expanded, prop) {
                    set_prop_value(props, prop, v);
                }
            }
        }

        // Auto dependency layer references of the expanded functions.
        let layer_entries = foreach_layer_mappings(rkey, &loop_var, &collection, modified, outer);
        if !layer_entries.is_empty() {
            let layer_mapping_name = format!("SAMLayers{nesting_path}");
            generated.insert(
                layer_mapping_name.clone(),
                Value::Object(sorted(layer_entries)),
            );
            let key_value = Value::String(rkey.clone());
            let referenced: Outer = outer
                .iter()
                .filter(|(v, _)| contains_loop_variable(&key_value, v))
                .cloned()
                .collect();
            let lookup = lookup_key(&referenced, &loop_var);
            let entry = json!({"Fn::GetAtt": [NESTED_STACK_NAME,
                {"Fn::FindInMap": [layer_mapping_name, lookup, "LayerOutputKey"]}]});
            // shortcut: a non-list `Layers` makes upstream's `.append` raise; it is left
            // untouched here.
            if let Value::Array(a) = props
                .entry("Layers")
                .or_insert_with(|| Value::Array(Vec::new()))
            {
                a.push(entry);
            }
        }
    }
    Ok(generated)
}

/// `{"Ref": var}`, or `Fn::Join` of the referenced outer vars and `var` with `-`.
fn lookup_key(referenced: &Outer, loop_var: &str) -> Value {
    if referenced.is_empty() {
        return json!({"Ref": loop_var});
    }
    let mut parts: Vec<Value> = referenced.iter().map(|(v, _)| json!({"Ref": v})).collect();
    parts.push(json!({"Ref": loop_var}));
    json!({"Fn::Join": ["-", parts]})
}

/// `_count_dynamic_properties`: per leaf name, how many body resources use it dynamically.
fn count_dynamic_properties(
    body: &Map<String, Value>,
    loop_var: &str,
    collection: &[String],
) -> HashMap<String, usize> {
    let mut count = HashMap::new();
    if collection.is_empty() {
        return count;
    }
    for (k, r) in body {
        if is_foreach_key(k) {
            continue;
        }
        let Some(r) = r.as_object() else { continue };
        let rtype = r.get("Type").and_then(Value::as_str).unwrap_or("");
        let Some(Value::Object(props)) = r.get("Properties") else {
            continue;
        };
        for p in resolve_property_paths(artifact_properties(rtype).unwrap_or(&[]), props) {
            if get_prop_value(props, p).is_some_and(|v| contains_loop_variable(v, loop_var)) {
                *count.entry(leaf(p).to_owned()).or_insert(0) += 1;
            }
        }
    }
    count
}

/// `_build_expanded_key`: the key with every loop's first value substituted.
fn expanded_key(key: &str, loop_var: &str, collection: &[String], outer: &Outer) -> Option<String> {
    let first = collection.first()?;
    let mut k = key.to_owned();
    for (v, c) in outer {
        k = substitute_loop_variable(&k, v, c.first()?);
    }
    Some(substitute_loop_variable(&k, loop_var, first))
}

/// `_get_artifact_value`.
fn artifact_value(modified: &Map<String, Value>, expanded: &str, prop: &str) -> Option<Value> {
    let props = modified.get(expanded)?.as_object()?.get("Properties");
    match props {
        Some(Value::Object(p)) => get_prop_value(p, prop).cloned(),
        None => None,
        Some(_) => None,
    }
}

/// Every combination of the outer collections, in `itertools.product` order.
fn product(outer: &Outer) -> Vec<Vec<&str>> {
    outer.iter().fold(vec![Vec::new()], |acc, (_, c)| {
        acc.iter()
            .flat_map(|p| {
                c.iter().map(move |v| {
                    let mut n = p.clone();
                    n.push(v.as_str());
                    n
                })
            })
            .collect()
    })
}

fn expand_with(key: &str, outer: &Outer, combo: &[&str], loop_var: &str, value: &str) -> String {
    let mut k = key.to_owned();
    for ((v, _), o) in outer.iter().zip(combo) {
        k = substitute_loop_variable(&k, v, o);
    }
    substitute_loop_variable(&k, loop_var, value)
}

/// `_collect_dynamic_mapping_entries` (with `_collect_nested_mapping_entry`).
#[allow(clippy::too_many_arguments)]
fn dynamic_mapping_entries(
    key: &str,
    prop: &str,
    loop_var: &str,
    collection: &[String],
    modified: &Map<String, Value>,
    outer: &Outer,
    referenced: &Outer,
    outputs: &BuildOutputs,
) -> Map<String, Value> {
    let leaf_name = leaf(prop);
    let mut entries = Map::new();
    let compound: Vec<&str> = referenced.iter().map(|(v, _)| v.as_str()).collect();
    for value in collection {
        if outer.is_empty() {
            let expanded = substitute_loop_variable(key, loop_var, value);
            if !outputs.built(&expanded) {
                continue;
            }
            if let Some(v) = artifact_value(modified, &expanded, prop) {
                entries.insert(value.clone(), json!({ leaf_name: v }));
            }
            continue;
        }
        for combo in product(outer) {
            let expanded = expand_with(key, outer, &combo, loop_var, value);
            if !outputs.built(&expanded) {
                continue;
            }
            let Some(v) = artifact_value(modified, &expanded, prop) else {
                continue;
            };
            let mapping_key = if compound.is_empty() {
                value.clone()
            } else {
                let mut parts: Vec<&str> = outer
                    .iter()
                    .zip(&combo)
                    .filter(|((ov, _), _)| compound.contains(&ov.as_str()))
                    .map(|(_, o)| *o)
                    .collect();
                parts.push(value);
                parts.join("-")
            };
            entries
                .entry(mapping_key)
                .or_insert_with(|| json!({ leaf_name: v }));
        }
    }
    entries
}

/// `_collect_foreach_layer_mappings`.
fn foreach_layer_mappings(
    key: &str,
    loop_var: &str,
    collection: &[String],
    modified: &Map<String, Value>,
    outer: &Outer,
) -> Map<String, Value> {
    let mut entries = Map::new();
    for value in collection {
        if outer.is_empty() {
            let expanded = substitute_loop_variable(key, loop_var, value);
            if let Some(o) = nested_stack_layer_output(modified, &expanded) {
                entries.insert(value.clone(), json!({"LayerOutputKey": o}));
            }
            continue;
        }
        for combo in product(outer) {
            let expanded = expand_with(key, outer, &combo, loop_var, value);
            if let Some(o) = nested_stack_layer_output(modified, &expanded) {
                entries.insert(value.clone(), json!({"LayerOutputKey": o}));
                break;
            }
        }
    }
    entries
}

/// `_extract_nested_stack_layer_output`: `Outputs.<LayerId>` of the first
/// `Fn::GetAtt: [AwsSamAutoDependencyLayerNestedStack, ...]` in `Layers`.
fn nested_stack_layer_output(modified: &Map<String, Value>, expanded: &str) -> Option<String> {
    let layers = modified
        .get(expanded)?
        .as_object()?
        .get("Properties")?
        .as_object()?
        .get("Layers")?
        .as_array()?;
    layers.iter().find_map(|l| {
        let ga = l.as_object()?.get("Fn::GetAtt")?.as_array()?;
        (ga.len() == 2 && ga[0] == NESTED_STACK_NAME)
            .then(|| ga[1].as_str().map(str::to_owned))
            .flatten()
    })
}

/// `_copy_artifact_paths`: every artifact property of the type set in `modified`.
fn copy_artifact_paths(original: &mut Value, modified: &Value) {
    let Some(o) = original.as_object_mut() else {
        return;
    };
    let rtype = o.get("Type").and_then(Value::as_str).unwrap_or("");
    let Some(names) = artifact_properties(rtype) else {
        return;
    };
    let empty = Map::new();
    let mprops = modified
        .get("Properties")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let Some(Value::Object(props)) = o.get_mut("Properties") else {
        return;
    };
    for n in names {
        if let Some(v) = get_prop_value(mprops, n) {
            set_prop_value(props, n, v.clone());
        }
    }
}

/// `_update_sam_mappings_relative_paths` (`commands/_utils/template.py`): rebases the
/// artifact paths in the SAM-generated Mappings (`SAMCodeUri<Loops>`, ...) of a Language
/// Extensions build. `resolve` is the caller's relative-path rebase (`None` keeps the value).
pub fn update_sam_mappings_relative_paths(
    doc: &mut Value,
    resolve: impl Fn(&Value) -> Option<String>,
) {
    let Some(mappings) = doc.get_mut("Mappings").and_then(Value::as_object_mut) else {
        return;
    };
    for (name, entries) in mappings.iter_mut() {
        if !crate::utils::is_sam_generated_mapping(name) {
            continue;
        }
        let Some(entries) = entries.as_object_mut() else {
            continue;
        };
        for values in entries.values_mut().filter_map(Value::as_object_mut) {
            for (prop, value) in values.iter_mut() {
                if !is_artifact_path_property(prop) {
                    continue;
                }
                let Some(updated) = resolve(value) else {
                    continue;
                };
                // A Docker image reference is not a local path: only a local file is
                // rebased (relative to the process cwd, as upstream).
                if prop == "ImageUri" && !std::path::Path::new(&updated).is_file() {
                    continue;
                }
                *value = Value::String(updated);
            }
        }
    }
}

/// The `Fn::ForEach::` branch of `_update_relative_paths`: `update_resource` on every body
/// resource of the loop `v`, through nested loops. A malformed loop is left as written.
pub fn update_foreach_relative_paths<F: FnMut(&mut Value)>(v: &mut Value, update_resource: &mut F) {
    let Some(list) = v.as_array_mut() else { return };
    if list.len() < FOREACH_REQUIRED_ELEMENTS {
        return;
    }
    let Some(out) = list[2].as_object_mut() else {
        return;
    };
    for (key, r) in out.iter_mut() {
        if is_foreach_key(key) {
            update_foreach_relative_paths(r, update_resource);
        } else if r.is_object() {
            update_resource(r);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn outputs<'a>(a: &'a BTreeSet<String>, s: &'a BTreeSet<String>) -> BuildOutputs<'a> {
        BuildOutputs {
            artifacts: a,
            stack_outputs: s,
            stack_path: "",
        }
    }

    #[test]
    fn static_codeuri_takes_first_iteration_and_regular_resources_copy() {
        let original = obj(json!({"Resources": {
            "Fn::ForEach::F": ["N", ["A", "B"], {"${N}Fn": {"Type": "AWS::Serverless::Function",
                "Properties": {"CodeUri": "src/", "Handler": "h"}}}],
            "Cfg": {"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": "src/"}}
        }}));
        let modified = obj(json!({"Resources": {
            "AFn": {"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": "b/AFn"}},
            "BFn": {"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": "b/BFn"}},
            "Cfg": {"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": "b/Cfg"}}
        }}));
        let a: BTreeSet<String> = ["AFn", "BFn", "Cfg"].map(String::from).into();
        let s = BTreeSet::new();
        let out = template_for_output(&original, &modified, &Map::new(), &outputs(&a, &s)).unwrap();
        assert_eq!(
            out["Resources"]["Fn::ForEach::F"][2]["${N}Fn"]["Properties"]["CodeUri"],
            "b/AFn"
        );
        assert_eq!(out["Resources"]["Cfg"]["Properties"]["CodeUri"], "b/Cfg");
        assert!(out.get("Mappings").is_none());
    }

    #[test]
    fn relative_path_helpers_rebase_generated_mappings_and_loop_bodies() {
        // Review r9 F3: moved from sam-cli; the caller supplies the path rebase.
        let mut doc = json!({"Mappings": {
            "SAMCodeUriFns": {"A": {"CodeUri": "a/", "Other": "x"}, "B": {"CodeUri": 1}},
            "SAMImageUriFns": {"A": {"ImageUri": "repo:tag"}},
            "Mine": {"A": {"CodeUri": "keep/"}}
        }});
        update_sam_mappings_relative_paths(&mut doc, |v| v.as_str().map(|s| format!("../{s}")));
        assert_eq!(
            doc["Mappings"]["SAMCodeUriFns"]["A"],
            json!({"CodeUri": "../a/", "Other": "x"})
        );
        assert_eq!(doc["Mappings"]["SAMCodeUriFns"]["B"]["CodeUri"], 1);
        assert_eq!(
            doc["Mappings"]["SAMImageUriFns"]["A"]["ImageUri"],
            "repo:tag"
        );
        assert_eq!(doc["Mappings"]["Mine"]["A"]["CodeUri"], "keep/");

        let mut lp = json!(["N", ["A"], {"${N}Fn": {"T": 1},
            "Fn::ForEach::In": ["M", ["X"], {"${M}Fn": {"T": 2}}], "Bad": "s"}]);
        let mut seen = Vec::new();
        update_foreach_relative_paths(&mut lp, &mut |r| {
            seen.push(r["T"].clone());
            r["T"] = json!(0);
        });
        assert_eq!(seen, [json!(1), json!(2)]);
        assert_eq!(lp[2]["Fn::ForEach::In"][2]["${M}Fn"]["T"], 0);
        let mut bad = json!(["N", ["A"]]);
        update_foreach_relative_paths(&mut bad, &mut |_| panic!("malformed loop"));
    }

    #[test]
    fn body_without_properties_still_gets_its_layer_mapping() {
        // Review r9 F6: upstream's detached `{}` keeps `_collect_foreach_layer_mappings`.
        let original = obj(json!({"Resources": {
            "Fn::ForEach::F": ["N", ["A", "B"], {"${N}Fn": {"Type": "AWS::Serverless::Function"}}]
        }}));
        let layer = |id: &str| {
            json!({"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": format!("b/{id}"),
                "Layers": [{"Fn::GetAtt": [NESTED_STACK_NAME, format!("{id}DepLayer")]}]}})
        };
        let modified = obj(json!({"Resources": {"AFn": layer("AFn"), "BFn": layer("BFn")}}));
        let a: BTreeSet<String> = ["AFn", "BFn"].map(String::from).into();
        let s = BTreeSet::new();
        let out = template_for_output(&original, &modified, &Map::new(), &outputs(&a, &s)).unwrap();
        assert_eq!(
            out["Mappings"]["SAMLayersF"],
            json!({"A": {"LayerOutputKey": "AFnDepLayer"}, "B": {"LayerOutputKey": "BFnDepLayer"}})
        );
        // The `Layers` append went to the detached mapping, as upstream.
        assert!(out["Resources"]["Fn::ForEach::F"][2]["${N}Fn"]
            .get("Properties")
            .is_none());
    }

    #[test]
    fn nested_dynamic_codeuri_generates_mapping() {
        let original = obj(json!({"Resources": {
            "Fn::ForEach::Envs": ["E", ["dev", "prod"], {
                "Fn::ForEach::Svcs": ["S", ["U", "O"], {"${E}${S}Fn": {
                    "Type": "AWS::Serverless::Function",
                    "Properties": {"CodeUri": "./s/${S}"}}}]}]
        }}));
        let mut res = Map::new();
        for e in ["dev", "prod"] {
            for s in ["U", "O"] {
                res.insert(
                    format!("{e}{s}Fn"),
                    json!({"Properties": {"CodeUri": format!("b/{e}{s}Fn")}}),
                );
            }
        }
        let modified = obj(json!({ "Resources": res }));
        let a: BTreeSet<String> = res.keys().cloned().collect();
        let s = BTreeSet::new();
        let out = template_for_output(&original, &modified, &Map::new(), &outputs(&a, &s)).unwrap();
        // Only the inner variable is referenced: keyed by it, first outer combo wins.
        assert_eq!(
            out["Mappings"]["SAMCodeUriEnvsSvcs"],
            json!({"U": {"CodeUri": "b/devUFn"}, "O": {"CodeUri": "b/devOFn"}})
        );
        // A generated mapping is a plain dict upstream: dumped with sorted keys.
        let keys: Vec<&String> = out["Mappings"]["SAMCodeUriEnvsSvcs"]
            .as_object()
            .unwrap()
            .keys()
            .collect();
        assert_eq!(keys, ["O", "U"]);
        assert_eq!(
            out["Resources"]["Fn::ForEach::Envs"][2]["Fn::ForEach::Svcs"][2]["${E}${S}Fn"]
                ["Properties"]["CodeUri"],
            json!({"Fn::FindInMap": ["SAMCodeUriEnvsSvcs", {"Ref": "S"}, "CodeUri"]})
        );
    }

    #[test]
    fn unbuilt_inline_code_is_left_as_written() {
        let body = json!({"${N}W": {"Type": "AWS::Lambda::Function",
            "Properties": {"Code": {"ZipFile": {"Fn::Sub": "${N} ${AWS::Region}"}}}}});
        let original = obj(json!({"Resources": {"Fn::ForEach::W": ["N", ["A"], body]}}));
        let modified = obj(json!({"Resources": {"AW": {"Type": "AWS::Lambda::Function",
            "Properties": {"Code": {"ZipFile": "A us-east-1"}}}}}));
        let a = BTreeSet::new();
        let out = template_for_output(&original, &modified, &Map::new(), &outputs(&a, &a)).unwrap();
        assert_eq!(out, original);
    }
}
