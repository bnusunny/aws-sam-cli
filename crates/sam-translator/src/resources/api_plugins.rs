//! `to_py27_compatible_template` and the API half of the plugin chain:
//! DefaultDefinitionBodyPlugin, ImplicitRestApiPlugin (with the REST half of the
//! `ImplicitApiPlugin` base), ImplicitHttpApiPlugin and `Globals.fix_openapi_definitions`.

use indexmap::IndexMap;
use sam_template::py27::Py27Keys;
use serde_json::{json, Map, Value};

use crate::error::{Cause, Error, InvalidDocument, TResult};
use crate::model::{self, At, Expected};
use crate::resources::api_state::State;
use crate::resources::implicit_http_api;
use crate::resources::pyval::{Py, PyDict};
use crate::resources::swagger::{regex_matches, SwaggerEditor, OPENAPI_VERSION_3_REGEX};

const API: &str = "AWS::Serverless::Api";
const FUNCTION: &str = "AWS::Serverless::Function";
const STATE_MACHINE: &str = "AWS::Serverless::StateMachine";
const HTTP_API: &str = "AWS::Serverless::HttpApi";
const IMPLICIT_ID: &str = "ServerlessRestApi";
const IMPLICIT_CONDITION: &str = "ServerlessRestApiCondition";

/// DefaultDefinitionBodyPlugin, ImplicitRestApiPlugin and ImplicitHttpApiPlugin, in
/// upstream order. The translator runs `to_py27_compatible_template` first (upstream's
/// `transform()`, before ServerlessAppPlugin); the CLI providers'
/// `SamTranslatorWrapper.run_plugins` does not, so their dicts keep plain insertion order.
pub fn before_transform_template(template: &mut Value, state: &mut State) -> TResult<()> {
    add_default_definition_bodies(template, state);
    implicit_http_api::add_default_definition_bodies(template)?;
    implicit_rest_api(template, state)?;
    implicit_http_api::on_before_transform_template(template, state)
}

/// `function.properties["Events"].update(api_events)`.
pub(crate) fn events_updated(
    template: &mut Value,
    state: &mut State,
    fid: &str,
    api_events: &[String],
) {
    if let Some(Value::Object(events)) = resources_mut(template)
        .get_mut(fid)
        .and_then(|r| r.get_mut("Properties"))
        .and_then(|p| p.get_mut("Events"))
    {
        state.events_updated(fid, events, api_events);
    }
}

fn resources_mut(t: &mut Value) -> &mut Map<String, Value> {
    t["Resources"].as_object_mut().expect("validated")
}

fn type_of(r: &Value) -> Option<&str> {
    r.get("Type").and_then(Value::as_str)
}

/// `to_py27_compatible_template`: what matters here is iteration order (Resources and
/// Events become `Py27Dict`s) and the provenance of API properties.
pub(crate) fn to_py27_compatible_template(template: &mut Value, state: &mut State) {
    if !sam_template::py27::template_needs_py27(template) {
        return;
    }
    let resources = resources_mut(template);
    for (id, r) in resources.iter_mut() {
        let Some(r) = r.as_object_mut() else { continue };
        let ty = r.get("Type").and_then(Value::as_str).map(str::to_owned);
        let Some(props) = r.get_mut("Properties") else {
            continue;
        };
        match ty.as_deref() {
            Some(API) => {
                // The serde copy mirrors the Py27Dict's iteration order from now on.
                let py = Py::from_template(props);
                *props = py.to_value();
                state.set_props(id, py);
            }
            Some(FUNCTION | STATE_MACHINE) => {
                if let Some(Value::Object(events)) = props.get_mut("Events") {
                    state.track_events(id, events);
                }
            }
            // The serde copy keeps insertion order; `State::http_keys` gives the iteration
            // order wherever upstream's order shows (Tags, Cors, Authorizers, properties).
            Some(HTTP_API) if props.is_object() => state.http_converted(id),
            _ => {}
        }
    }
    state.track_resources(resources);
}

