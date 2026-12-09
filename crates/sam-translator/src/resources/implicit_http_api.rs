//! ImplicitHttpApiPlugin (upstream `plugins/api/implicit_http_api_plugin.py` and its
//! `ImplicitApiPlugin` base in `implicit_api_plugin.py`) and the HttpApi half of
//! DefaultDefinitionBodyPlugin (`plugins/api/default_definition_body_plugin.py`).

use std::collections::BTreeSet;

use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use crate::deployment_preference::make_combined_condition;
use crate::error::{Cause, Error, InvalidDocument, TResult};
use crate::model::{expect, expect_some, At, Expected};
use crate::resources::http_api_event::api_id_string;
use crate::resources::open_api::{self, make_conditional, OpenApiEditor};
use crate::util::truthy;

const HTTP_API: &str = "AWS::Serverless::HttpApi";
const IMPLICIT_API_LOGICAL_ID: &str = "ServerlessHttpApi";
const IMPLICIT_API_CONDITION: &str = "ServerlessHttpApiCondition";
const API_ID_PROPERTY: &str = "ApiId";

fn resources_mut(template: &mut Value) -> &mut Map<String, Value> {
    template["Resources"].as_object_mut().expect("validated")
}

/// `SamResource(...).properties` as a mutable map, created when missing.
fn properties_mut(resource: &mut Value) -> Option<&mut Map<String, Value>> {
    let r = resource.as_object_mut()?;
    r.entry("Properties")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
}

/// DefaultDefinitionBodyPlugin for `AWS::Serverless::HttpApi` (OpenAPI skeleton).
pub fn add_default_definition_bodies(template: &mut Value) -> TResult<()> {
    for id in crate::resources::sam_resource_types(template)? {
        let r = &mut resources_mut(template)[&id];
        if r.get("Type").and_then(Value::as_str) != Some(HTTP_API) {
            continue;
        }
        let props = r.get("Properties");
        if props
            .and_then(|p| p.get("DefinitionBody"))
            .is_some_and(truthy)
            || props
                .and_then(|p| p.get("DefinitionUri"))
                .is_some_and(truthy)
        {
            continue;
        }
        let Some(p) = properties_mut(r) else { continue };
        p.insert("DefinitionBody".into(), OpenApiEditor::gen_skeleton());
        p.insert("__MANAGE_SWAGGER".into(), Value::Bool(true));
    }
    Ok(())
}

/// `ImplicitApiPlugin` state: `{api_id: {path: {method: condition}}}` and the
/// policies of the resources whose events reference each API.
#[derive(Default)]
struct State {
    conditions: IndexMap<String, IndexMap<String, IndexMap<String, Option<String>>>>,
    deletion_policies: IndexMap<String, Vec<Value>>,
    update_replace_policies: IndexMap<String, Vec<Value>>,
}

