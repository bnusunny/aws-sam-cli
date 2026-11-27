//! samcli's sanity check of the written template (`parse_yaml_file` -> `yaml_parse`):
//! PyYAML 6 `SafeLoader` with samcli's overrides (mappings through `_dict_constructor`
//! into an `OrderedDict`, timestamps kept as `str`, every `!`-tag through
//! `intrinsics_multi_constructor`).
//!
//! Only the outcome matters (the parsed template is thrown away), so this composes the
//! node tree and walks it the way the constructors would, raising what they raise. A
//! scalar the 1.1 resolver tags implicitly always constructs; only explicitly tagged ones
//! are checked.

use std::collections::HashMap;
use std::rc::Rc;

use super::constructor::b64_decode;
use super::parser::{EvK, Parser};
use super::Error;

enum Kind {
    Scalar(String),
    Seq(Vec<Rc<PNode>>),
    Map(Vec<(Rc<PNode>, Rc<PNode>)>),
}

type Pair = (Rc<PNode>, Rc<PNode>);

struct PNode {
    /// The explicit tag (`None` when implicit).
    tag: Option<String>,
    kind: Kind,
}

/// What a constructed value is, as far as hashing goes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Out {
    Hashable,
    /// `list`, `OrderedDict`, `dict`, `set`: the type name for `unhashable type: '...'`.
    Unhashable(&'static str),
}

fn compose_err(m: String) -> Error {
    Error::Composer(m)
}

/// `yaml.safe_load(text)`: `Ok(())`, or the exception it raises.
pub fn safe_load(p: &mut Parser) -> Result<(), Error> {
    p.get_event()?; // StreamStart
    let mut doc = None;
    if !p.check_event(EvK::StreamEnd)? {
        p.get_event()?; // DocumentStart
        let mut anchors = HashMap::new();
        doc = Some(compose_node(p, &mut anchors)?);
        p.get_event()?; // DocumentEnd
    }
    if !p.check_event(EvK::StreamEnd)? {
        return Err(compose_err(
            "expected a single document in the stream; but found another document".into(),
        ));
    }
    p.get_event()?;
    if let Some(d) = doc {
        construct(&d)?;
    }
    Ok(())
}

fn compose_node(
    p: &mut Parser,
    anchors: &mut HashMap<String, Rc<PNode>>,
) -> Result<Rc<PNode>, Error> {
    let k = p
        .peek_event()?
        .map(|e| e.k)
        .ok_or_else(|| compose_err("unexpected end of events".into()))?;
    if k == EvK::Alias {
        let e = p.get_event()?;
        let a = e.anchor.unwrap_or_default();
        return anchors
            .get(&a)
            .cloned()
            .ok_or_else(|| compose_err(format!("found undefined alias '{a}'")));
    }
    let anchor = p.peek_event()?.and_then(|e| e.anchor.clone());
    if let Some(a) = &anchor {
        if anchors.contains_key(a) {
            return Err(compose_err(format!(
                "found duplicate anchor '{a}'; first occurrence; second occurrence"
            )));
        }
    }
    let e = p.get_event()?;
    let tag = e.tag.as_ref().map(|t| t.trval()).filter(|t| t != "!");
    let node = match k {
        EvK::Scalar => Rc::new(PNode {
            tag,
            kind: Kind::Scalar(e.value),
        }),
        EvK::SequenceStart => {
            // the anchor is registered before the children are composed
            let mut items = Vec::new();
            let placeholder = anchor.clone();
            if let Some(a) = &placeholder {
                anchors.insert(
                    a.clone(),
                    Rc::new(PNode {
                        tag: None,
                        kind: Kind::Seq(Vec::new()),
                    }),
                );
            }
            while !p.check_event(EvK::SequenceEnd)? {
                items.push(compose_node(p, anchors)?);
            }
            p.get_event()?;
            Rc::new(PNode {
                tag,
                kind: Kind::Seq(items),
            })
        }
        EvK::MappingStart => {
            if let Some(a) = &anchor {
                anchors.insert(
                    a.clone(),
                    Rc::new(PNode {
                        tag: None,
                        kind: Kind::Map(Vec::new()),
                    }),
                );
            }
            let mut pairs = Vec::new();
            while !p.check_event(EvK::MappingEnd)? {
                let key = compose_node(p, anchors)?;
                let value = compose_node(p, anchors)?;
                pairs.push((key, value));
            }
            p.get_event()?;
            Rc::new(PNode {
                tag,
                kind: Kind::Map(pairs),
            })
        }
        _ => return Err(compose_err(format!("unexpected event {k:?}"))),
    };
    if let Some(a) = anchor {
        anchors.insert(a, node.clone());
    }
    Ok(node)
}

