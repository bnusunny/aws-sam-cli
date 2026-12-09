//! Python values with upstream's py27hash provenance, for Swagger bodies.
//!
//! `AWS::ApiGateway::Deployment` logical ids hash `str(swagger)`: Python's repr of a tree
//! of `Py27Dict`s (Python 2.7 key order, which depends on the insert/delete history),
//! plain `dict`s (insertion order), `Py27UniStr`s (repr `u'..'`) and plain `str`s
//! (`'..'`). Values that came from the template are `Py27Dict`/`Py27UniStr`
//! (`_convert_to_py27_type`), values built by upstream code are mostly plain. [`Py`]
//! carries exactly that, so editing code can mirror upstream line by line.

use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::sync::Arc;

use indexmap::IndexMap;
use sam_template::py27::Py27Keys;
use serde_json::{Map, Number, Value};

/// A Python value.
#[derive(Debug, Clone, PartialEq)]
pub enum Py {
    None,
    Bool(bool),
    Num(Number),
    /// `uni`: a `Py27UniStr`.
    Str {
        s: String,
        uni: bool,
    },
    List(Vec<Py>),
    Dict(PyDict),
}

/// A `dict` (`py27: None`) or a `Py27Dict` (`py27: Some(keys)`). Each key remembers
/// whether it is a `Py27UniStr`.
///
/// The contents are shared copy-on-write: `clone` is O(1) and the first edit of a shared
/// dict copies its own level only. `stable` caches whether [`PyDict::deepcopy`] would give
/// back an exact copy (see there); every `&mut` access resets it.
#[derive(Debug)]
pub struct PyDict {
    inner: Arc<Inner>,
    stable: AtomicU8,
}

#[derive(Debug, Clone)]
struct Inner {
    map: IndexMap<String, (bool, Py)>,
    py27: Option<Py27Keys<String>>,
}

/// [`PyDict::stable`] values.
const UNKNOWN: u8 = 0;
const STABLE: u8 = 1;
const UNSTABLE: u8 = 2;

impl Clone for PyDict {
    fn clone(&self) -> Self {
        PyDict {
            inner: Arc::clone(&self.inner),
            stable: AtomicU8::new(self.stable.load(Relaxed)),
        }
    }
}

impl PartialEq for PyDict {
    /// Python `==`: same items, order ignored.
    fn eq(&self, other: &Self) -> bool {
        self.inner.map.len() == other.inner.map.len()
            && self
                .inner
                .map
                .iter()
                .all(|(k, (_, v))| other.inner.map.get(k).is_some_and(|(_, w)| v == w))
    }
}

impl Py {
    /// A plain `str`.
    pub fn s(s: impl Into<String>) -> Py {
        Py::Str {
            s: s.into(),
            uni: false,
        }
    }
    /// A `Py27UniStr`.
    pub fn u(s: impl Into<String>) -> Py {
        Py::Str {
            s: s.into(),
            uni: true,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Py::Str { s, .. } => Some(s),
            _ => None,
        }
    }
    pub fn is_uni(&self) -> bool {
        matches!(self, Py::Str { uni: true, .. })
    }
    pub fn as_dict(&self) -> Option<&PyDict> {
        match self {
            Py::Dict(d) => Some(d),
            _ => None,
        }
    }
    pub fn as_dict_mut(&mut self) -> Option<&mut PyDict> {
        match self {
            Py::Dict(d) => Some(d),
            _ => None,
        }
    }
    pub fn as_list(&self) -> Option<&Vec<Py>> {
        match self {
            Py::List(l) => Some(l),
            _ => None,
        }
    }
    pub fn is_dict(&self) -> bool {
        matches!(self, Py::Dict(_))
    }
    pub fn get(&self, key: &str) -> Option<&Py> {
        self.as_dict()?.get(key)
    }
    /// Python truthiness.
    pub fn truthy(&self) -> bool {
        match self {
            Py::None => false,
            Py::Bool(b) => *b,
            Py::Num(n) => n.as_f64() != Some(0.0),
            Py::Str { s, .. } => !s.is_empty(),
            Py::List(l) => !l.is_empty(),
            Py::Dict(d) => !d.is_empty(),
        }
    }

    /// `_convert_to_py27_type(value)`: template data.
    pub fn from_template(v: &Value) -> Py {
        Self::convert(v, true, true)
    }

    /// Plain Python data (as a literal in upstream code would build it).
    pub fn from_plain(v: &Value) -> Py {
        Self::convert(v, false, false)
    }