/// `ImplicitHttpApiPlugin.on_before_transform_template`.
pub fn on_before_transform_template(
    template: &mut Value,
    api_state: &mut crate::resources::api_state::State,
) -> TResult<()> {
    let existing = resources_mut(template)
        .get(IMPLICIT_API_LOGICAL_ID)
        .cloned();
    resources_mut(template).insert(
        IMPLICIT_API_LOGICAL_ID.into(),
        json!({
            "Type": HTTP_API,
            "Properties": {
                "DefinitionBody": OpenApiEditor::gen_skeleton(),
                "__MANAGE_SWAGGER": true,
            },
        }),
    );
    // `template.set` of a new id is an insert into the Resources `Py27Dict`: it may resize
    // the table and so reorder every resource, including the iteration below.
    if existing.is_none() {
        api_state.resource_added(resources_mut(template), IMPLICIT_API_LOGICAL_ID);
    }
    // The implicit API's Properties are plain dicts; a converted user-defined one comes
    // back as its `copy.deepcopy` if it is restored below.
    let existing_converted = api_state.http_is_converted(IMPLICIT_API_LOGICAL_ID);
    api_state.http_unconverted(IMPLICIT_API_LOGICAL_ID);

    let mut st = State::default();
    let mut errors: Vec<Cause> = Vec::new();
    for id in crate::resources::sam_resource_types(template)? {
        let r = &template["Resources"][&id];
        let ty = r.get("Type").and_then(Value::as_str).unwrap_or("");
        let globals_section = match ty {
            "AWS::Serverless::Function" => "Function",
            "AWS::Serverless::StateMachine" => "StateMachine",
            _ => continue,
        };
        // `api_events = Py27Dict()` filled in Events iteration order.
        let events: Vec<String> = match r.get("Properties").and_then(|p| p.get("Events")) {
            Some(Value::Object(ev)) => {
                let mut keys = sam_template::py27::Py27Keys::new();
                ev.iter()
                    .filter(|(_, e)| {
                        truthy(e) && e.get("Type").and_then(Value::as_str) == Some("HttpApi")
                    })
                    .for_each(|(k, _)| keys.add(k.clone()));
                keys.keys()
            }
            _ => continue,
        };
        if events.is_empty() {
            continue;
        }
        let condition = r
            .get("Condition")
            .filter(|c| !c.is_null())
            .map(crate::pyrepr::str_);
        let deletion = r.get("DeletionPolicy").cloned().unwrap_or(Value::Null);
        let update_replace = r.get("UpdateReplacePolicy").cloned().unwrap_or(Value::Null);
        let res = process_api_events(
            template,
            &id,
            globals_section,
            &events,
            condition.as_deref(),
            deletion,
            update_replace,
            &mut st,
        );
        match res {
            Ok(()) => {
                crate::resources::api_plugins::events_updated(template, api_state, &id, &events)
            }
            Err(Error::Cause(c)) if c.is_event() => errors.push(c.into_resource(&id)),
            Err(e) => return Err(e),
        }
    }

    maybe_add_condition_to_implicit_api(template, &st);
    maybe_add_policy(
        template,
        &st.deletion_policies,
        "DeletionPolicy",
        &["Retain", "Delete"],
    );
    maybe_add_policy(
        template,
        &st.update_replace_policies,
        "UpdateReplacePolicy",
        &["Retain", "Snapshot", "Delete"],
    );
    maybe_add_conditions_to_implicit_api_paths(template, &st)?;
    maybe_remove_implicit_api(template, existing, existing_converted, api_state);

    if errors.is_empty() {
        Ok(())
    } else {
        Err(Error::Document(InvalidDocument::new(errors)))
    }
}

/// `ImplicitHttpApiPlugin._process_api_events`.
#[allow(clippy::too_many_arguments)]
fn process_api_events(
    template: &mut Value,
    function_id: &str,
    globals_section: &str,
    events: &[String],
    condition: Option<&str>,
    deletion: Value,
    update_replace: Value,
    st: &mut State,
) -> TResult<()> {
    for event_id in events {
        let event = &template["Resources"][function_id]["Properties"]["Events"][event_id];
        let props = match event.get("Properties") {
            None => Value::Object(Map::new()),
            Some(p) => p.clone(),
        };
        let Value::Object(mut props) = props else {
            return Err(Cause::invalid_event(Some(event_id), "Properties should be a map.").into());
        };

        add_tags_to_implicit_api_if_necessary(template, &props, function_id, globals_section);
        if !props.contains_key(API_ID_PROPERTY) {
            props.insert(
                API_ID_PROPERTY.into(),
                json!({"Ref": IMPLICIT_API_LOGICAL_ID}),
            );
        }
        let path_v = props
            .get("Path")
            .cloned()
            .unwrap_or_else(|| Value::from(""));
        let method_v = props
            .get("Method")
            .cloned()
            .unwrap_or_else(|| Value::from(""));
        if !truthy(&path_v) && !truthy(&method_v) {
            props.insert("Path".into(), Value::from(open_api::DEFAULT_PATH));
            props.insert("Method".into(), Value::from(open_api::X_ANY_METHOD));
        }
        // The event's Properties are edited in place upstream.
        template["Resources"][function_id]["Properties"]["Events"][event_id]["Properties"] =
            Value::Object(props.clone());

        let (api_id, path, method) = validate_api_event(event_id, &props)?;
        let conds = st.conditions.entry(api_id.clone()).or_default();
        conds
            .entry(path.clone())
            .or_default()
            .insert(method.clone(), condition.map(str::to_owned));
        st.deletion_policies
            .entry(api_id.clone())
            .or_default()
            .push(deletion.clone());
        st.update_replace_policies
            .entry(api_id.clone())
            .or_default()
            .push(update_replace.clone());

        add_api_to_swagger(template, event_id, &api_id, &path, &method)?;
        if props.contains_key("RouteSettings") {
            add_route_settings_to_api(
                template, event_id, &props, &api_id, &path, &method, condition,
            )?;
        }
    }
    Ok(())
}

