//! Per-transform state of the REST API port.
//!
//! Upstream keeps py27hash provenance inside the template dicts themselves
//! (`Py27Dict`/`Py27UniStr`). The Rust template is plain `serde_json`, so the
//! `AWS::Serverless::Api` properties are mirrored here as [`Py`] values: the serde copy
//! in the SAM template stays authoritative for everyone else, and [`State::load`] reconciles
//! the mirror with it (keeping provenance of unchanged parts) before REST code edits it
//! and [`State::store`]s both back. Where every other write to the template is reported
//! ([`State::track_writes`]), the two stay in step without walking whole documents: a
//! store rewrites only the levels an event changed, and a load of an API that nothing
//! else wrote since is the mirror itself. The translator-wide `shared_api_usage_plan` and
//! `route53_record_set_groups` kwargs live here too.
//!
//! One [`State`] per transform: `translate` creates it before the plugin chain and
//! moves it into `Ctx::api`.

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use sam_template::py27::Py27Keys;
use serde_json::{Map, Value};

use crate::model::CfnResource;
use crate::resources::pyval::Py;

#[derive(Default)]
pub struct State {
    /// `AWS::Serverless::Api` Properties, by logical id.
    props: HashMap<String, Py>,
    /// Whether every write to the SAM template's resources is reported
    /// ([`State::written`]); see [`State::track_writes`].
    tracking: bool,
    /// While `tracking`: the ids whose serde Properties are exactly `props[id].to_value()`,
    /// key order included, because [`State::store`] wrote them and nothing wrote them
    /// since. Empty while not tracking.
    synced: HashSet<String>,
    /// `AWS::Serverless::HttpApi` ids whose Properties `to_py27_compatible_template` made
    /// `Py27Dict`s, with the key paths of the dicts the Globals merge then rebuilt as plain
    /// dicts ([`HttpPlain`]). See [`State::http_keys`].
    http: HashMap<String, HttpPlain>,
    /// Converted HttpApis that are upstream's `copy.deepcopy` of themselves (a user-defined
    /// `ServerlessHttpApi` that ImplicitHttpApiPlugin restored), with the key lists, at copy
    /// time, of the dicts [`State::http_keys`] is asked about.
    http_copied: HashMap<String, KeySnapshot>,
    /// `Resources` as a `Py27Dict` key list, when the template is py27-converted.
    resource_keys: Option<Py27Keys<String>>,
    /// Each Function / StateMachine `Events` `Py27Dict`'s key list, by logical id, when the
    /// template is py27-converted (the serde map mirrors its iteration order).
    event_keys: HashMap<String, Py27Keys<String>>,
    pub usage_plan: SharedUsagePlan,
    /// `route53_record_set_groups`.
    pub record_set_groups: RecordSetGroups,
}

/// Dicts of a converted HttpApi's Properties that are plain dicts after GlobalsPlugin:
/// `merged` holds the paths where `_merge_dict` / `_prune_and_merge` built a new dict (its
/// children may still be the local `Py27Dict`s), `global` the paths of dicts copied from the
/// Globals section (plain, with everything below them). `[]` is Properties itself.
#[derive(Default)]
pub struct HttpPlain {
    pub merged: Vec<Vec<String>>,
    pub global: Vec<Vec<String>>,
}

/// `(key path, the dict's keys in insertion order)` for some dicts of an HttpApi's Properties.
pub type KeySnapshot = Vec<(Vec<String>, Vec<String>)>;

/// `route53_record_set_groups`: `AWS::Route53::RecordSetGroup`s by logical id, shared by
/// every REST and HTTP API of the template (WebSocket APIs get a fresh one each).
pub type RecordSetGroups = IndexMap<String, CfnResource>;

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

impl State {
    /// Start tracking `Resources` in Python 2.7 order (`new_resources_dict = Py27Dict()`).
    pub fn track_resources(&mut self, resources: &mut Map<String, Value>) {
        let mut keys = Py27Keys::new();
        for k in resources.keys() {
            keys.add(k.clone());
        }
        self.resource_keys = Some(keys);
        self.reorder_resources(resources);
    }

    /// `Events = _convert_to_py27_type(Events)`: keys added in template order; the serde
    /// map is put in the resulting iteration order.
    pub fn track_events(&mut self, id: &str, events: &mut Map<String, Value>) {
        let mut keys = Py27Keys::new();
        for k in events.keys() {
            keys.add(k.clone());
        }
        reorder(events, &keys.keys());
        self.event_keys.insert(id.to_owned(), keys);
    }

    /// `function.properties["Events"].update(api_events)` (Implicit{Rest,Http}ApiPlugin):
    /// `Py27Dict.update` merges the incoming keys first, which may resize the key table and
    /// so reorder colliding keys. A plain dict (unconverted template) keeps its order.
    pub fn events_updated(
        &mut self,
        id: &str,
        events: &mut Map<String, Value>,
        api_events: &[String],
    ) {
        if let Some(keys) = self.event_keys.get_mut(id) {
            keys.merge(api_events);
            reorder(events, &keys.keys());
        }
    }