fn ctor(m: impl Into<String>) -> Error {
    Error::Constructor(m.into())
}

fn py(m: impl Into<String>) -> Error {
    Error::Python(m.into())
}

fn id_name(n: &PNode) -> &'static str {
    match n.kind {
        Kind::Scalar(_) => "scalar",
        Kind::Seq(_) => "sequence",
        Kind::Map(_) => "mapping",
    }
}

fn scalar(n: &PNode) -> Result<&str, Error> {
    match &n.kind {
        Kind::Scalar(v) => Ok(v),
        _ => Err(ctor(format!(
            "expected a scalar node, but found {}",
            id_name(n)
        ))),
    }
}

/// `SafeConstructor.flatten_mapping`: the merged pairs then the node's own.
fn flatten(n: &PNode) -> Result<Vec<Pair>, Error> {
    let Kind::Map(pairs) = &n.kind else {
        return Err(ctor(format!(
            "expected a mapping node, but found {}",
            id_name(n)
        )));
    };
    let mut merge = Vec::new();
    let mut own = Vec::new();
    for (k, v) in pairs {
        if k.tag.is_none() && matches!(&k.kind, Kind::Scalar(s) if s == "<<") {
            match &v.kind {
                Kind::Map(_) => merge.extend(flatten(v)?),
                Kind::Seq(subs) => {
                    let mut sub_merge = Vec::new();
                    for s in subs {
                        if !matches!(s.kind, Kind::Map(_)) {
                            return Err(ctor(format!(
                                "while constructing a mapping: expected a mapping for merging, but found {}",
                                id_name(s)
                            )));
                        }
                        sub_merge.push(flatten(s)?);
                    }
                    for m in sub_merge.into_iter().rev() {
                        merge.extend(m);
                    }
                }
                _ => {
                    return Err(ctor(format!(
                        "while constructing a mapping: expected a mapping or list of mappings for merging, but found {}",
                        id_name(v)
                    )))
                }
            }
        } else {
            own.push((k.clone(), v.clone()));
        }
    }
    merge.extend(own);
    Ok(merge)
}