/// `_add_tags_to_implicit_api_if_necessary`.
fn add_tags_to_implicit_api_if_necessary(
    template: &mut Value,
    props: &Map<String, Value>,
    function_id: &str,
    globals_section: &str,
) {
    if props.contains_key(API_ID_PROPERTY) {
        return;
    }
    let empty = Value::Object(Map::new());
    let globals = template
        .get("Globals")
        .filter(|g| truthy(g))
        .and_then(|g| g.get(globals_section))
        .filter(|g| truthy(g))
        .unwrap_or(&empty);
    let fprops = template["Resources"][function_id]
        .get("Properties")
        .unwrap_or(&empty);
    let or = |k: &str| {
        fprops
            .get(k)
            .filter(|v| truthy(v))
            .or_else(|| globals.get(k))
            .cloned()
    };
    let should_propagate = or("PropagateTags");
    let tags = or("Tags");
    if !(tags.as_ref().is_some_and(truthy) && should_propagate.as_ref().is_some_and(truthy)) {
        return;
    }
    let Some(implicit) = resources_mut(template)
        .get_mut(IMPLICIT_API_LOGICAL_ID)
        .and_then(properties_mut)
    else {
        return;
    };
    let t = implicit
        .entry("Tags")
        .or_insert_with(|| Value::Object(Map::new()));
    if let (Value::Object(t), Some(Value::Object(new))) = (t, tags) {
        t.extend(new);
    }
    implicit.insert("PropagateTags".into(), Value::Bool(true));
}

/// `_validate_api_event`.
fn validate_api_event(
    event_id: &str,
    props: &Map<String, Value>,
) -> TResult<(String, String, String)> {
    let api_id = api_id_string(props.get(API_ID_PROPERTY));
    let path = props.get("Path").filter(|v| !v.is_null());
    let method = props.get("Method").filter(|v| !v.is_null());
    let at = At::Event(event_id);
    expect_some(path, at, "Path", None)?;
    expect_some(method, at, "Method", None)?;
    let api_id = expect(api_id.as_ref(), at, API_ID_PROPERTY, Expected::String, None)?;
    let path = expect(path, at, "Path", Expected::String, None)?;
    let method = expect(method, at, "Method", Expected::String, None)?;
    Ok((
        api_id.as_str().unwrap().to_owned(),
        path.as_str().unwrap().to_owned(),
        method.as_str().unwrap().to_owned(),
    ))
}

/// `_add_api_to_swagger`.
fn add_api_to_swagger(
    template: &mut Value,
    event_id: &str,
    api_id: &str,
    path: &str,
    method: &str,
) -> TResult<()> {
    let Some(resource) = resources_mut(template).get_mut(api_id) else {
        return Err(Cause::invalid_event(
            Some(event_id),
            &format!(
                "{API_ID_PROPERTY} must be a valid reference to an '{HTTP_API}' resource in same template."
            ),
        )
        .into());
    };
    let Some(Value::Object(props)) = resource.get_mut("Properties") else {
        return Ok(());
    };
    if !props
        .get("DefinitionBody")
        .is_some_and(OpenApiEditor::is_valid)
    {
        return Ok(());
    }
    if !props.get("__MANAGE_SWAGGER").is_some_and(truthy) {
        return Ok(());
    }
    // `properties["DefinitionBody"] = editor.openapi`, edited in place.
    let body = props.get_mut("DefinitionBody").expect("checked above");
    OpenApiEditor::edit_in_place(body, path, &mut (), |editor, _| {
        editor.add_path(path, method)
    })
}