/// DefaultDefinitionBodyPlugin for `AWS::Serverless::Api`.
fn add_default_definition_bodies(template: &mut Value, state: &mut State) {
    let ids: Vec<String> = resources_mut(template)
        .iter()
        .filter(|(_, r)| type_of(r) == Some(API))
        .map(|(id, _)| id.clone())
        .collect();
    for id in ids {
        let resources = resources_mut(template);
        // Edits on a resource without `Properties` land in a throwaway dict upstream.
        if !resources[&id]
            .get("Properties")
            .is_some_and(Value::is_object)
        {
            continue;
        }
        let mut props = state.load(resources, &id);
        let p = props.as_dict_mut().unwrap();
        if p.get("DefinitionBody").is_some_and(Py::truthy)
            || p.get("DefinitionUri").is_some_and(Py::truthy)
        {
            continue;
        }
        p.set("DefinitionBody", SwaggerEditor::gen_skeleton());
        p.set("__MANAGE_SWAGGER", Py::Bool(true));
        state.store(resources, &id, props);
    }
}

/// `{api_id: {path: {method: condition}}}` and the policy lists of the base plugin.
#[derive(Default)]
struct Attrs {
    conditions: IndexMap<String, IndexMap<String, IndexMap<String, Option<Value>>>>,
    deletion: IndexMap<String, Vec<Option<Value>>>,
    update_replace: IndexMap<String, Vec<Option<Value>>>,
}

/// `Api.get_rest_api_id_string`.
pub fn rest_api_id_string(v: Option<&Value>) -> Option<Value> {
    match v {
        Some(Value::Object(m)) if m.contains_key("Ref") => m.get("Ref").cloned(),
        other => other.cloned(),
    }
}

