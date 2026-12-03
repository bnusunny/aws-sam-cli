//! Python 2.7 dict iteration order, ported faithfully.
//!
//! Upstream: `samtranslator/third_party/py27hash/hash.py` (CPython 2.7 string, tuple and
//! float hashing) and `samtranslator/utils/py27hash_fix.py` (`Py27Keys`, `Py27Dict`, the
//! template predicates). When a template has an `AWS::Serverless::Api` (or an `HttpApi`
//! with a default authorizer), upstream wraps parts of it in `Py27Dict`, so lists built
//! by iterating those dicts (Swagger paths, methods, security entries) come out in
//! Python 2.7 order. Those lists are hashed into `AWS::ApiGateway::Deployment` logical
//! IDs, so the order is part of the output contract (`docs/ARCHITECTURE.md` §8).
//!
//! The order is path dependent: inserts, deletes, resizes and *copies* all matter.
//! `Py27Dict::clone` is `copy.deepcopy` (which re-inserts keys in iteration order and so
//! can reorder them), `Py27Dict::copy` is `dict.copy()`.

use std::collections::HashMap;

use serde_json::{Map, Value};

/// Python 2.7 `hash()` as a C `long` (`ctypes.c_long`).
pub trait Py27Hash {
    fn py27_hash(&self) -> i64;
}

/// `Hash.shash`: CPython 2.7 `string_hash`, over Unicode code points.
pub fn str_hash(s: &str) -> i64 {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return 0;
    };
    let mut x: u64 = u64::from(u32::from(first)) << 7;
    let mut len: u64 = 0;
    for c in s.chars() {
        x = 1_000_003u64.wrapping_mul(x) ^ u64::from(u32::from(c));
        len += 1;
    }
    x ^= len;
    x as i64
}

const PY_HASH_MODULUS: u64 = (1 << 61) - 1;

/// Python 3 `hash(int)` (upstream calls the host interpreter's `hash` for ints).
pub fn int_hash(n: i64) -> i64 {
    let m = (n.unsigned_abs() % PY_HASH_MODULUS) as i64;
    let h = if n < 0 { -m } else { m };
    if h == -1 {
        -2
    } else {
        h
    }
}

/// Python 3 `hash(int(v))` for an integral float of any magnitude.
fn integral_float_hash(v: f64) -> i64 {
    if v.abs() < 9.2e18 {
        return int_hash(v as i64);
    }
    // v = mantissa * 2^exp; 2^61 = 1 (mod 2^61 - 1).
    let bits = v.abs().to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i64 - 1075;
    let mant = u128::from((bits & ((1 << 52) - 1)) | (1 << 52));
    let shifted = (mant % u128::from(PY_HASH_MODULUS)) << (exp.rem_euclid(61) as u32);
    let m = (shifted % u128::from(PY_HASH_MODULUS)) as i64;
    let h = if v < 0.0 { -m } else { m };
    if h == -1 {
        -2
    } else {
        h
    }
}

fn frexp(v: f64) -> (f64, i32) {
    if v == 0.0 || !v.is_finite() {
        return (v, 0);
    }
    let (v, adj) = if v.abs() < f64::MIN_POSITIVE {
        (v * 2f64.powi(54), -54)
    } else {
        (v, 0)
    };
    let bits = v.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i32;
    let m = f64::from_bits((bits & !(0x7ff << 52)) | (1022 << 52));
    (m, exp - 1022 + adj)
}

/// `Hash.fhash`: CPython 2.7 `_Py_HashDouble`.
pub fn float_hash(value: f64) -> i64 {
    if !value.is_finite() {
        // Python raises (int(inf)); JSON values never carry these.
        return 0;
    }
    if value.fract() == 0.0 {
        return integral_float_hash(value);
    }
    let (v, e) = frexp(value);
    let v = v * 2_147_483_648.0;
    let hipart = v.trunc();
    let v = (v - hipart) * 2_147_483_648.0;
    let mut x = (hipart as i64)
        .wrapping_add(v.trunc() as i64)
        .wrapping_add(i64::from(e) << 15);
    if x == -1 {
        x = -2;
    }
    x
}

