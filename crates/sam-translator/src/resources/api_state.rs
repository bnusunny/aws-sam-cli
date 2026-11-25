//! Per-transform state of the REST API port.
//!
//! Upstream keeps py27hash provenance inside the template dicts themselves
//! (`Py27Dict`/`Py27UniStr`). The Rust template is plain `serde_json`, so the
//! `AWS::Serverless::Api` properties are mirrored here as [`Py`] values: the serde copy
//! in the SAM template stays authoritative for everyone else, and [`load`] reconciles
//! the mirror with it (keeping provenance of unchanged parts) before REST code edits it
//! and [`store`]s both back. The translator-wide `shared_api_usage_plan` and
//! `route53_record_set_groups` kwargs live here too.
//!
// shortcut: thread-local state, reset at the start of each transform's plugin chain
// (`api_plugins::before_transform_template`); a `Ctx` extension slot would be cleaner
// (requested in analysis/r4-translator-api.md).

use std::cell::RefCell;
use std::collections::HashMap;

use indexmap::IndexMap;
use sam_template::py27::Py27Keys;
use serde_json::{Map, Value};

use crate::model::CfnResource;
use crate::resources::pyval::Py;

#[derive(Default)]
pub struct State {
    /// `AWS::Serverless::Api` Properties, by logical id.
    props: HashMap<String, Py>,
    /// `Resources` as a `Py27Dict` key list, when the template is py27-converted.
    resource_keys: Option<Py27Keys<String>>,
    pub usage_plan: SharedUsagePlan,
    /// `route53_record_set_groups`.
    pub record_set_groups: IndexMap<String, CfnResource>,
}

/// `SharedApiUsagePlan`.
#[derive(Default)]
pub struct SharedUsagePlan {
    pub stage_keys: Vec<Value>,
    pub api_stages: Vec<Value>,
    pub depends_on: Vec<String>,
    pub conditions: Vec<String>,
    pub any_api_without_condition: bool,
    pub deletion_policy: Option<Value>,
    pub update_replace_policy: Option<Value>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

pub fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

pub fn reset() {
    with(|s| *s = State::default());
}

/// Start tracking `Resources` in Python 2.7 order (`new_resources_dict = Py27Dict()`).
pub fn track_resources(resources: &mut Map<String, Value>) {
    let mut keys = Py27Keys::new();
    for k in resources.keys() {
        keys.add(k.clone());
    }
    with(|s| s.resource_keys = Some(keys));
    reorder_resources(resources);
}

/// `template.set(id, ..)` on a new id / `template.delete(id)`, then reorder.
pub fn resource_added(resources: &mut Map<String, Value>, id: &str) {
    with(|s| {
        if let Some(k) = &mut s.resource_keys {
            k.add(id.to_owned());
        }
    });
    reorder_resources(resources);
}

pub fn resource_removed(id: &str) {
    with(|s| {
        if let Some(k) = &mut s.resource_keys {
            k.remove(&id.to_owned());
        }
    });
}

/// Put `Resources` keys in Python 2.7 iteration order (the translator iterates them).
fn reorder_resources(resources: &mut Map<String, Value>) {
    let Some(order) = with(|s| s.resource_keys.as_ref().map(Py27Keys::keys)) else {
        return;
    };
    let mut old = std::mem::take(resources);
    for k in order {
        if let Some(v) = old.shift_remove(&k) {
            resources.insert(k, v);
        }
    }
    resources.extend(old);
}

/// Record the provenance-carrying Properties of an API.
pub fn set_props(id: &str, props: Py) {
    with(|s| {
        s.props.insert(id.to_owned(), props);
    });
}

/// The API's `Properties` as [`Py`], reconciled with the serde template value.
pub fn load(resources: &Map<String, Value>, id: &str) -> Py {
    let serde = resources
        .get(id)
        .and_then(|r| r.get("Properties"))
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    with(|s| match s.props.get(id) {
        Some(p) => p.reconcile(&serde),
        None => Py::from_template(&serde),
    })
}

/// Write `props` back (mirror and template).
pub fn store(resources: &mut Map<String, Value>, id: &str, props: Py) {
    if let Some(r) = resources.get_mut(id).and_then(Value::as_object_mut) {
        r.insert("Properties".into(), props.to_value());
    }
    set_props(id, props);
}