    /// `py27`: dicts are `Py27Dict`s; `uni`: strings (and keys) are `Py27UniStr`s.
    fn convert(v: &Value, py27: bool, uni: bool) -> Py {
        match v {
            Value::Null => Py::None,
            Value::Bool(b) => Py::Bool(*b),
            Value::Number(n) => Py::Num(n.clone()),
            Value::String(s) => Py::Str { s: s.clone(), uni },
            Value::Array(a) => Py::List(a.iter().map(|x| Self::convert(x, py27, uni)).collect()),
            Value::Object(m) => {
                let mut d = if py27 {
                    PyDict::py27()
                } else {
                    PyDict::plain()
                };
                for (k, x) in m {
                    d.insert_key(k, uni, Self::convert(x, py27, uni));
                }
                Py::Dict(d)
            }
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            Py::None => Value::Null,
            Py::Bool(b) => Value::Bool(*b),
            Py::Num(n) => Value::Number(n.clone()),
            Py::Str { s, .. } => Value::String(s.clone()),
            Py::List(l) => Value::Array(l.iter().map(Py::to_value).collect()),
            Py::Dict(d) => Value::Object(d.to_map()),
        }
    }

    /// Whether [`Py::deepcopy`] would give back exactly `self` (see [`PyDict::deepcopy`]).
    fn deepcopy_is_identity(&self) -> bool {
        match self {
            Py::List(l) => l.iter().all(Py::deepcopy_is_identity),
            Py::Dict(d) => d.deepcopy_is_identity(),
            _ => true,
        }
    }

    /// `copy.deepcopy(value)`: a `Py27Dict` re-adds its keys in iteration order.
    pub fn deepcopy(&self) -> Py {
        match self {
            Py::List(l) => Py::List(l.iter().map(Py::deepcopy).collect()),
            Py::Dict(d) => Py::Dict(d.deepcopy()),
            other => other.clone(),
        }
    }

    /// Turn `v`, which must be exactly `old.to_value()` (key order included), into
    /// `self.to_value()`. A dict level `self` still shares with `old` (the same
    /// copy-on-write contents, so an edit since `old` never reached it) is skipped, so
    /// the work follows the levels edited or rebuilt since `old`, not the whole tree.
    pub(crate) fn patch_value(&self, old: &Py, v: &mut Value) {
        match (self, old, v) {
            (Py::Dict(d), Py::Dict(o), Value::Object(m)) => d.patch_map(o, m),
            (Py::List(l), Py::List(o), Value::Array(a))
                if l.len() == o.len() && a.len() == o.len() =>
            {
                for ((x, y), w) in l.iter().zip(o).zip(a) {
                    x.patch_value(y, w);
                }
            }
            (new, old, v) => {
                let scalar = !matches!(new, Py::Dict(_) | Py::List(_));
                if !(scalar && new == old) {
                    *v = new.to_value();
                }
            }
        }
    }

    /// Whether `new` is exactly `self.to_value()`, key order included.
    pub(crate) fn is_value(&self, new: &Value) -> bool {
        match (self, new) {
            (Py::None, Value::Null) => true,
            (Py::Bool(a), Value::Bool(b)) => a == b,
            (Py::Num(a), Value::Number(b)) => a == b,
            (Py::Str { s, .. }, Value::String(t)) => s == t,
            (Py::List(l), Value::Array(a)) => {
                l.len() == a.len() && l.iter().zip(a).all(|(x, v)| x.is_value(v))
            }
            (Py::Dict(d), Value::Object(m)) => {
                d.len() == m.len()
                    && d.iter()
                        .zip(m)
                        .all(|((k, x), (k2, v))| k == *k2 && x.is_value(v))
            }
            _ => false,
        }
    }

    /// `repr(value)` (also `str(value)` for anything but a string).
    pub fn repr(&self) -> String {
        let mut out = String::new();
        self.write_repr(&mut out);
        out
    }