/// `Hash.thash`: CPython 2.7 `tuplehash`.
pub fn tuple_hash(items: &[&dyn Py27Hash]) -> i64 {
    let mut len = items.len() as i64;
    let mut mult: i64 = 1_000_003;
    let mut x: i64 = 0x345678;
    for y in items {
        len -= 1;
        x = (x ^ y.py27_hash()).wrapping_mul(mult);
        mult = mult.wrapping_add(82520 + len + len);
    }
    x = x.wrapping_add(97531);
    if x == -1 {
        x = -2;
    }
    x
}

impl Py27Hash for str {
    fn py27_hash(&self) -> i64 {
        str_hash(self)
    }
}
impl Py27Hash for String {
    fn py27_hash(&self) -> i64 {
        str_hash(self)
    }
}
impl Py27Hash for i64 {
    fn py27_hash(&self) -> i64 {
        int_hash(*self)
    }
}
impl Py27Hash for f64 {
    fn py27_hash(&self) -> i64 {
        float_hash(*self)
    }
}

const MINSIZE: u64 = 8;
const PERTURB_SHIFT: u32 = 5;
const LARGE_DICT_SIZE_THRESHOLD: usize = 50_000;

#[derive(Debug, Clone, PartialEq)]
enum Slot<K> {
    Empty,
    Key(K),
    Dummy,
}

/// `Py27Keys`: tracks the slot each key would occupy in a CPython 2.7 dict
/// (`dictobject.c` open addressing), which is the iteration order. Two equal `Py27Keys`
/// (same slots, dummies, fill and mask) behave the same under every later operation.
#[derive(Debug, Clone, PartialEq)]
pub struct Py27Keys<K> {
    /// `mask + 1` slots, as CPython's table (upstream keeps only the used ones in a dict).
    table: Vec<Slot<K>>,
    size: usize,
    fill: usize,
    mask: u64,
}

fn empty_table<K>(len: u64) -> Vec<Slot<K>> {
    (0..len).map(|_| Slot::Empty).collect()
}

impl<K> Default for Py27Keys<K> {
    fn default() -> Self {
        Py27Keys {
            table: empty_table(MINSIZE),
            size: 0,
            fill: 0,
            mask: MINSIZE - 1,
        }
    }
}

impl<K: Py27Hash + PartialEq + Clone> Py27Keys<K> {
    pub fn new() -> Self {
        Self::default()
    }

    fn slot(&self, i: u64) -> &Slot<K> {
        &self.table[i as usize]
    }

    fn slot_is(&self, i: u64, k: &K) -> bool {
        matches!(self.slot(i), Slot::Key(x) if x == k)
    }

    fn used(&self, i: u64) -> bool {
        !matches!(self.slot(i), Slot::Empty)
    }

    fn get_key_idx(&self, k: &K) -> u64 {
        let h = k.py27_hash() as u64; // ctypes.c_size_t
        let mut i = h & self.mask;
        if !self.used(i) || self.slot_is(i, k) {
            return i;
        }
        let mut freeslot = matches!(self.slot(i), Slot::Dummy).then_some(i);
        let mut walker = i;
        let mut perturb = h;
        while self.used(i) && !self.slot_is(i, k) {
            walker = (walker << 2)
                .wrapping_add(walker)
                .wrapping_add(perturb)
                .wrapping_add(1);
            i = walker & self.mask;
            match self.slot(i) {
                Slot::Empty => return freeslot.unwrap_or(i),
                Slot::Key(x) if x == k => return i,
                Slot::Dummy if freeslot.is_none() => freeslot = Some(i),
                _ => {}
            }
            perturb >>= PERTURB_SHIFT;
        }
        i
    }

    fn resize(&mut self, request: usize) {
        let mut newsize = MINSIZE;
        while newsize <= request as u64 {
            newsize <<= 1;
        }
        self.mask = newsize - 1;
        let old = std::mem::replace(&mut self.table, empty_table(newsize));
        self.fill = 0;
        self.size = 0;
        for slot in old {
            if let Slot::Key(k) = slot {
                self.add(k);
            }
        }
    }

    /// `remove(key)`.
    pub fn remove(&mut self, key: &K) {
        let i = self.get_key_idx(key);
        let slot = &mut self.table[i as usize];
        if matches!(slot, Slot::Key(_)) {
            *slot = Slot::Dummy;
            self.size -= 1;
        }
    }