/// `construct_object`: what the node becomes, or the error its constructor raises.
fn construct(n: &PNode) -> Result<Out, Error> {
    let tag = match &n.tag {
        None => {
            return match &n.kind {
                Kind::Scalar(_) => Ok(Out::Hashable),
                Kind::Seq(items) => {
                    for i in items {
                        construct(i)?;
                    }
                    Ok(Out::Unhashable("list"))
                }
                Kind::Map(_) => dict_constructor(n),
            }
        }
        Some(t) => t.as_str(),
    };
    if let Some(local) = tag.strip_prefix('!') {
        // intrinsics_multi_constructor -> {cfntag: value}
        let _ = local;
        match &n.kind {
            Kind::Scalar(_) => {}
            Kind::Seq(items) => {
                for i in items {
                    construct(i)?;
                }
            }
            Kind::Map(_) => {
                // SafeConstructor.construct_mapping: keys must be hashable
                for (k, v) in flatten(n)? {
                    if let Out::Unhashable(_) = construct(&k)? {
                        return Err(ctor("while constructing a mapping: found unhashable key"));
                    }
                    construct(&v)?;
                }
            }
        }
        return Ok(Out::Unhashable("dict"));
    }
    let Some(name) = tag.strip_prefix("tag:yaml.org,2002:") else {
        return Err(ctor(format!(
            "could not determine a constructor for the tag '{tag}'"
        )));
    };
    match name {
        "null" | "str" | "timestamp" => {
            scalar(n)?;
            Ok(Out::Hashable)
        }
        "bool" => {
            let v = scalar(n)?.to_lowercase();
            match v.as_str() {
                "yes" | "no" | "true" | "false" | "on" | "off" => Ok(Out::Hashable),
                _ => Err(py(format!("KeyError: '{v}'"))),
            }
        }
        "int" => {
            let v = scalar(n)?.replace('_', "");
            let body = v.strip_prefix(['-', '+']).unwrap_or(&v);
            let ok = if body == "0" {
                true
            } else if let Some(b) = body.strip_prefix("0b") {
                i_ok(b, 2)
            } else if let Some(h) = body.strip_prefix("0x") {
                i_ok(h, 16)
            } else if body.starts_with('0') {
                i_ok(body, 8)
            } else if body.contains(':') {
                body.split(':').all(|d| i_ok(d, 10))
            } else {
                i_ok(body, 10)
            };
            if v.is_empty() {
                return Err(py("IndexError: string index out of range"));
            }
            if ok {
                Ok(Out::Hashable)
            } else {
                Err(py(format!("ValueError: invalid literal for int(): '{v}'")))
            }
        }
        "float" => {
            let v = scalar(n)?.replace('_', "").to_lowercase();
            let body = v.strip_prefix(['-', '+']).unwrap_or(&v);
            if v.is_empty() {
                return Err(py("IndexError: string index out of range"));
            }
            let ok = body == ".inf"
                || body == ".nan"
                || if body.contains(':') {
                    body.split(':').all(f_ok)
                } else {
                    f_ok(body)
                };
            if ok {
                Ok(Out::Hashable)
            } else {
                Err(py(format!(
                    "ValueError: could not convert string to float: '{v}'"
                )))
            }
        }
        "binary" => {
            let v = scalar(n)?;
            if !v.is_ascii() {
                return Err(ctor("failed to convert base64 data into ascii"));
            }
            b64_decode(v)
                .map(|_| Out::Hashable)
                .ok_or_else(|| ctor("failed to decode base64 data: Incorrect padding"))
        }
        "omap" | "pairs" => {
            let Kind::Seq(subs) = &n.kind else {
                return Err(ctor(format!(
                    "while constructing an ordered map: expected a sequence, but found {}",
                    id_name(n)
                )));
            };
            for s in subs {
                match &s.kind {
                    Kind::Map(p) if p.len() == 1 => {
                        construct(&p[0].0)?;
                        construct(&p[0].1)?;
                    }
                    Kind::Map(p) => {
                        return Err(ctor(format!(
                            "while constructing an ordered map: expected a single mapping item, but found {} items",
                            p.len()
                        )))
                    }
                    _ => {
                        return Err(ctor(format!(
                            "while constructing an ordered map: expected a mapping of length 1, but found {}",
                            id_name(s)
                        )))
                    }
                }
            }
            Ok(Out::Unhashable("list"))
        }
        "set" => {
            for (k, v) in flatten(n)? {
                if let Out::Unhashable(_) = construct(&k)? {
                    return Err(ctor("while constructing a mapping: found unhashable key"));
                }
                construct(&v)?;
            }
            Ok(Out::Unhashable("set"))
        }
        "seq" => {
            let Kind::Seq(items) = &n.kind else {
                return Err(ctor(format!(
                    "expected a sequence node, but found {}",
                    id_name(n)
                )));
            };
            for i in items {
                construct(i)?;
            }
            Ok(Out::Unhashable("list"))
        }
        "map" => dict_constructor(n),
        _ => Err(ctor(format!(
            "could not determine a constructor for the tag '{tag}'"
        ))),
    }
}

/// samcli's `_dict_constructor`: `flatten_mapping`, `construct_pairs`, `OrderedDict`.
fn dict_constructor(n: &PNode) -> Result<Out, Error> {
    let pairs = flatten(n)?;
    let mut keys = Vec::new();
    for (k, v) in &pairs {
        keys.push(construct(k)?);
        construct(v)?;
    }
    for k in keys {
        if let Out::Unhashable(t) = k {
            let t = if t == "OrderedDict" {
                "collections.OrderedDict"
            } else {
                t
            };
            return Err(py(format!("TypeError: unhashable type: '{t}'")));
        }
    }
    Ok(Out::Unhashable("OrderedDict"))
}

/// `int(d, base)` succeeds (`int()` takes its own sign and surrounding spaces).
fn i_ok(d: &str, base: u32) -> bool {
    let d = d.trim();
    let d = d.strip_prefix(['-', '+']).unwrap_or(d);
    !d.is_empty() && d.chars().all(|c| c.is_digit(base))
}

fn f_ok(d: &str) -> bool {
    let ok_chars = d
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | '+' | '-'));
    ok_chars && d.chars().any(|c| c.is_ascii_digit()) && d.parse::<f64>().is_ok()
}