    fn write_repr(&self, out: &mut String) {
        match self {
            Py::None => out.push_str("None"),
            Py::Bool(true) => out.push_str("True"),
            Py::Bool(false) => out.push_str("False"),
            Py::Num(n) => out.push_str(&match n.as_f64() {
                Some(f) if n.is_f64() => sam_template::pyjson::float_repr(f),
                _ => sam_template::pyjson::number_repr(n),
            }),
            Py::Str { s, uni } => out.push_str(&str_repr(s, *uni)),
            Py::List(l) => {
                out.push('[');
                for (i, x) in l.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    x.write_repr(out);
                }
                out.push(']');
            }
            Py::Dict(d) => {
                out.push('{');
                for (i, (k, uni, x)) in d.iter_flags().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(&str_repr(&k, uni));
                    out.push_str(": ");
                    x.write_repr(out);
                }
                out.push('}');
            }
        }
    }

    /// `json.dumps(value)` with default separators and `ensure_ascii`, keys in iteration order.
    pub fn json_dumps(&self) -> String {
        let mut out = String::new();
        self.write_json(&mut out);
        out
    }

    fn write_json(&self, out: &mut String) {
        match self {
            Py::None => out.push_str("null"),
            Py::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Py::Num(n) => out.push_str(&sam_template::pyjson::dumps(
                &Value::Number(n.clone()),
                &sam_template::pyjson::DumpOptions::default(),
            )),
            Py::Str { s, .. } => sam_template::pyjson::write_string(out, s, true),
            Py::List(l) => {
                out.push('[');
                for (i, x) in l.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    x.write_json(out);
                }
                out.push(']');
            }
            Py::Dict(d) => {
                out.push('{');
                for (i, (k, _, x)) in d.iter_flags().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    sam_template::pyjson::write_string(out, &k, true);
                    out.push_str(": ");
                    x.write_json(out);
                }
                out.push('}');
            }
        }
    }

    /// Keep `self`'s provenance where `new` (the same data after a serde-side edit,
    /// e.g. intrinsic resolution or a Globals merge) still matches it; anything new is
    /// template data.
    pub fn reconcile(&self, new: &Value) -> Py {
        self.reconcile_as(new, true)
    }

    /// [`Py::reconcile`], but anything new is literal data in `Py27Dict`s (a serde-side
    /// edit by code that builds `Py27Dict()`s of literals, e.g. the OpenApiEditor).
    pub fn reconcile_literal(&self, new: &Value) -> Py {
        self.reconcile_as(new, false)
    }

    fn reconcile_as(&self, new: &Value, template: bool) -> Py {
        // Nothing changed on the serde side (the common case: the REST code stores an API
        // and loads it back for the next event): every branch below would rebuild `self`.
        if self.is_value(new) {
            return self.clone();
        }
        let fresh = |v: &Value| Self::convert(v, true, template);
        match (self, new) {
            (Py::Dict(d), Value::Object(m)) => {
                // A literal edit (an editor adding paths) is never a Globals merge.
                if let Some(g) = d.globals_merge_split(m).filter(|_| template) {
                    return Py::Dict(d.merged_with_globals(m, g));
                }
                let mut out = d.clone();
                let stale: Vec<String> = out
                    .keys()
                    .into_iter()
                    .filter(|k| !m.contains_key(k))
                    .collect();
                for k in stale {
                    out.remove(&k);
                }
                for (k, v) in m {
                    let nv = match d.get(k) {
                        Some(old) => old.reconcile_as(v, template),
                        None => fresh(v),
                    };
                    match out.get_mut(k) {
                        Some(slot) => *slot = nv,
                        None => out.insert_key(k, template, nv),
                    }
                }
                Py::Dict(out)
            }
            (Py::List(l), Value::Array(a)) if l.len() == a.len() => Py::List(
                l.iter()
                    .zip(a)
                    .map(|(x, v)| x.reconcile_as(v, template))
                    .collect(),
            ),
            (old, v) if old.to_value() == *v => old.clone(),
            (_, v) => fresh(v),
        }
    }
}

/// `repr(str)` / `repr(Py27UniStr)`.
pub fn str_repr(s: &str, uni: bool) -> String {
    if !uni {
        return crate::pyrepr::repr_str(s);
    }
    // "u" + s.encode("unicode_escape").decode("ascii").__repr__().replace("\\\\", "\\")
    let mut esc = String::new();
    for c in s.chars() {
        match c {
            '\\' => esc.push_str("\\\\"),
            '\n' => esc.push_str("\\n"),
            '\r' => esc.push_str("\\r"),
            '\t' => esc.push_str("\\t"),
            c if (c as u32) < 0x20 || (0x7f..0x100).contains(&(c as u32)) => {
                esc.push_str(&format!("\\x{:02x}", c as u32))
            }
            c if (c as u32) < 0x10000 && c as u32 >= 0x100 => {
                esc.push_str(&format!("\\u{:04x}", c as u32))
            }
            c if c as u32 >= 0x10000 => esc.push_str(&format!("\\U{:08x}", c as u32)),
            c => esc.push(c),
        }
    }
    format!("u{}", crate::pyrepr::repr_str(&esc).replace("\\\\", "\\"))
}