    /// `add(key)`.
    pub fn add(&mut self, key: K) {
        let start_size = self.size;
        let i = self.get_key_idx(&key);
        let slot = &mut self.table[i as usize];
        match slot {
            Slot::Empty => {
                self.size += 1;
                self.fill += 1;
                *slot = Slot::Key(key);
            }
            _ => {
                if matches!(slot, Slot::Dummy) {
                    self.size += 1;
                }
                if !matches!(slot, Slot::Key(x) if *x == key) {
                    *slot = Slot::Key(key);
                }
            }
        }
        if self.size > start_size && self.fill * 3 >= ((self.mask + 1) * 2) as usize {
            let factor = if self.size > LARGE_DICT_SIZE_THRESHOLD {
                2
            } else {
                4
            };
            self.resize(self.size * factor);
        }
    }

    /// Keys in Python 2.7 iteration order.
    pub fn keys(&self) -> Vec<K> {
        self.table
            .iter()
            .filter_map(|s| match s {
                Slot::Key(k) => Some(k.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn len(&self) -> usize {
        self.size
    }

    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// `merge(other)` (`PyDict_Merge`): presize, then add each key.
    pub fn merge(&mut self, other: &[K]) {
        if other.is_empty() {
            return;
        }
        if (self.fill + other.len()) * 3 >= ((self.mask + 1) * 2) as usize {
            self.resize((self.size + other.len()) * 2);
        }
        for k in other {
            self.add(k.clone());
        }
    }

    /// `copy()`: a new key list merged from this one's iteration order.
    pub fn copy(&self) -> Self {
        let mut new = Self::new();
        new.merge(&self.keys());
        new
    }

    /// `__deepcopy__`: keys re-added one by one in iteration order.
    pub fn deep_copy(&self) -> Self {
        let mut new = Self::new();
        for slot in &self.table {
            if let Slot::Key(k) = slot {
                new.add(k.clone());
            }
        }
        new
    }

    /// `pop()`: removes and returns the first key in iteration order.
    pub fn pop(&mut self) -> Option<K> {
        let first = self.keys().into_iter().next()?;
        self.remove(&first);
        Some(first)
    }
}

/// `Py27Dict`: a string-keyed dict that iterates in Python 2.7 order.
#[derive(Debug)]
pub struct Py27Dict<V> {
    map: HashMap<String, V>,
    keylist: Py27Keys<String>,
}

impl<V> Default for Py27Dict<V> {
    fn default() -> Self {
        Py27Dict {
            map: HashMap::new(),
            keylist: Py27Keys::default(),
        }
    }
}

impl<V: PartialEq> PartialEq for Py27Dict<V> {
    /// Dict equality ignores order, as in Python.
    fn eq(&self, other: &Self) -> bool {
        self.map == other.map
    }
}

impl<V: Clone> Clone for Py27Dict<V> {
    /// `copy.deepcopy(d)`: may reorder keys, exactly as upstream.
    fn clone(&self) -> Self {
        Py27Dict {
            map: self.map.clone(),
            keylist: self.keylist.deep_copy(),
        }
    }
}

impl<V> Py27Dict<V> {
    pub fn new() -> Self {
        Self::default()
    }

    /// `d[key] = value`.
    pub fn insert(&mut self, key: impl Into<String>, value: V) {
        let key = key.into();
        self.map.insert(key.clone(), value);
        self.keylist.add(key);
    }

    /// `del d[key]` / `d.pop(key, None)`.
    pub fn remove(&mut self, key: &str) -> Option<V> {
        let v = self.map.remove(key);
        self.keylist.remove(&key.to_owned());
        v
    }

    pub fn get(&self, key: &str) -> Option<&V> {
        self.map.get(key)
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut V> {
        self.map.get_mut(key)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.map.contains_key(key)
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Keys in Python 2.7 order.
    pub fn keys(&self) -> Vec<String> {
        self.keylist.keys()
    }

    /// `(key, value)` pairs in Python 2.7 order.
    pub fn iter(&self) -> impl Iterator<Item = (String, &V)> + '_ {
        self.keylist.keys().into_iter().filter_map(move |k| {
            let v = self.map.get(&k)?;
            Some((k, v))
        })
    }

    pub fn values(&self) -> Vec<&V> {
        self.iter().map(|(_, v)| v).collect()
    }

    /// `d.update(other_dict)`: the incoming keys are merged first (presizing the table),
    /// then assigned. `pairs` must be in the other dict's iteration order.
    pub fn update_from_dict(&mut self, pairs: Vec<(String, V)>) {
        let keys: Vec<String> = pairs.iter().map(|(k, _)| k.clone()).collect();
        self.keylist.merge(&keys);
        for (k, v) in pairs {
            self.insert(k, v);
        }
    }

    /// `d.update(iterable_of_pairs)` / `d.update(**kwargs)`: plain assignment per pair.
    pub fn update_from_pairs(&mut self, pairs: impl IntoIterator<Item = (String, V)>) {
        for (k, v) in pairs {
            self.insert(k, v);
        }
    }

    /// `d.setdefault(key, default)`.
    pub fn setdefault(&mut self, key: &str, default: V) -> &mut V {
        if !self.map.contains_key(key) {
            self.insert(key, default);
        }
        self.map.get_mut(key).expect("inserted above")
    }

    /// `d.popitem()`: the first item in iteration order.
    pub fn popitem(&mut self) -> Option<(String, V)> {
        let key = self.keylist.pop()?;
        let v = self.map.remove(&key)?;
        Some((key, v))
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.keylist = Py27Keys::new();
    }
}

impl<V: Clone> Py27Dict<V> {
    /// `d.copy()`: shallow copy with `Py27Keys.copy()` of the key list.
    pub fn copy(&self) -> Self {
        Py27Dict {
            map: self.map.clone(),
            keylist: self.keylist.copy(),
        }
    }
}

impl<K: Into<String>, V> FromIterator<(K, V)> for Py27Dict<V> {
    /// `Py27Dict()` followed by `d[k] = v` per pair.
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        let mut d = Py27Dict::new();
        for (k, v) in iter {
            d.insert(k, v);
        }
        d
    }
}

impl Py27Dict<Value> {
    /// The dict as a JSON object whose insertion order is the Python 2.7 order.
    pub fn to_json_object(&self) -> Map<String, Value> {
        self.iter().map(|(k, v)| (k, v.clone())).collect()
    }
}

/// Reorder a JSON object's keys into the order a `Py27Dict` built by inserting them in
/// their current order would iterate (`_convert_to_py27_type` on a fresh dict).
pub fn py27_order<K: Py27Hash + PartialEq + Clone>(keys: &[K]) -> Vec<K> {
    let mut kl = Py27Keys::new();
    for k in keys {
        kl.add(k.clone());
    }
    kl.keys()
}

fn get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.as_object()?.get(key)
}

fn truthy(v: Option<&Value>) -> bool {
    v.is_some_and(crate::logical_id::is_truthy)
}

/// `_template_has_api_resource`: an explicit `AWS::Serverless::Api`, or a Function /
/// StateMachine with an `Api` event.
pub fn template_has_api_resource(template: &Value) -> bool {
    let Some(resources) = get(template, "Resources").and_then(Value::as_object) else {
        return false;
    };
    for r in resources.values() {
        let ty = get(r, "Type").and_then(Value::as_str);
        if ty == Some("AWS::Serverless::Api") {
            return true;
        }
        if matches!(
            ty,
            Some("AWS::Serverless::Function" | "AWS::Serverless::StateMachine")
        ) {
            let events = get(r, "Properties").and_then(|p| get(p, "Events"));
            if let Some(events) = events.and_then(Value::as_object) {
                if events
                    .values()
                    .any(|e| get(e, "Type").and_then(Value::as_str) == Some("Api"))
                {
                    return true;
                }
            }
        }
    }
    false
}

/// `_template_has_httpapi_resource_with_default_authorizer`.
pub fn template_has_httpapi_resource_with_default_authorizer(template: &Value) -> bool {
    let global_default = get(template, "Globals")
        .and_then(|g| get(g, "HttpApi"))
        .and_then(|h| get(h, "Auth"))
        .filter(|a| a.is_object())
        .is_some_and(|a| truthy(get(a, "DefaultAuthorizer")));
    let Some(resources) = get(template, "Resources").and_then(Value::as_object) else {
        return false;
    };
    for r in resources.values() {
        if get(r, "Type").and_then(Value::as_str) == Some("AWS::Serverless::HttpApi") {
            let auth = get(r, "Properties").and_then(|p| get(p, "Auth"));
            let local = auth
                .filter(|a| a.is_object() && truthy(Some(a)))
                .is_some_and(|a| truthy(get(a, "DefaultAuthorizer")));
            if local || global_default {
                return true;
            }
        }
    }
    if global_default {
        for r in resources.values() {
            if get(r, "Type").and_then(Value::as_str) == Some("AWS::Serverless::Function") {
                let events = get(r, "Properties").and_then(|p| get(p, "Events"));
                if let Some(events) = events.and_then(Value::as_object) {
                    if events
                        .values()
                        .any(|e| get(e, "Type").and_then(Value::as_str) == Some("HttpApi"))
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Whether `to_py27_compatible_template` converts anything for this template.
pub fn template_needs_py27(template: &Value) -> bool {
    template_has_api_resource(template)
        || template_has_httpapi_resource_with_default_authorizer(template)
}

#[cfg(test)]
mod tests {
    //! Ported from upstream `tests/utils/test_py27hash_fix.py` (TestPy27UniStr hash,
    //! TestPy27Keys, TestPy27Dict, the predicate parts of TestToPy27CompatibleTemplate).
    //! Hash values were computed with upstream `Hash.hash` on CPython 3.12.
    use super::*;
    use serde_json::json;

    #[test]
    fn hashes_match_upstream() {
        assert_eq!(str_hash("abcdef"), 484452592760221083);
        assert_eq!(str_hash(""), 0);
        assert_eq!(str_hash("a"), 12416037344);
        assert_eq!(str_hash("Ref"), -102831656949585764);
        assert_eq!(str_hash("Ref") as u64, 18343912416759965852);
        assert_eq!(str_hash("MyCognitoAuth"), -1864927897512113944);
        assert_eq!(str_hash("é😀"), 29824178921149049);
        assert_eq!(str_hash(&"x".repeat(300)), -6227987607937008180);
        for (v, h) in [
            (0, 0),
            (1, 1),
            (-1, -2),
            (-2, -2),
            (2305843009213693951, 0),
            (2305843009213693952, 1),
            (-2305843009213693952, -2),
        ] {
            assert_eq!(int_hash(v), h, "{v}");
        }
        for (v, h) in [
            (1.5, 1610645504),
            (-2.25, -1207894016),
            (0.1, 2576882278),
            (1e300, 1224995262755759164),
            (3.0, 3),
            (-1.0, -2),
            (1e-300, 3316461835),
        ] {
            assert_eq!(float_hash(v), h, "{v}");
        }
        assert_eq!(tuple_hash(&[&"a".to_string(), &1i64]), -3828833845468547008);
        assert_eq!(tuple_hash(&[]), 3527539);
    }

    fn keys_of(input: &[&str]) -> Py27Keys<String> {
        let mut k = Py27Keys::new();
        for s in input {
            k.add(s.to_string());
        }
        k
    }

    #[test]
    fn keys_merge() {
        let mut k = keys_of(&["a", "b", "c", "d"]);
        assert_eq!(k.keys(), ["a", "c", "b", "d"]);
        k.merge(&["d", "e", "f", "g"].map(String::from));
        assert_eq!(k.keys(), ["a", "c", "b", "e", "d", "g", "f"]);
    }

    #[test]
    fn keys_copy_and_pop() {
        let mut k = keys_of(&["a", "b", "c", "d"]);
        assert_eq!(k.copy().keys(), ["a", "c", "b", "d"]);
        assert_eq!(k.pop().as_deref(), Some("a"));
    }

    fn dict_of(keys: &[&str]) -> Py27Dict<Value> {
        let mut d = Py27Dict::new();
        for k in keys {
            d.insert(*k, json!(""));
        }
        d
    }

    fn validate(d: &Py27Dict<Value>, expected: &[&str], copied: &[&[usize]]) {
        assert_eq!(d.keys(), expected);
        let mut d = d.clone();
        for (n, want) in copied.iter().enumerate() {
            if n > 0 {
                d = d.clone();
            }
            let idx: Vec<usize> = d
                .keys()
                .iter()
                .map(|k| expected.iter().position(|e| e == k).unwrap())
                .collect();
            assert_eq!(&idx, want);
        }
    }

    #[test]
    fn iteration_order_01() {
        let paths = [
            "/users",
            "/users",
            "/any/lambdatokennone",
            "/any/cognitomultiple",
            "/any/lambdatoken",
            "/any/default",
            "/any/lambdarequest",
            "/users",
            "/users",
            "/users",
            "/",
            "/any/noauth",
        ];
        let d = dict_of(&paths);
        validate(
            &d,
            &[
                "/any/cognitomultiple",
                "/any/lambdarequest",
                "/any/default",
                "/any/lambdatoken",
                "/any/lambdatokennone",
                "/",
                "/any/noauth",
                "/users",
            ],
            &[&[0, 1, 2, 3, 4, 5, 6, 7]],
        );
    }

    const AUTHS: [&str; 6] = [
        "MyCognitoAuth",
        "MyLambdaTokenAuthNoneFunctionInvokeRole",
        "MyCognitoAuthMultipleUserPools",
        "MyLambdaTokenAuth",
        "MyLambdaRequestAuth",
        "api_key",
    ];

    #[test]
    fn iteration_order_02() {
        let d = dict_of(&AUTHS[..5]);
        validate(&d, &AUTHS[..5], &[&[0, 1, 2, 3, 4]]);
    }

    const ORDER_03: [&str; 6] = [
        "MyLambdaTokenAuthNoneFunctionInvokeRole",
        "api_key",
        "MyLambdaRequestAuth",
        "MyCognitoAuth",
        "MyLambdaTokenAuth",
        "MyCognitoAuthMultipleUserPools",
    ];

    #[test]
    fn iteration_order_03() {
        let d = dict_of(&AUTHS);
        validate(
            &d,
            &ORDER_03,
            &[
                &[0, 5, 2, 3, 4, 1],
                &[0, 1, 2, 3, 4, 5],
                &[0, 5, 2, 3, 4, 1],
            ],
        );
    }

    #[test]
    fn iteration_order_04_deepcopy_between_inserts() {
        let mut d = Py27Dict::new();
        for k in &AUTHS[..5] {
            d.insert(*k, json!(""));
            d = d.clone();
        }
        assert!(!d.contains_key("api_key"));
        d.insert("api_key", json!(""));
        validate(
            &d,
            &ORDER_03,
            &[
                &[0, 5, 2, 3, 4, 1],
                &[0, 1, 2, 3, 4, 5],
                &[0, 5, 2, 3, 4, 1],
            ],
        );
    }

    #[test]
    fn iteration_order_05_update() {
        let mut d = Py27Dict::new();
        for k in &AUTHS[..5] {
            d.insert(*k, json!(""));
            d = d.clone();
        }
        d.update_from_dict(vec![("api_key".into(), json!(""))]);
        validate(
            &d,
            &[
                "MyLambdaTokenAuthNoneFunctionInvokeRole",
                "api_key",
                "MyLambdaTokenAuth",
                "MyLambdaRequestAuth",
                "MyCognitoAuth",
                "MyCognitoAuthMultipleUserPools",
            ],
            &[
                &[0, 5, 3, 4, 2, 1],
                &[0, 1, 3, 4, 2, 5],
                &[0, 5, 3, 4, 2, 1],
            ],
        );
    }

    #[test]
    fn iteration_order_06_mixed_operations() {
        let mut d = Py27Dict::new();
        d.insert("info", json!(""));
        d.insert("paths", json!({}));
        d.insert("openapi", json!("3.1.1"));
        assert_eq!(d.keys(), ["info", "paths", "openapi"]);
        d.insert("securityDefinitions", json!({}));
        assert_eq!(
            d.keys(),
            ["info", "paths", "securityDefinitions", "openapi"]
        );
        d = d.clone();
        assert_eq!(
            d.keys(),
            ["info", "paths", "openapi", "securityDefinitions"]
        );
        d.insert("components", json!({}));
        assert_eq!(
            d.keys(),
            [
                "info",
                "paths",
                "openapi",
                "components",
                "securityDefinitions"
            ]
        );
        d.remove("securityDefinitions");
        assert_eq!(d.keys(), ["info", "paths", "openapi", "components"]);
        d.insert("securityDefinitions", json!({}));
        assert_eq!(
            d.keys(),
            [
                "info",
                "paths",
                "openapi",
                "components",
                "securityDefinitions"
            ]
        );
        d.remove("securityDefinitions");
        assert_eq!(d.keys(), ["info", "paths", "openapi", "components"]);
        d = d.clone();
        assert_eq!(d.keys(), ["info", "paths", "components", "openapi"]);
    }

    #[test]
    fn iteration_order_07_setdefault() {
        let input = ["get", "post", "patch", "delete", "put"];
        let mut a = Py27Dict::new();
        let mut b = Py27Dict::new();
        for k in input {
            a.insert(k, json!({}));
            b.setdefault(k, json!({}));
        }
        assert!(a == b);
        assert_eq!(a.keys(), b.keys());
        let expected = ["put", "delete", "post", "patch", "get"];
        let copied: [&[usize]; 4] = [
            &[0, 2, 3, 4, 1],
            &[0, 1, 2, 4, 3],
            &[0, 3, 2, 4, 1],
            &[0, 1, 2, 4, 3],
        ];
        validate(&a, &expected, &copied);
        validate(&b, &expected, &copied);
    }

    #[test]
    fn dict_operations() {
        let mut d: Py27Dict<Value> = [("a", json!("b")), ("c", json!("d"))].into_iter().collect();
        assert_eq!(d.len(), 2);
        assert_eq!(d.values(), [&json!("b"), &json!("d")]);
        assert_eq!(d.copy(), d);
        assert_eq!(d.setdefault("a", json!("c")), &json!("b"));
        assert_eq!(d.setdefault("e", json!("c")), &json!("c"));
        assert_eq!(d.remove("a"), Some(json!("b")));
        assert_eq!(d.remove("zz"), None);
        d.update_from_pairs([("f".to_string(), json!(1))]);
        assert_eq!(d.len(), 3);
        let first = d.keys()[0].clone();
        assert_eq!(d.popitem().map(|(k, _)| k), Some(first));
        d.clear();
        assert!(d.is_empty());
        assert_eq!(d.popitem(), None);
    }

    #[test]
    fn to_json_object_uses_py27_order() {
        let d: Py27Dict<Value> = ["get", "post", "patch", "delete", "put"]
            .into_iter()
            .map(|k| (k, json!({})))
            .collect();
        let obj = d.to_json_object();
        let keys: Vec<&String> = obj.keys().collect();
        assert_eq!(keys, ["put", "delete", "post", "patch", "get"]);
        assert_eq!(
            py27_order(&["get", "post", "patch", "delete", "put"].map(String::from)),
            ["put", "delete", "post", "patch", "get"]
        );
    }

    #[test]
    fn predicates() {
        let no_api = json!({"Resources": {"F": {"Type": "AWS::Serverless::Function",
            "Properties": {"Events": {"S": {"Type": "SQS"}}}}}});
        assert!(!template_needs_py27(&no_api));
        let explicit = json!({"Resources": {"A": {"Type": "AWS::Serverless::Api"}}});
        assert!(template_has_api_resource(&explicit));
        let implicit = json!({"Resources": {"F": {"Type": "AWS::Serverless::Function",
            "Properties": {"Events": {"A": {"Type": "Api"}}}}}});
        assert!(template_has_api_resource(&implicit));
        let invalid_events = json!({"Resources": {"F": {"Type": "AWS::Serverless::Function",
            "Properties": {"Events": "nope"}}}});
        assert!(!template_needs_py27(&invalid_events));
        let http_local = json!({"Resources": {"H": {"Type": "AWS::Serverless::HttpApi",
            "Properties": {"Auth": {"DefaultAuthorizer": "A"}}}}});
        assert!(template_has_httpapi_resource_with_default_authorizer(
            &http_local
        ));
        let http_none = json!({"Resources": {"H": {"Type": "AWS::Serverless::HttpApi",
            "Properties": {"Auth": {"Authorizers": {}}}}}});
        assert!(!template_has_httpapi_resource_with_default_authorizer(
            &http_none
        ));
        let global = json!({"Globals": {"HttpApi": {"Auth": {"DefaultAuthorizer": "A"}}},
            "Resources": {"H": {"Type": "AWS::Serverless::HttpApi"}}});
        assert!(template_has_httpapi_resource_with_default_authorizer(
            &global
        ));
        let global_implicit = json!({"Globals": {"HttpApi": {"Auth": {"DefaultAuthorizer": "A"}}},
            "Resources": {"F": {"Type": "AWS::Serverless::Function",
                "Properties": {"Events": {"E": {"Type": "HttpApi"}}}}}});
        assert!(template_has_httpapi_resource_with_default_authorizer(
            &global_implicit
        ));
        let no_globals = json!({"Resources": {"F": {"Type": "AWS::Serverless::Function",
                "Properties": {"Events": {"E": {"Type": "HttpApi"}}}}}});
        assert!(!template_has_httpapi_resource_with_default_authorizer(
            &no_globals
        ));
    }
}