/// `ImplicitRestApiPlugin.on_before_transform_template`.
fn implicit_rest_api(template: &mut Value, state: &mut State) -> TResult<()> {
    let existing = resources_mut(template).get(IMPLICIT_ID).cloned();
    let had_key = existing.is_some();
    // With whether its Properties are a converted `AWS::Serverless::Api`'s `Py27Dict`.
    let existing_props = existing
        .as_ref()
        .filter(|e| e.get("Properties").is_some())
        .map(|_| {
            let converted = state.has_props(IMPLICIT_ID);
            (state.load(resources_mut(template), IMPLICIT_ID), converted)
        });
    let mut implicit_props = PyDict::plain();
    implicit_props.set("StageName", Py::s("Prod"));
    implicit_props.set("DefinitionBody", SwaggerEditor::gen_skeleton());
    implicit_props.set("__MANAGE_SWAGGER", Py::Bool(true));
    {
        let resources = resources_mut(template);
        resources.insert(
            IMPLICIT_ID.into(),
            json!({"Type": API, "Properties": Py::Dict(implicit_props.clone()).to_value()}),
        );
        state.set_props(IMPLICIT_ID, Py::Dict(implicit_props));
        if !had_key {
            state.resource_added(resources, IMPLICIT_ID);
        }
    }

    let mut attrs = Attrs::default();
    let mut errors: Vec<Cause> = Vec::new();
    let ids = crate::resources::sam_resource_types(template)?;
    // Inside this loop the template's API Properties change only through `state`: the
    // loop itself writes only Function / StateMachine `Events`.
    state.track_writes(true);
    for fid in ids {
        let r = &resources_mut(template)[&fid];
        if !matches!(type_of(r), Some(FUNCTION | STATE_MACHINE)) {
            continue;
        }
        let Some(Value::Object(events)) = r.get("Properties").and_then(|p| p.get("Events")) else {
            continue;
        };
        // `api_events = Py27Dict()` filled in Events iteration order.
        let mut api_keys = Py27Keys::new();
        for (eid, e) in events {
            if e.is_object()
                && crate::util::truthy(e)
                && e.get("Type").and_then(Value::as_str) == Some("Api")
            {
                api_keys.add(eid.clone());
            }
        }
        let api_events = api_keys.keys();
        if api_events.is_empty() {
            continue;
        }
        let condition = r.get("Condition").cloned();
        let deletion = r.get("DeletionPolicy").cloned();
        let update_replace = r.get("UpdateReplacePolicy").cloned();
        match process_api_events(
            template,
            state,
            &fid,
            &api_events,
            condition,
            deletion,
            update_replace,
            &mut attrs,
        ) {
            Ok(()) => events_updated(template, state, &fid, &api_events),
            Err(Error::Cause(c)) if c.is_event() => errors.push(c.into_resource(&fid)),
            Err(other) => {
                state.track_writes(false);
                return Err(other);
            }
        }
    }
    state.track_writes(false);

    maybe_add_condition(template, &attrs)?;
    maybe_add_policies(template, &attrs);
    maybe_add_path_conditions(template, state, &attrs)?;
    maybe_remove_implicit(template, state, existing, existing_props);
    if !errors.is_empty() {
        return Err(Error::Document(InvalidDocument::new(errors)));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn process_api_events(
    template: &mut Value,
    state: &mut State,
    fid: &str,
    api_events: &[String],
    condition: Option<Value>,
    deletion: Option<Value>,
    update_replace: Option<Value>,
    attrs: &mut Attrs,
) -> TResult<()> {
    for eid in api_events {
        let event = resources_mut(template)[fid]["Properties"]["Events"][eid].clone();
        let props = event.get("Properties").cloned().unwrap_or(json!({}));
        if !crate::util::truthy(&props) {
            continue;
        }
        model::expect(
            Some(&props),
            At::Event(eid),
            "",
            Expected::Map,
            Some("Properties should be a map."),
        )?;
        add_tags_to_implicit_api(template, state, fid, &props);
        let mut props = props;
        if !props.as_object().unwrap().contains_key("RestApiId") {
            props["RestApiId"] = json!({"Ref": IMPLICIT_ID});
            resources_mut(template)[fid]["Properties"]["Events"][eid]["Properties"] = props.clone();
        }
        // `_validate_api_event`.
        let api_id = rest_api_id_string(props.get("RestApiId"));
        let path = props.get("Path").filter(|v| !v.is_null());
        let method = props.get("Method").filter(|v| !v.is_null());
        model::expect_some(path, At::Event(eid), "Path", None)?;
        model::expect_some(method, At::Event(eid), "Method", None)?;
        let api_id = model::expect(
            api_id.as_ref(),
            At::Event(eid),
            "RestApiId",
            Expected::String,
            None,
        )?
        .as_str()
        .unwrap()
        .to_owned();
        let path = model::expect(path, At::Event(eid), "Path", Expected::String, None)?
            .as_str()
            .unwrap()
            .to_owned();
        let method = model::expect(method, At::Event(eid), "Method", Expected::String, None)?
            .as_str()
            .unwrap()
            .to_owned();
        attrs
            .conditions
            .entry(api_id.clone())
            .or_default()
            .entry(path.clone())
            .or_default()
            .insert(method.clone(), condition.clone());
        attrs
            .deletion
            .entry(api_id.clone())
            .or_default()
            .push(deletion.clone());
        attrs
            .update_replace
            .entry(api_id.clone())
            .or_default()
            .push(update_replace.clone());
        add_api_to_swagger(template, state, eid, &api_id, &Py::u(path), &Py::u(method))?;
    }
    Ok(())
}

/// `_add_tags_to_implicit_api_if_necessary`.
fn add_tags_to_implicit_api(
    template: &mut Value,
    state: &mut State,
    fid: &str,
    event_props: &Value,
) {
    if event_props.get("RestApiId").is_some() {
        return;
    }
    let fprops = template["Resources"][fid]
        .get("Properties")
        .cloned()
        .unwrap_or(json!({}));
    let ty = type_of(&template["Resources"][fid]).unwrap_or_default();
    let gname = if ty == FUNCTION {
        "Function"
    } else {
        "StateMachine"
    };
    let globals = template
        .get("Globals")
        .filter(|g| crate::util::truthy(g))
        .and_then(|g| g.get(gname))
        .filter(|g| crate::util::truthy(g))
        .cloned()
        .unwrap_or(json!({}));
    let pick = |k: &str| {
        fprops
            .get(k)
            .filter(|v| crate::util::truthy(v))
            .or_else(|| globals.get(k))
            .cloned()
    };
    let propagate = pick("PropagateTags").filter(crate::util::truthy);
    let tags = pick("Tags").filter(crate::util::truthy);
    let resources = resources_mut(template);
    let (Some(tags), Some(_)) = (tags, propagate) else {
        return;
    };
    if !resources.contains_key(IMPLICIT_ID) {
        return;
    }
    let mut props = state.load(resources, IMPLICIT_ID);
    let p = props.as_dict_mut().unwrap();
    if !p.contains_key("Tags") {
        p.set("Tags", Py::Dict(PyDict::plain()));
    }
    if let (Some(Py::Dict(t)), Value::Object(new)) = (p.get_mut("Tags"), &tags) {
        for (k, v) in new {
            t.insert_key(k, false, Py::from_plain(v));
        }
    }
    p.set("PropagateTags", Py::Bool(true));
    state.store(resources, IMPLICIT_ID, props);
}

/// `_add_api_to_swagger`.
fn add_api_to_swagger(
    template: &mut Value,
    state: &mut State,
    eid: &str,
    api_id: &str,
    path: &Py,
    method: &Py,
) -> TResult<()> {
    let resources = resources_mut(template);
    let target_type = resources.get(api_id).map(|r| type_of(r).unwrap_or(""));
    if target_type.is_none() || target_type == Some("AWS::Serverless::HttpApi") {
        return Err(Cause::invalid_event(
            Some(eid),
            &format!(
                "RestApiId must be a valid reference to an '{API}' resource in same template."
            ),
        )
        .into());
    }
    if !resources[api_id]
        .get("Properties")
        .is_some_and(Value::is_object)
    {
        return Ok(());
    }
    let mut props = state.load(resources, api_id);
    if !SwaggerEditor::is_valid(props.get("DefinitionBody")) {
        return Ok(());
    }
    if !props.get("__MANAGE_SWAGGER").is_some_and(Py::truthy) {
        return Ok(());
    }
    let mut editor = SwaggerEditor::new(props.get("DefinitionBody"))?;
    editor.add_path(path, method)?;
    props
        .as_dict_mut()
        .unwrap()
        .set("DefinitionBody", editor.swagger());
    state.store(resources, api_id, props);
    Ok(())
}

fn condition_set(conds: impl Iterator<Item = Option<Value>>) -> Vec<Option<Value>> {
    let mut out: Vec<Option<Value>> = Vec::new();
    for c in conds {
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

fn add_combined_condition(
    template: &mut Value,
    name: &str,
    conds: &[Option<Value>],
) -> TResult<()> {
    let mut names: Vec<String> = conds
        .iter()
        .map(|c| crate::pyrepr::str_(c.as_ref().unwrap_or(&Value::Null)))
        .collect();
    names.sort();
    let t = template.as_object_mut().unwrap();
    let c = t
        .entry("Conditions")
        .or_insert_with(|| Value::Object(Map::new()));
    if let (Some(c), Some(new)) = (
        c.as_object_mut(),
        crate::deployment_preference::make_combined_condition(names, name),
    ) {
        c.extend(new);
    }
    Ok(())
}

/// `_maybe_add_condition_to_implicit_api`.
fn maybe_add_condition(template: &mut Value, attrs: &Attrs) -> TResult<()> {
    let Some(api) = attrs.conditions.get(IMPLICIT_ID).filter(|a| !a.is_empty()) else {
        return Ok(());
    };
    let all = condition_set(api.values().flat_map(|m| m.values().cloned()));
    if all.is_empty() || all.contains(&None) {
        return Ok(());
    }
    if all.len() == 1 {
        resources_mut(template)[IMPLICIT_ID]["Condition"] = all[0].clone().unwrap();
    } else {
        resources_mut(template)[IMPLICIT_ID]["Condition"] = Value::from(IMPLICIT_CONDITION);
        add_combined_condition(template, IMPLICIT_CONDITION, &all)?;
    }
    Ok(())
}

/// `_maybe_add_deletion_policy_to_implicit_api` / `_maybe_add_update_replace_policy_...`.
fn maybe_add_policies(template: &mut Value, attrs: &Attrs) {
    let pick = |list: Option<&Vec<Option<Value>>>, order: &[&str]| -> Option<&'static str> {
        let list = list.filter(|l| !l.is_empty())?;
        let present: Vec<&str> = list
            .iter()
            .filter_map(|p| p.as_ref().filter(|v| crate::util::truthy(v)))
            .filter_map(Value::as_str)
            .collect();
        if !list
            .iter()
            .any(|p| p.as_ref().is_some_and(crate::util::truthy))
        {
            return None;
        }
        order
            .iter()
            .find(|o| present.contains(o))
            .map(|o| match *o {
                "Retain" => "Retain",
                "Snapshot" => "Snapshot",
                _ => "Delete",
            })
    };
    if let Some(p) = pick(attrs.deletion.get(IMPLICIT_ID), &["Retain", "Delete"]) {
        resources_mut(template)[IMPLICIT_ID]["DeletionPolicy"] = Value::from(p);
    }
    if let Some(p) = pick(
        attrs.update_replace.get(IMPLICIT_ID),
        &["Retain", "Snapshot", "Delete"],
    ) {
        resources_mut(template)[IMPLICIT_ID]["UpdateReplacePolicy"] = Value::from(p);
    }
}

/// `_maybe_add_conditions_to_implicit_api_paths`.
fn maybe_add_path_conditions(
    template: &mut Value,
    state: &mut State,
    attrs: &Attrs,
) -> TResult<()> {
    let ids = crate::resources::sam_resource_types(template)?;
    for api_id in ids {
        let resources = resources_mut(template);
        if type_of(&resources[&api_id]) != Some(API) {
            continue;
        }
        let mut props = state.load(resources, &api_id);
        if !props.get("__MANAGE_SWAGGER").is_some_and(Py::truthy) {
            continue;
        }
        let mut editor = SwaggerEditor::new(props.get("DefinitionBody"))?;
        let mut combined: Vec<(String, Vec<Option<Value>>)> = Vec::new();
        for path in editor.iter_on_path() {
            let all = condition_set(
                attrs
                    .conditions
                    .get(&api_id)
                    .and_then(|a| a.get(&path))
                    .map(|m| m.values().cloned().collect::<Vec<_>>())
                    .unwrap_or_default()
                    .into_iter(),
            );
            if all.is_empty() || all.contains(&None) {
                continue;
            }
            if all.len() == 1 {
                // The function's Condition was converted to a Py27UniStr.
                editor.make_path_conditional(&path, Py::from_template(all[0].as_ref().unwrap()));
            } else {
                let name = format!(
                    "{api_id}{}PathCondition",
                    path.replace('/', "SLASH")
                        .replace('{', "OB")
                        .replace('}', "CB")
                );
                combined.push((name.clone(), all));
                editor.make_path_conditional(&path, Py::s(name));
            }
        }
        props
            .as_dict_mut()
            .unwrap()
            .set("DefinitionBody", editor.swagger());
        state.store(resources, &api_id, props);
        for (name, all) in combined {
            add_combined_condition(template, &name, &all)?;
        }
    }
    Ok(())
}

/// `_maybe_remove_implicit_api`.
fn maybe_remove_implicit(
    template: &mut Value,
    state: &mut State,
    existing: Option<Value>,
    existing_props: Option<(Py, bool)>,
) {
    let resources = resources_mut(template);
    let Some(r) = resources.get(IMPLICIT_ID) else {
        return;
    };
    let empty = r
        .get("Properties")
        .and_then(|p| p.get("DefinitionBody"))
        .and_then(|b| b.get("paths"))
        .and_then(Value::as_object)
        .is_some_and(Map::is_empty);
    if !empty {
        return;
    }
    match existing {
        Some(e) => {
            resources.insert(IMPLICIT_ID.into(), e);
            match existing_props {
                // `self.existing_implicit_api_resource = copy.deepcopy(...)`: a converted
                // Api's `Py27Dict`s come back re-added in iteration order, which can reorder
                // them (and so the swagger its Deployment id hashes).
                Some((p, true)) => state.store(resources, IMPLICIT_ID, p.deepcopy()),
                Some((p, false)) => state.set_props(IMPLICIT_ID, p),
                None => {}
            }
        }
        None => {
            resources.shift_remove(IMPLICIT_ID);
            state.resource_removed(IMPLICIT_ID);
        }
    }
}

/// `Globals.fix_openapi_definitions` (runs at the end of GlobalsPlugin).
pub fn fix_openapi_definitions(template: &mut Value, state: &mut State) {
    let resources = resources_mut(template);
    let ids: Vec<String> = resources
        .iter()
        .filter(|(_, r)| {
            type_of(r) == Some(API) && r.get("Properties").is_some_and(Value::is_object)
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in ids {
        let mut props = state.load(resources, &id);
        let p = props.as_dict_mut().unwrap();
        let Some(v) = p.get("OpenApiVersion").cloned() else {
            continue;
        };
        if !p.contains_key("__MANAGE_SWAGGER") || !regex_matches(OPENAPI_VERSION_3_REGEX, &v) {
            continue;
        }
        let v = match v {
            Py::Str { .. } => v,
            other => Py::s(crate::resources::swagger::py_str(&other)),
        };
        p.set("OpenApiVersion", v.clone());
        if let Some(Py::Dict(body)) = p.get_mut("DefinitionBody") {
            body.set("openapi", v);
            if body.get("swagger").is_some_and(Py::truthy) {
                body.remove("swagger");
            }
        }
        state.store(resources, &id, props);
    }
}