impl PyDict {
    fn from_parts(map: IndexMap<String, (bool, Py)>, py27: Option<Py27Keys<String>>) -> Self {
        PyDict {
            inner: Arc::new(Inner { map, py27 }),
            stable: AtomicU8::new(UNKNOWN),
        }
    }
    /// The contents, for an edit: unshared first, and the deepcopy cache reset.
    fn inner_mut(&mut self) -> &mut Inner {
        *self.stable.get_mut() = UNKNOWN;
        Arc::make_mut(&mut self.inner)
    }
    pub fn plain() -> Self {
        Self::from_parts(IndexMap::new(), None)
    }
    pub fn py27() -> Self {
        Self::from_parts(IndexMap::new(), Some(Py27Keys::new()))
    }
    pub fn is_py27(&self) -> bool {
        self.inner.py27.is_some()
    }
    pub fn len(&self) -> usize {
        self.inner.map.len()
    }
    pub fn is_empty(&self) -> bool {
        self.inner.map.is_empty()
    }
    pub fn contains_key(&self, k: &str) -> bool {
        self.inner.map.contains_key(k)
    }
    pub fn get(&self, k: &str) -> Option<&Py> {
        self.inner.map.get(k).map(|(_, v)| v)
    }
    pub fn get_mut(&mut self, k: &str) -> Option<&mut Py> {
        if !self.inner.map.contains_key(k) {
            return None;
        }
        self.inner_mut().map.get_mut(k).map(|(_, v)| v)
    }
    pub fn key_is_uni(&self, k: &str) -> bool {
        self.inner.map.get(k).is_some_and(|(u, _)| *u)
    }

    /// `d[k] = v` with a key of the given kind (an existing key keeps its kind).
    pub fn insert_key(&mut self, k: &str, uni: bool, v: Py) {
        let inner = self.inner_mut();
        if let Some(slot) = inner.map.get_mut(k) {
            slot.1 = v;
        } else {
            inner.map.insert(k.to_owned(), (uni, v));
        }
        if let Some(keys) = &mut inner.py27 {
            keys.add(k.to_owned());
        }
    }
    /// Mark an existing key as a `Py27UniStr` (or not).
    pub fn set_key_uni(&mut self, k: &str, uni: bool) {
        if !self.inner.map.contains_key(k) {
            return;
        }
        if let Some(slot) = self.inner_mut().map.get_mut(k) {
            slot.0 = uni;
        }
    }
    /// `d["literal"] = v`.
    pub fn set(&mut self, k: &str, v: Py) {
        self.insert_key(k, false, v)
    }
    /// `d[key_str] = v` where the key is a (possibly uni) string value.
    pub fn set_py_key(&mut self, k: &Py, v: Py) {
        self.insert_key(k.as_str().unwrap_or_default(), k.is_uni(), v)
    }
    /// The key as a Python string value.
    pub fn key_py(&self, k: &str) -> Py {
        Py::Str {
            s: k.to_owned(),
            uni: self.key_is_uni(k),
        }
    }
    pub fn remove(&mut self, k: &str) -> Option<Py> {
        if !self.inner.map.contains_key(k) {
            return None;
        }
        let inner = self.inner_mut();
        let v = inner.map.shift_remove(k)?;
        if let Some(keys) = &mut inner.py27 {
            keys.remove(&k.to_owned());
        }
        Some(v.1)
    }
    /// `d.setdefault(k, default)` for a literal key.
    pub fn setdefault(&mut self, k: &str, uni: bool, default: Py) -> &mut Py {
        if !self.inner.map.contains_key(k) {
            self.insert_key(k, uni, default);
        }
        self.get_mut(k).unwrap()
    }