/// `_add_route_settings_to_api`.
#[allow(clippy::too_many_arguments)]
fn add_route_settings_to_api(
    template: &mut Value,
    event_id: &str,
    props: &Map<String, Value>,
    api_id: &str,
    path: &str,
    method: &str,
    condition: Option<&str>,
) -> TResult<()> {
    let route = if method == open_api::X_ANY_METHOD {
        path.to_owned()
    } else {
        format!("{} {path}", method.to_uppercase())
    };
    let Some(resource) = resources_mut(template).get_mut(api_id) else {
        return Ok(());
    };
    let is_sam = resource
        .get("Type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.starts_with("AWS::Serverless::"));
    let has_props = resource.get("Properties").is_some_and(Value::is_object);
    let mut api_rs = resource
        .get("Properties")
        .and_then(|p| p.get("RouteSettings"))
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    expect(
        Some(&api_rs),
        At::Resource(api_id),
        "RouteSettings",
        Expected::Map,
        None,
    )?;
    let raw = props
        .get("RouteSettings")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let event_rs = match condition.filter(|c| !c.is_empty()) {
        Some(c) => make_conditional(&Value::from(c), raw),
        None => raw,
    };
    let event_rs = expect(
        Some(&event_rs),
        At::Event(event_id),
        "RouteSettings",
        Expected::Map,
        None,
    )?
    .as_object()
    .unwrap()
    .clone();
    let slot = api_rs
        .as_object_mut()
        .unwrap()
        .entry(route)
        .or_insert_with(|| Value::Object(Map::new()));
    if let Value::Object(s) = slot {
        s.extend(event_rs);
    }
    if is_sam || has_props {
        if let Some(p) = properties_mut(resource) {
            p.insert("RouteSettings".into(), api_rs);
        }
    }
    Ok(())
}

/// `_maybe_add_condition_to_implicit_api`.
fn maybe_add_condition_to_implicit_api(template: &mut Value, st: &State) {
    let Some(paths) = st
        .conditions
        .get(IMPLICIT_API_LOGICAL_ID)
        .filter(|p| !p.is_empty())
    else {
        return;
    };
    let all: BTreeSet<Option<String>> = paths.values().flat_map(|m| m.values().cloned()).collect();
    if all.is_empty() || all.contains(&None) {
        return;
    }
    let conds: Vec<String> = all.into_iter().flatten().collect();
    let r = &mut resources_mut(template)[IMPLICIT_API_LOGICAL_ID];
    if conds.len() == 1 {
        r["Condition"] = Value::from(conds[0].clone());
    } else {
        r["Condition"] = Value::from(IMPLICIT_API_CONDITION);
        add_combined_condition(template, IMPLICIT_API_CONDITION, conds);
    }
}

/// `_add_combined_condition_to_template` (`conditions` are already sorted).
fn add_combined_condition(template: &mut Value, name: &str, conditions: Vec<String>) {
    let Some(new) = make_combined_condition(conditions, name) else {
        return;
    };
    let t = template.as_object_mut().unwrap();
    let c = t
        .entry("Conditions")
        .or_insert_with(|| Value::Object(Map::new()));
    if let Value::Object(c) = c {
        c.extend(new);
    }
}

/// `_maybe_add_deletion_policy_to_implicit_api` / `_maybe_add_update_replace_policy_...`:
/// the first of `order` that any referencing resource uses.
fn maybe_add_policy(
    template: &mut Value,
    policies: &IndexMap<String, Vec<Value>>,
    attribute: &str,
    order: &[&str],
) {
    let Some(list) = policies
        .get(IMPLICIT_API_LOGICAL_ID)
        .filter(|l| !l.is_empty())
    else {
        return;
    };
    if !list.iter().any(truthy) {
        return;
    }
    if let Some(p) = order
        .iter()
        .find(|o| list.iter().any(|v| v.as_str() == Some(o)))
    {
        resources_mut(template)[IMPLICIT_API_LOGICAL_ID][attribute] = Value::from(*p);
    }
}

/// `_maybe_add_conditions_to_implicit_api_paths`.
fn maybe_add_conditions_to_implicit_api_paths(template: &mut Value, st: &State) -> TResult<()> {
    for api_id in crate::resources::sam_resource_types(template)? {
        let r = &template["Resources"][&api_id];
        if r.get("Type").and_then(Value::as_str) != Some(HTTP_API) {
            continue;
        }
        let Some(props) = r.get("Properties") else {
            continue;
        };
        if !props.get("__MANAGE_SWAGGER").is_some_and(truthy) {
            continue;
        }
        let mut editor = OpenApiEditor::new(props.get("DefinitionBody"))?;
        let mut new_conditions: Vec<(String, Vec<String>)> = Vec::new();
        for path in editor.iter_on_path() {
            let all: BTreeSet<Option<String>> = st
                .conditions
                .get(&api_id)
                .and_then(|p| p.get(&path))
                .map(|m| m.values().cloned().collect())
                .unwrap_or_default();
            if all.is_empty() || all.contains(&None) {
                continue;
            }
            let conds: Vec<String> = all.into_iter().flatten().collect();
            if conds.len() == 1 {
                editor.make_path_conditional(&path, &conds[0]);
            } else {
                let name = format!(
                    "{api_id}{}PathCondition",
                    path.replace('/', "SLASH")
                        .replace('{', "OB")
                        .replace('}', "CB")
                );
                new_conditions.push((name.clone(), conds));
                editor.make_path_conditional(&path, &name);
            }
        }
        // The editor borrows the template's body until `openapi`. The conditions go to the
        // template's `Conditions`, so adding them after that changes nothing.
        let body = editor.openapi();
        for (name, conds) in new_conditions {
            add_combined_condition(template, &name, conds);
        }
        if let Some(p) = properties_mut(&mut resources_mut(template)[&api_id]) {
            p.insert("DefinitionBody".into(), body);
        }
    }
    Ok(())
}

/// `_maybe_remove_implicit_api`.
fn maybe_remove_implicit_api(
    template: &mut Value,
    existing: Option<Value>,
    existing_converted: bool,
    api_state: &mut crate::resources::api_state::State,
) {
    let resources = resources_mut(template);
    let empty = resources
        .get(IMPLICIT_API_LOGICAL_ID)
        .and_then(|r| r.get("Properties"))
        .and_then(|p| p.get("DefinitionBody"))
        .and_then(|b| b.get("paths"))
        .is_some_and(|p| p.as_object().is_some_and(Map::is_empty));
    if !empty {
        return;
    }
    match existing {
        Some(mut e) => {
            // `template.set(id, SamResource)` writes `Properties` back for SAM types.
            let is_sam = e
                .get("Type")
                .and_then(Value::as_str)
                .is_some_and(|t| crate::resources::lookup(t).is_some());
            if is_sam {
                properties_mut(&mut e);
            }
            if existing_converted {
                let props = e.get("Properties").and_then(Value::as_object);
                let at = |path: &[&str]| {
                    let mut v = props?;
                    for k in path {
                        v = v.get(*k)?.as_object()?;
                    }
                    let keys = v.keys().cloned().collect::<Vec<_>>();
                    Some((path.iter().map(|k| (*k).to_owned()).collect(), keys))
                };
                let snapshot = [
                    &[][..],
                    &["Tags"],
                    &["CorsConfiguration"],
                    &["Auth", "Authorizers"],
                ]
                .into_iter()
                .filter_map(at)
                .collect();
                api_state.http_restored_from_deepcopy(IMPLICIT_API_LOGICAL_ID, snapshot);
            }
            resources.insert(IMPLICIT_API_LOGICAL_ID.into(), e);
        }
        None => {
            // `template.delete`: the key's slot becomes a dummy in the Py27 table.
            resources.shift_remove(IMPLICIT_API_LOGICAL_ID);
            api_state.resource_removed(IMPLICIT_API_LOGICAL_ID);
        }
    }
}