    /// `template.set(id, ..)` on a new id / `template.delete(id)`, then reorder.
    pub fn resource_added(&mut self, resources: &mut Map<String, Value>, id: &str) {
        if let Some(k) = &mut self.resource_keys {
            k.add(id.to_owned());
        }
        self.reorder_resources(resources);
    }

    /// `resources.update(new)` with a dict of new ids (`Py27Dict.update` merges the incoming
    /// keys first, `PyDict_Merge`, which may presize and so reorder the table), then reorder.
    /// `ids` are the incoming dict's keys: unique, in its order.
    pub fn resources_merged(&mut self, resources: &mut Map<String, Value>, ids: &[String]) {
        if let Some(k) = &mut self.resource_keys {
            k.merge(ids);
        }
        self.reorder_resources(resources);
    }

    pub fn resource_removed(&mut self, id: &str) {
        if let Some(k) = &mut self.resource_keys {
            k.remove(&id.to_owned());
        }
    }

    /// Put `Resources` keys in Python 2.7 iteration order (the translator iterates them).
    fn reorder_resources(&self, resources: &mut Map<String, Value>) {
        let Some(order) = self.resource_keys.as_ref().map(Py27Keys::keys) else {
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

    /// `_convert_to_py27_type(Properties)` of an `AWS::Serverless::HttpApi`.
    pub fn http_converted(&mut self, id: &str) {
        self.http.insert(id.to_owned(), HttpPlain::default());
    }

    /// The HttpApi `id` no longer holds its converted Properties (ImplicitHttpApiPlugin
    /// replaced a user-defined `ServerlessHttpApi`).
    pub fn http_unconverted(&mut self, id: &str) {
        self.http.remove(id);
        self.http_copied.remove(id);
    }

    /// ImplicitHttpApiPlugin restored the converted HttpApi `id` from its `copy.deepcopy`:
    /// every `Py27Dict` was re-added in its iteration order. `snapshot` holds the key lists
    /// (insertion order) of the dicts at the paths [`State::http_keys`] is asked about.
    pub fn http_restored_from_deepcopy(&mut self, id: &str, snapshot: KeySnapshot) {
        self.http_converted(id);
        self.http_copied.insert(id.to_owned(), snapshot);
    }

    /// Whether `id` is a converted HttpApi (GlobalsPlugin then iterates its local dicts in
    /// Python 2.7 order).
    pub fn http_is_converted(&self, id: &str) -> bool {
        self.http.contains_key(id)
    }

    /// 1 when `id`'s converted dicts are a `copy.deepcopy` of the originals, else 0.
    pub fn http_deepcopies(&self, id: &str) -> usize {
        usize::from(self.http_copied.contains_key(id))
    }

    /// GlobalsPlugin's merge result for a converted HttpApi.
    pub fn http_globals_merged(&mut self, id: &str, plain: HttpPlain) {
        if let Some(p) = self.http.get_mut(id) {
            *p = plain;
        }
    }

    /// The order Python iterates the dict `m` found at `path` under HttpApi `id`'s
    /// Properties. A converted dict is a `Py27Dict` whose keys were only ever added, in the
    /// serde map's insertion order, so its order is `py27_order` of the serde keys; a plain
    /// dict (no conversion, or rebuilt by the Globals merge) keeps insertion order.
    pub fn http_keys(&self, id: &str, path: &[&str], m: &Map<String, Value>) -> Vec<String> {
        let keys: Vec<String> = m.keys().cloned().collect();
        let Some(plain) = self.http.get(id) else {
            return keys;
        };
        let is =
            |p: &Vec<String>, n: usize| p.len() == n && p.iter().zip(path).all(|(a, b)| a == b);
        let merged = plain.merged.iter().any(|p| is(p, path.len()));
        let global = (0..=path.len()).any(|n| plain.global.iter().any(|p| is(p, n)));
        if merged || global {
            return keys;
        }
        let Some(snapshot) = self.http_copied.get(id) else {
            return sam_template::py27::py27_order(&keys);
        };
        // A deep copy re-adds the table's keys in iteration order; keys added later go on
        // top of that table.
        let orig = snapshot
            .iter()
            .find(|(p, _)| p.len() == path.len() && p.iter().zip(path).all(|(a, b)| a == b))
            .map(|(_, k)| k.clone())
            .unwrap_or_else(|| keys.clone());
        let mut table = Py27Keys::new();
        for k in sam_template::py27::py27_order(&orig) {
            table.add(k);
        }
        for k in keys.iter().filter(|k| !orig.contains(k)) {
            table.add(k.clone());
        }
        table.keys()
    }

    /// Whether `id`'s Properties have a provenance mirror (py27-converted templates).
    pub fn has_props(&self, id: &str) -> bool {
        self.props.contains_key(id)
    }

    /// Record the provenance-carrying Properties of an API.
    pub fn set_props(&mut self, id: &str, props: Py) {
        self.synced.remove(id);
        self.props.insert(id.to_owned(), props);
    }

    /// Start (`true`) or stop a stretch of the transform in which every write to the SAM
    /// template's `Resources` outside [`State::store`] is reported with
    /// [`State::written`]. Only then can [`State::store`] know that an API's serde
    /// Properties still are what it last wrote, and patch them instead of rebuilding them.
    /// Either way nothing is known about any API at the start.
    pub fn track_writes(&mut self, on: bool) {
        self.tracking = on;
        self.synced.clear();
    }

    /// The SAM template's resource `id` was (or may have been) written outside
    /// [`State::store`].
    pub fn written(&mut self, id: &str) {
        self.synced.remove(id);
    }

    /// The API's `Properties` as [`Py`], reconciled with the serde template value. When
    /// that value is still what [`State::store`] last wrote, the mirror already is it and
    /// is returned as is (an O(1) copy-on-write clone), without walking the serde tree.
    pub fn load(&self, resources: &Map<String, Value>, id: &str) -> Py {
        let empty = Value::Object(Map::new());
        let serde = resources
            .get(id)
            .and_then(|r| r.get("Properties"))
            .unwrap_or(&empty);
        if let Some(p) = self.props.get(id).filter(|_| self.synced.contains(id)) {
            debug_assert!(
                p.is_value(serde),
                "State::load: the serde Properties of {id} changed without State::written"
            );
            return p.clone();
        }
        match self.props.get(id) {
            Some(p) => p.reconcile(serde),
            None => Py::from_template(serde),
        }
    }

    /// Write `props` back (mirror and template). When the serde Properties are still what
    /// the last `store` wrote, only the levels `props` changed since are rewritten
    /// (`Py::patch_value`): an event edits one path of a document whose size grows with
    /// the template, and a full `to_value` per event made the transform O(N²).
    pub fn store(&mut self, resources: &mut Map<String, Value>, id: &str, props: Py) {
        let old = self.props.get(id).filter(|_| self.synced.contains(id));
        let mut wrote = false;
        if let Some(r) = resources.get_mut(id).and_then(Value::as_object_mut) {
            match (old, r.get_mut("Properties")) {
                (Some(old), Some(v)) => props.patch_value(old, v),
                _ => {
                    r.insert("Properties".into(), props.to_value());
                }
            }
            debug_assert_eq!(
                serde_json::to_string(&r["Properties"]).ok(),
                serde_json::to_string(&props.to_value()).ok(),
                "State::store: patched Properties of {id} differ from to_value"
            );
            wrote = true;
        }
        self.set_props(id, props);
        if self.tracking && wrote {
            self.synced.insert(id.to_owned());
        }
    }
}

/// Put `map`'s keys in `order` (keys missing from `order` go last).
fn reorder(map: &mut Map<String, Value>, order: &[String]) {
    let mut old = std::mem::take(map);
    for k in order {
        if let Some(v) = old.shift_remove(k) {
            map.insert(k.clone(), v);
        }
    }
    map.extend(old);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn template() -> Map<String, Value> {
        let props = json!({"StageName": "a", "DefinitionBody": {"swagger": "2.0", "paths": {}}});
        let r = json!({"Api": {"Type": "AWS::Serverless::Api", "Properties": props}});
        r.as_object().unwrap().clone()
    }

    fn edited(s: &State, r: &Map<String, Value>, k: &str) -> Py {
        let mut p = s.load(r, "Api");
        p.as_dict_mut().unwrap().set(k, Py::s("x"));
        p
    }

    #[test]
    fn a_load_reads_back_every_reported_write() {
        let mut r = template();
        let mut s = State::default();
        s.track_writes(true);
        let p = edited(&s, &r, "A");
        s.store(&mut r, "Api", p.clone());
        assert_eq!(r["Api"]["Properties"], p.to_value());
        assert_eq!(s.load(&r, "Api").repr(), p.repr());
        // A reported write outside `store` is what the next load starts from.
        r["Api"]["Properties"]["StageName"] = json!("b");
        s.written("Api");
        let p = edited(&s, &r, "B");
        assert_eq!(p.get("StageName").and_then(Py::as_str), Some("b"));
        s.store(&mut r, "Api", p.clone());
        assert_eq!(r["Api"]["Properties"], p.to_value());
        // Outside a tracked stretch nothing is assumed either.
        s.track_writes(false);
        r["Api"]["Properties"]["StageName"] = json!("c");
        let p = s.load(&r, "Api");
        assert_eq!(p.get("StageName").and_then(Py::as_str), Some("c"));
    }

    /// Debug builds (every `cargo test`, M1 included) catch a write that was not reported.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "changed without State::written")]
    fn an_unreported_write_fails_the_debug_check() {
        let mut r = template();
        let mut s = State::default();
        s.track_writes(true);
        let p = edited(&s, &r, "A");
        s.store(&mut r, "Api", p);
        r["Api"]["Properties"]["StageName"] = json!("b");
        s.load(&r, "Api");
    }
}