    /// Keys in iteration order.
    pub fn keys(&self) -> Vec<String> {
        match &self.inner.py27 {
            Some(keys) => keys.keys(),
            None => self.inner.map.keys().cloned().collect(),
        }
    }
    pub fn iter_flags(&self) -> impl Iterator<Item = (String, bool, &Py)> + '_ {
        self.keys().into_iter().map(move |k| {
            let (u, v) = &self.inner.map[&k];
            (k, *u, v)
        })
    }
    pub fn iter(&self) -> impl Iterator<Item = (String, &Py)> + '_ {
        self.iter_flags().map(|(k, _, v)| (k, v))
    }
    pub fn values(&self) -> Vec<&Py> {
        self.iter().map(|(_, v)| v).collect()
    }

    /// `d.update(other)`: a `Py27Dict` first merges the incoming keys.
    pub fn update(&mut self, other: &PyDict) {
        let ks = other.keys();
        if let Some(keys) = &mut self.inner_mut().py27 {
            keys.merge(&ks);
        }
        for (k, u, v) in other.iter_flags() {
            self.insert_key(&k, u, v.clone());
        }
    }

    /// `d.copy()` (shallow).
    pub fn copy(&self) -> PyDict {
        let mut map = IndexMap::new();
        for (k, u, v) in self.iter_flags() {
            map.insert(k, (u, v.clone()));
        }
        Self::from_parts(map, self.inner.py27.as_ref().map(|k| k.copy()))
    }

    /// `copy.deepcopy(d)`. A `Py27Dict`'s keys are re-added one by one in iteration order,
    /// which can change that order (`Py27Keys::__deepcopy__`), so this is not a plain copy.
    /// Where it would be one, though (every `Py27Keys` in the tree comes back equal, slot
    /// for slot), the tree is shared instead: O(1) rather than a walk of the whole tree.
    /// Swagger editing deep-copies the whole document twice per event while touching one
    /// path, so only the edited levels are re-checked; the answer is cached per dict.
    pub fn deepcopy(&self) -> PyDict {
        if self.stable.load(Relaxed) == STABLE {
            return self.clone();
        }
        let keys = self.inner.py27.as_ref().map(|k| k.deep_copy());
        let own_same = keys.as_ref() == self.inner.py27.as_ref();
        let copy = self.deepcopy_with(keys);
        // Copying the children cached each child's answer, so this check is one level deep.
        if own_same && self.children_deepcopy_is_identity() {
            self.stable.store(STABLE, Relaxed);
            return self.clone();
        }
        self.stable.store(UNSTABLE, Relaxed);
        copy
    }

    /// Whether [`PyDict::deepcopy`] would give back exactly `self` (cached).
    fn deepcopy_is_identity(&self) -> bool {
        match self.stable.load(Relaxed) {
            STABLE => return true,
            UNSTABLE => return false,
            _ => {}
        }
        let own = self.inner.py27.as_ref().is_none_or(|k| k.deep_copy() == *k);
        let s = own && self.children_deepcopy_is_identity();
        self.stable
            .store(if s { STABLE } else { UNSTABLE }, Relaxed);
        s
    }

    fn children_deepcopy_is_identity(&self) -> bool {
        self.inner
            .map
            .values()
            .all(|(_, v)| v.deepcopy_is_identity())
    }

    fn deepcopy_with(&self, keys: Option<Py27Keys<String>>) -> PyDict {
        // A plain dict keeps insertion order; a Py27Dict's backing dict order is unused.
        let mut map = IndexMap::with_capacity(self.inner.map.len());
        for (k, (u, v)) in &self.inner.map {
            map.insert(k.clone(), (*u, v.deepcopy()));
        }
        Self::from_parts(map, keys)
    }

    /// Whether `new` looks like `Globals._merge_dict(global, self)`: the serde merge puts
    /// the global keys first, then this dict's own keys. Returns how many leading keys of
    /// `new` are the global ones.
    fn globals_merge_split(&self, new: &Map<String, Value>) -> Option<usize> {
        // `to_value` writes keys in iteration order.
        let own_keys = self.keys();
        let own: Vec<&String> = own_keys.iter().collect();
        let keys: Vec<&String> = new.keys().collect();
        if keys == own || !own.iter().all(|k| new.contains_key(*k)) {
            return None;
        }
        // The longest suffix of `new` that is an in-order run of own keys.
        let mut i = keys.len();
        let mut j = own.len();
        while i > 0 && j > 0 {
            if keys[i - 1] == own[j - 1] {
                i -= 1;
            }
            j -= 1;
        }
        Some(i).filter(|&i| i > 0)
    }

    /// `global.copy()` (a `Py27Dict`), then every own key assigned in order.
    fn merged_with_globals(&self, new: &Map<String, Value>, n_global: usize) -> PyDict {
        let global: Vec<String> = new.keys().take(n_global).cloned().collect();
        let mut keys = Py27Keys::new();
        keys.merge(&sam_template::py27::py27_order(&global));
        let mut out = IndexMap::new();
        for k in &global {
            let v = match self.inner.map.get(k) {
                Some((_, old)) => old.reconcile(&new[k]),
                None => Py::from_template(&new[k]),
            };
            let uni = self.inner.map.get(k).is_none_or(|(u, _)| *u);
            out.insert(k.clone(), (uni, v));
        }
        for (k, (u, old)) in &self.inner.map {
            if !out.contains_key(k) {
                out.insert(k.clone(), (*u, old.reconcile(&new[k])));
            }
            keys.add(k.clone());
        }
        Self::from_parts(out, Some(keys))
    }

    pub fn to_map(&self) -> Map<String, Value> {
        self.iter().map(|(k, v)| (k, v.to_value())).collect()
    }

    /// [`Py::patch_value`] for a dict: `m` is exactly `old.to_map()`.
    fn patch_map(&self, old: &PyDict, m: &mut Map<String, Value>) {
        if Arc::ptr_eq(&self.inner, &old.inner) {
            return;
        }
        if self.same_order(old) {
            // Same keys in the same iteration order: only changed children need a visit.
            for (k, (_, x)) in &self.inner.map {
                let (_, y) = &old.inner.map[k];
                if let (Py::Dict(a), Py::Dict(b)) = (x, y) {
                    if Arc::ptr_eq(&a.inner, &b.inner) {
                        continue;
                    }
                }
                if let Some(w) = m.get_mut(k) {
                    x.patch_value(y, w);
                }
            }
            return;
        }
        // Keys added, removed or reordered: rebuild this level in iteration order, moving
        // (and patching) the old values of the keys `old` already had.
        let mut prev = std::mem::take(m);
        for (k, x) in self.iter() {
            let w = match (old.inner.map.get(&k), prev.swap_remove(&k)) {
                (Some((_, y)), Some(mut w)) => {
                    x.patch_value(y, &mut w);
                    w
                }
                _ => x.to_value(),
            };
            m.insert(k, w);
        }
    }

    /// Whether both dicts hold the same keys in the same iteration order.
    fn same_order(&self, other: &PyDict) -> bool {
        match (&self.inner.py27, &other.inner.py27) {
            // Equal tables, slot for slot, hold the same keys in the same order.
            (Some(a), Some(b)) => a == b,
            (None, None) => self.inner.map.keys().eq(other.inner.map.keys()),
            _ => false,
        }
    }
}

/// Build a plain dict from literal keys.
pub fn plain(items: Vec<(&str, Py)>) -> Py {
    let mut d = PyDict::plain();
    for (k, v) in items {
        d.set(k, v);
    }
    Py::Dict(d)
}

/// Build a `Py27Dict` from literal keys, inserted in order.
pub fn py27(items: Vec<(&str, Py)>) -> Py {
    let mut d = PyDict::py27();
    for (k, v) in items {
        d.set(k, v);
    }
    Py::Dict(d)
}

/// `ref(x)`.
pub fn ref_(target: Py) -> Py {
    let mut d = PyDict::plain();
    d.set("Ref", target);
    Py::Dict(d)
}

/// `fnSub(s, vars)`.
pub fn fn_sub(s: Py, vars: Option<Py>) -> Py {
    let mut d = PyDict::plain();
    match vars {
        Some(v) => d.set("Fn::Sub", Py::List(vec![s, v])),
        None => d.set("Fn::Sub", s),
    }
    Py::Dict(d)
}

/// `fnGetAtt(id, attr)`.
pub fn get_att(id: Py, attr: &str) -> Py {
    let mut d = PyDict::plain();
    d.set("Fn::GetAtt", Py::List(vec![id, Py::s(attr)]));
    Py::Dict(d)
}

/// `make_conditional(condition, true_data)` (false branch `Ref AWS::NoValue`).
pub fn make_conditional(condition: Py, data: Py) -> Py {
    let mut d = PyDict::plain();
    d.set(
        "Fn::If",
        Py::List(vec![condition, data, ref_(Py::s("AWS::NoValue"))]),
    );
    Py::Dict(d)
}

/// `is_intrinsic(x)`.
pub fn is_intrinsic(v: &Py) -> bool {
    match v {
        Py::Dict(d) if d.len() == 1 => {
            let k = &d.keys()[0];
            k == "Ref" || k == "Condition" || k.starts_with("Fn::")
        }
        _ => false,
    }
}

/// `is_intrinsic_no_value(x)`.
pub fn is_no_value(v: &Py) -> bool {
    is_intrinsic(v) && v.get("Ref").and_then(Py::as_str) == Some("AWS::NoValue")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reconcile_literal_keeps_old_provenance_and_adds_literals() {
        let old = Py::from_template(&json!({"a": "x"}));
        let new = json!({"a": "x", "b": {"c": "y"}});
        assert_eq!(
            old.reconcile_literal(&new).repr(),
            "{u'a': u'x', 'b': {'c': 'y'}}"
        );
        assert_eq!(
            old.reconcile(&new).repr(),
            "{u'a': u'x', u'b': {u'c': u'y'}}"
        );
    }

    #[test]
    fn repr_mixes_dict_kinds_and_string_kinds() {
        let mut body = PyDict::py27();
        body.set("swagger", Py::s("2.0"));
        body.set("paths", Py::from_template(&json!({"/x": {"get": {}}})));
        body.set("info", ref_(Py::s("AWS::StackName")));
        let r = Py::Dict(body).repr();
        assert!(r.contains("'paths': {u'/x': {u'get': {}}}"), "{r}");
        assert!(r.contains("'info': {'Ref': 'AWS::StackName'}"), "{r}");
    }

    /// `copy.deepcopy` without the sharing shortcut: every level rebuilt.
    fn deepcopy_every_level(v: &Py) -> Py {
        match v {
            Py::List(l) => Py::List(l.iter().map(deepcopy_every_level).collect()),
            Py::Dict(d) => {
                let map = d
                    .inner
                    .map
                    .iter()
                    .map(|(k, (u, x))| (k.clone(), (*u, deepcopy_every_level(x))))
                    .collect();
                Py::Dict(PyDict::from_parts(
                    map,
                    d.inner.py27.as_ref().map(|k| k.deep_copy()),
                ))
            }
            other => other.clone(),
        }
    }

    /// Same values, same iteration order and the same `Py27Keys` state at every level.
    fn assert_same(a: &Py, b: &Py) {
        match (a, b) {
            (Py::Dict(x), Py::Dict(y)) => {
                assert_eq!(x.inner.py27, y.inner.py27);
                assert_eq!(x.keys(), y.keys());
                for (k, v) in x.iter() {
                    assert_same(v, y.get(&k).unwrap());
                }
            }
            (Py::List(x), Py::List(y)) => {
                assert_eq!(x.len(), y.len());
                x.iter().zip(y).for_each(|(p, q)| assert_same(p, q));
            }
            _ => assert_eq!(a, b),
        }
    }

    /// The doc's example of a 5-key `Py27Dict` that a deepcopy reorders.
    fn reordering_dict() -> PyDict {
        let mut d = PyDict::py27();
        for k in [
            "x-amazon-apigateway-authtype",
            "type",
            "name",
            "x-amazon-apigateway-authorizer",
            "in",
        ] {
            d.set(k, Py::s(k));
        }
        d
    }

    #[test]
    fn deepcopy_shares_only_what_a_deepcopy_would_not_change() {
        let auth = reordering_dict();
        let once = deepcopy_every_level(&Py::Dict(auth.clone()));
        assert_ne!(once.as_dict().unwrap().keys(), auth.keys(), "precondition");

        let mut doc = Py::from_template(&json!({"swagger": "2.0", "paths": {"/a": {"get": {}}}}));
        assert_same(&doc.deepcopy(), &deepcopy_every_level(&doc));
        // A doc with no reordering anywhere is shared, not copied.
        let shared = doc.deepcopy();
        assert!(Arc::ptr_eq(
            &shared.as_dict().unwrap().inner,
            &doc.as_dict().unwrap().inner
        ));
        assert_same(&shared, &deepcopy_every_level(&doc));

        // An edit below a cached level resets it: the reordering dict is rebuilt.
        let paths_mut = doc.as_dict_mut().unwrap().get_mut("paths").unwrap();
        paths_mut
            .as_dict_mut()
            .unwrap()
            .set("/b", Py::Dict(auth.clone()));
        for _ in 0..3 {
            let fast = doc.deepcopy();
            assert_same(&fast, &deepcopy_every_level(&doc));
            assert!(!Arc::ptr_eq(
                &fast.as_dict().unwrap().inner,
                &doc.as_dict().unwrap().inner
            ));
            doc = fast;
        }
        // Editing a shared copy leaves the original alone.
        let mut copy = doc.clone();
        copy.as_dict_mut().unwrap().set("x", Py::s("y"));
        assert!(doc.get("x").is_none());
    }

    /// `old.to_value()` patched to `new` is `new.to_value()`, key order included.
    fn assert_patches(old: &Py, new: &Py) {
        let mut v = old.to_value();
        new.patch_value(old, &mut v);
        assert_eq!(
            serde_json::to_string(&v).unwrap(),
            serde_json::to_string(&new.to_value()).unwrap()
        );
    }

    #[test]
    fn patch_value_gives_to_value_after_every_kind_of_edit() {
        let mut doc = Py::from_template(&json!({
            "swagger": "2.0",
            "info": {"title": {"Ref": "AWS::StackName"}},
            "paths": {"/a": {"get": {"responses": {}}}},
            "tags": [{"name": "x"}, "y"],
        }));
        // Each step: one editor-like change, then the whole-document deep copy of the
        // editor (which shares unchanged levels and rebuilds reordered ones).
        let steps: [fn(&mut PyDict); 7] = [
            // Enough paths to resize `paths` (and so reorder it) several times.
            |d| {
                let p = d.get_mut("paths").unwrap().as_dict_mut().unwrap();
                for i in 0..40 {
                    p.set(&format!("/p{i}"), Py::from_template(&json!({"get": {}})));
                }
            },
            // A nested edit below an unchanged sibling.
            |d| {
                let p = d.get_mut("paths").unwrap().as_dict_mut().unwrap();
                let g = p.get_mut("/p7").unwrap().as_dict_mut().unwrap();
                g.get_mut("get")
                    .unwrap()
                    .as_dict_mut()
                    .unwrap()
                    .set("x-amazon-apigateway-integration", Py::s("i"));
            },
            // The doc's 5-key dict: a deep copy reorders it with no key change.
            |d| d.set("securityDefinitions", Py::Dict(reordering_dict())),
            |d| {
                d.get_mut("paths")
                    .unwrap()
                    .as_dict_mut()
                    .unwrap()
                    .remove("/a");
            },
            // Type changes and list edits.
            |d| d.set("info", Py::s("now a string")),
            |d| {
                if let Some(Py::List(l)) = d.get_mut("tags") {
                    l[1] = Py::from_plain(&json!({"name": "z"}));
                    l.push(Py::None);
                }
            },
            |d| d.set("x-extra", Py::from_plain(&json!({"b": 1, "a": [1.5]}))),
        ];
        for step in &steps {
            let old = doc.clone();
            let mut new = doc.deepcopy();
            step(new.as_dict_mut().unwrap());
            assert_patches(&old, &new);
            // The next copy alone (no edit) may still reorder levels.
            let copied = new.deepcopy();
            assert_patches(&new, &copied);
            doc = copied;
        }
        assert_patches(&doc, &doc.clone());
    }

    #[test]
    fn patch_value_skips_levels_shared_with_the_old_tree() {
        let old = Py::from_template(&json!({"info": {"t": "x"}, "paths": {"/a": {}}}));
        let mut new = old.clone();
        new.as_dict_mut()
            .unwrap()
            .get_mut("paths")
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set("/b", Py::Dict(PyDict::py27()));
        let mut v = old.to_value();
        // A marker in place of a level `new` shares with `old`: a visit would rewrite it.
        v["info"] = json!("marker");
        new.patch_value(&old, &mut v);
        assert_eq!(v["info"], "marker");
        assert_eq!(v["paths"], json!({"/a": {}, "/b": {}}));
        // The same for a whole tree shared with `old`.
        let mut v = json!({"marker": true});
        old.clone().patch_value(&old, &mut v);
        assert_eq!(v, json!({"marker": true}));
    }

    #[test]
    fn reconcile_with_the_same_value_keeps_the_tree() {
        let old = Py::from_template(&json!({"a": {"b": [1, "x"]}, "c": null}));
        let same = old.reconcile(&old.to_value());
        assert!(Arc::ptr_eq(
            &same.as_dict().unwrap().inner,
            &old.as_dict().unwrap().inner
        ));
        assert_eq!(same.repr(), old.repr());
    }

    #[test]
    fn uni_repr_escapes_like_python2_unicode() {
        assert_eq!(str_repr("it's", true), "u\"it's\"");
        assert_eq!(str_repr("a\\b", true), "u'a\\\\b'");
        assert_eq!(str_repr("é", true), "u'\\xe9'");
    }
}
