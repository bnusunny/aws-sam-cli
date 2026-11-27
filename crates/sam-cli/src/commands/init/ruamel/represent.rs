//! `RoundTripRepresenter` (data -> nodes, comments moved onto nodes) and `Serializer`
//! (nodes -> events).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use super::comments::{clist, get, set, slice, CList, Slot};
use super::emitter::{EEv, EK};
use super::{resolve_v, CMap, CSeq, Data, DocInfo, Error, IntKind, Key, MapKind, PyInt, Tag};

enum RKind {
    Scalar(String),
    Seq(Vec<RNode>),
    Map(Vec<(RNode, RNode)>),
}

struct RNode {
    tag: Tag,
    kind: RKind,
    style: Option<char>,
    comment: Option<CList>,
    flow_style: Option<bool>,
    anchor: Option<String>,
}

fn scalar(tag: Tag, value: String, style: Option<char>, comment: Option<CList>) -> RNode {
    RNode {
        tag,
        kind: RKind::Scalar(value),
        style,
        comment,
        flow_style: None,
        anchor: None,
    }
}

fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// `for ct in lst: ct.reset()`: `false` when an element is a plain `str` (the
/// `AttributeError` the representer's `try` swallows), after resetting the ones before.
fn reset_list(s: &Slot) -> bool {
    if let Slot::Toks(l) = s {
        for c in l.borrow().iter() {
            if c.borrow().raw {
                return false;
            }
            c.borrow_mut().pre_done = false;
        }
    }
    true
}

/// Resets the node's and the items' pre comments; `false` if the representer's
/// `except AttributeError` would have fired.
fn reset_all<K>(ca: &super::Ca<K>) -> bool {
    if let Some(c) = &ca.comment {
        if !c.borrow().is_empty() && get(c, 1).truthy() && !reset_list(&get(c, 1)) {
            return false;
        }
    }
    for (_, v) in &ca.items {
        if !v.borrow().is_empty() && !reset_list(&get(v, 1)) {
            return false;
        }
    }
    true
}

/// Python `repr(float)`: the shortest round-trip digits, scientific below 1e-4 and from
/// 1e16 on.
pub fn py_float_repr(v: f64) -> String {
    if v == 0.0 {
        return if v.is_sign_negative() { "-0.0" } else { "0.0" }.into();
    }
    let e = format!("{v:e}");
    let (m, exp) = e.split_once('e').expect("exponent");
    let exp: i64 = exp.parse().expect("exponent");
    let (neg, m) = match m.strip_prefix('-') {
        Some(m) => (true, m),
        None => (false, m),
    };
    let digits: String = m.chars().filter(|c| *c != '.').collect();
    let sign = if neg { "-" } else { "" };
    if !(-4..16).contains(&exp) {
        let mant = if digits.len() > 1 {
            format!("{}.{}", &digits[..1], &digits[1..])
        } else {
            digits.clone()
        };
        let es = if exp < 0 { "-" } else { "+" };
        return format!("{sign}{mant}e{es}{:02}", exp.abs());
    }
    let n = digits.len() as i64;
    if exp >= 0 {
        let int_len = exp + 1;
        if n <= int_len {
            format!("{sign}{digits}{}.0", "0".repeat((int_len - n) as usize))
        } else {
            let (a, b) = digits.split_at(int_len as usize);
            format!("{sign}{a}.{b}")
        }
    } else {
        format!("{sign}0.{}{digits}", "0".repeat((-exp - 1) as usize))
    }
}

/// `base64.encodebytes`: lines of 76 characters, each ending in a newline.
fn b64_encode_lines(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut flat = Vec::new();
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        flat.push(A[(n >> 18) as usize & 63] as char);
        flat.push(A[(n >> 12) as usize & 63] as char);
        flat.push(if c.len() > 1 {
            A[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        flat.push(if c.len() > 2 {
            A[n as usize & 63] as char
        } else {
            '='
        });
    }
    let mut out = String::new();
    for line in flat.chunks(76) {
        out.extend(line);
        out.push('\n');
    }
    out
}

/// `insert_underscore(prefix, s, underscore)`.
fn insert_underscore(prefix: &str, s: String, u: Option<(usize, bool, bool)>) -> String {
    let Some((group, lead, trail)) = u else {
        return format!("{prefix}{s}");
    };
    let mut v: Vec<char> = s.chars().collect();
    if group > 0 {
        let mut pos = v.len() as i64 - group as i64;
        while pos > 0 {
            v.insert(pos as usize, '_');
            pos -= group as i64;
        }
    }
    let mut s: String = v.into_iter().collect();
    if lead {
        s.insert(0, '_');
    }
    if trail {
        s.push('_');
    }
    format!("{prefix}{s}")
}

/// `represent_scalar_int` & co (`represent_int` for a plain `int`).
fn int_text(i: &PyInt, v11: bool) -> String {
    let (base, upper, prefix) = match i.kind {
        IntKind::Plain | IntKind::Dec => (10, false, ""),
        IntKind::Bin => (2, false, "0b"),
        IntKind::Oct => (8, false, if v11 { "0" } else { "0o" }),
        IntKind::Hex => (16, false, "0x"),
        IntKind::HexCaps => (16, true, "0x"),
    };
    let s = i.value.format(base, upper, i.width);
    if i.kind == IntKind::Plain {
        return s;
    }
    insert_underscore(prefix, s, i.underscore)
}

/// A block scalar's EOL comment as the node comment `[None, [comment]]`.
fn block_comment(c: Option<super::Ct>) -> Option<CList> {
    c.map(|c| clist(vec![Slot::None, Slot::Toks(super::toklist(vec![c]))]))
}

struct Rep {
    v11: bool,
}

/// A mapping's `ca.items` by key, for one lookup per item: str keys hashed, the (rare)
/// others compared in turn; the first entry for a key wins, as a scan would find it.
#[derive(Default)]
struct ItemComments {
    strs: HashMap<String, CList>,
    others: Vec<(Key, CList)>,
}

impl ItemComments {
    fn new(items: &[(Key, CList)]) -> ItemComments {
        let mut ic = ItemComments::default();
        for (k, l) in items {
            match k.str_value() {
                Some(s) => {
                    ic.strs.entry(s.to_owned()).or_insert_with(|| l.clone());
                }
                None => ic.others.push((k.clone(), l.clone())),
            }
        }
        ic
    }
    fn get(&self, k: &Key) -> Option<&CList> {
        match k.str_value() {
            Some(s) => self.strs.get(s),
            None => self.others.iter().find(|(key, _)| key == k).map(|(_, l)| l),
        }
    }
}

impl Rep {
    fn represent(&self, data: &Data) -> Result<RNode, Error> {
        Ok(match data {
            Data::Str(s) => scalar(Tag::core("str"), s.clone(), None, None),
            Data::Int(i) => scalar(Tag::core("int"), int_text(i, self.v11), None, None),
            Data::Float(f) => {
                let mut t = f.text.clone();
                if self.v11 && f.plain && !t.contains('.') && t.contains('e') {
                    t = t.replacen('e', ".0e", 1);
                }
                scalar(Tag::core("float"), t, None, None)
            }
            Data::Bool(b) => scalar(
                Tag::core("bool"),
                if *b { "true" } else { "false" }.into(),
                None,
                None,
            ),
            // represent_none: nothing is ever "represented" with aliases ignored.
            Data::Null => scalar(Tag::core("null"), "null".into(), None, None),
            Data::Date(s) | Data::Timestamp(s) => {
                scalar(Tag::core("timestamp"), s.clone(), None, None)
            }
            Data::Binary(b) => scalar(Tag::core("binary"), b64_encode_lines(b), Some('|'), None),
            Data::Anchored(a) => {
                let mut n = self.represent(&a.value)?;
                n.anchor = Some(a.anchor.clone());
                n
            }
            Data::Block(b) => {
                let (value, keeps_comment) = if b.literal {
                    (b.value.clone(), true)
                } else {
                    // represent_folded_scalarstring: re-insert the fold markers (the result
                    // is a plain str, which drops the `.comment` attribute).
                    let mut chars: Vec<char> = b.value.chars().collect();
                    let mut changed = false;
                    for &fp in b.fold_pos.iter().rev() {
                        if chars.get(fp) == Some(&' ')
                            && fp > 0
                            && !py_isspace(chars[fp - 1])
                            && fp < chars.len()
                        {
                            let next = *chars.get(fp + 1).ok_or_else(|| {
                                Error::Python("IndexError: string index out of range".into())
                            })?;
                            if !py_isspace(next) {
                                chars.insert(fp, '\u{7}');
                                changed = true;
                            }
                        }
                    }
                    (chars.into_iter().collect(), !changed)
                };
                let comment = if keeps_comment {
                    block_comment(b.comment.clone())
                } else {
                    None
                };
                scalar(
                    Tag::core("str"),
                    value,
                    Some(if b.literal { '|' } else { '>' }),
                    comment,
                )
            }
            Data::Tagged(t) => {
                let (value, comment) = match &t.value {
                    Data::Block(b) => (
                        b.value.clone(),
                        if matches!(t.style, Some('|') | Some('>')) {
                            block_comment(b.comment.clone())
                        } else {
                            None
                        },
                    ),
                    other => (other.str_value().unwrap_or("").to_owned(), None),
                };
                // represent_tagged_scalar: a `!!` tag becomes the string `'!! suffix'`
                let tag = if t.tag.handle.as_deref() == Some("!!") {
                    Tag::plain(format!("!! {}", t.tag.suffix))
                } else {
                    t.tag.clone()
                };
                scalar(tag, value, t.style, comment)
            }
            Data::Seq(s) => self.represent_seq(&s.borrow(), None)?,
            Data::Map(m) => self.represent_map(&m.borrow(), None)?,
        })
    }

    /// `represent_key`: a `CommentedKeySeq` / `CommentedKeyMap` defaults to flow style.
    fn represent_key(&self, k: &Data) -> Result<RNode, Error> {
        match k {
            Data::Seq(s) => self.represent_seq(&s.borrow(), Some(true)),
            Data::Map(m) => self.represent_map(&m.borrow(), Some(true)),
            other => self.represent(other),
        }
    }

    fn represent_seq(&self, s: &CSeq, default_flow: Option<bool>) -> Result<RNode, Error> {
        let tag = s.tag.clone().unwrap_or_else(|| Tag::core("seq"));
        let mut node_comment: Option<CList> = None;
        let mut item_comments: HashMap<usize, CList> = HashMap::new();
        if let Some(ca) = &s.ca {
            let ca = ca.borrow();
            node_comment = ca.comment.clone();
            if reset_all(&ca) {
                // the first entry of an index, as a lookup would find it
                for (i, l) in ca.items.iter().rev() {
                    item_comments.insert(*i, l.clone());
                }
                // a copy, as it is extended
                node_comment = ca.comment.as_ref().map(|c| slice(c, 0, None));
                if let Some(nc) = &node_comment {
                    nc.borrow_mut().push(Slot::Toks(ca.end.clone()));
                }
            }
        }
        let mut value = Vec::new();
        let mut best_style = true;
        for (idx, item) in s.items.iter().enumerate() {
            let mut ni = self.represent(item)?;
            let ic = item_comments.get(&idx).cloned();
            merge_comments(&mut ni, ic)?;
            if !(matches!(ni.kind, RKind::Scalar(_)) && ni.style.is_none()) {
                best_style = false;
            }
            value.push(ni);
        }
        let flow_style = match s.flow.or(default_flow) {
            Some(f) => Some(f),
            None if !s.items.is_empty() => Some(false),
            None => Some(best_style),
        };
        Ok(RNode {
            tag,
            kind: RKind::Seq(value),
            style: None,
            comment: node_comment,
            flow_style,
            anchor: None,
        })
    }

    /// The node comment and item comments of a mapping-like (`represent_mapping`,
    /// `represent_omap`, `represent_set`): `ca.comment` shared and extended by `ca.end`.
    fn map_comments(m: &CMap) -> (Option<CList>, ItemComments) {
        let mut node_comment: Option<CList> = None;
        let mut item_comments = ItemComments::default();
        if let Some(ca) = &m.ca {
            let ca = ca.borrow();
            node_comment = ca.comment.clone();
            if reset_all(&ca) {
                item_comments = ItemComments::new(&ca.items);
                if let Some(nc) = &node_comment {
                    nc.borrow_mut().push(Slot::Toks(ca.end.clone()));
                }
            }
        }
        (node_comment, item_comments)
    }

    fn represent_map(&self, m: &CMap, default_flow: Option<bool>) -> Result<RNode, Error> {
        match m.kind {
            MapKind::Omap => return self.represent_omap(m),
            MapKind::Set => return self.represent_set(m),
            MapKind::Map => {}
        }
        let tag = m.tag.clone().unwrap_or_else(|| Tag::core("map"));
        let (node_comment, item_comments) = Rep::map_comments(m);
        let mut value = Vec::new();
        let mut best_style = true;
        let mut count = 0;
        for (k, v) in m.own_items() {
            count += 1;
            let mut nk = self.represent_key(k)?;
            let mut nv = self.represent(v)?;
            if let Some(ic) = item_comments.get(k) {
                if !ic.borrow().is_empty() {
                    nk.comment = Some(slice(ic, 0, Some(2)));
                    match &nv.comment {
                        Some(nvc) => {
                            set(nvc, 0, get(ic, 2));
                            set(nvc, 1, get(ic, 3));
                        }
                        None => nv.comment = Some(slice(ic, 2, None)),
                    }
                }
            }
            if !(matches!(nk.kind, RKind::Scalar(_)) && nk.style.is_none()) {
                best_style = false;
            }
            if !(matches!(nv.kind, RKind::Scalar(_)) && nv.style.is_none()) {
                best_style = false;
            }
            value.push((nk, nv));
        }
        let merging = m.merge.is_some();
        let flow_style = match m.flow.or(default_flow) {
            Some(f) => Some(f),
            None if count != 0 || merging => Some(false),
            None => Some(best_style),
        };
        if let Some(mg) = &m.merge {
            let arg = match &mg.sequence {
                None => self.represent(&Data::Map(mg.maps[0].clone()))?,
                Some(s) => self.represent(&Data::Seq(s.clone()))?,
            };
            let key = scalar(Tag::core("merge"), "<<".into(), None, None);
            let pos = mg.pos.min(value.len());
            value.insert(pos, (key, arg));
        }
        Ok(RNode {
            tag,
            kind: RKind::Map(value),
            style: None,
            comment: node_comment,
            flow_style,
            anchor: None,
        })
    }

    /// `represent_omap`: a sequence of one-item mappings.
    fn represent_omap(&self, m: &CMap) -> Result<RNode, Error> {
        let (node_comment, item_comments) = Rep::map_comments(m);
        let mut value = Vec::new();
        for (k, v) in &m.items {
            let single = Data::Map(Rc::new(RefCell::new(CMap {
                items: vec![(k.clone(), v.clone())],
                plain: true,
                ..CMap::default()
            })));
            let mut ni = self.represent(&single)?;
            if let Some(ic) = item_comments.get(k) {
                if !ic.borrow().is_empty() {
                    if get(ic, 1).truthy() {
                        ni.comment = Some(clist(vec![Slot::None, get(ic, 1)]));
                    }
                    if let RKind::Map(pairs) = &mut ni.kind {
                        let (nk, nv) = &mut pairs[0];
                        nk.comment = Some(clist(vec![get(ic, 0), Slot::None]));
                        match &nv.comment {
                            Some(nvc) => {
                                set(nvc, 0, get(ic, 2));
                                set(nvc, 1, get(ic, 3));
                            }
                            None => nv.comment = Some(slice(ic, 2, None)),
                        }
                    }
                }
            }
            value.push(ni);
        }
        Ok(RNode {
            tag: Tag::core("omap"),
            kind: RKind::Seq(value),
            style: None,
            comment: node_comment,
            flow_style: Some(m.flow.unwrap_or(false)),
            anchor: None,
        })
    }

    /// `represent_set`: keys with `?` style, `None` values.
    fn represent_set(&self, m: &CMap) -> Result<RNode, Error> {
        let flow = m.flow.unwrap_or(false);
        let (node_comment, item_comments) = Rep::map_comments(m);
        let mut value = Vec::new();
        for (k, _) in &m.items {
            let mut nk = self.represent_key(k)?;
            let mut nv = self.represent(&Data::Null)?;
            if let Some(ic) = item_comments.get(k) {
                if !ic.borrow().is_empty() {
                    nk.comment = Some(slice(ic, 0, Some(2)));
                }
            }
            nk.style = Some('?');
            nv.style = Some(if flow { '-' } else { '?' });
            value.push((nk, nv));
        }
        Ok(RNode {
            tag: Tag::core("set"),
            kind: RKind::Map(value),
            style: None,
            comment: node_comment,
            flow_style: Some(flow),
            anchor: None,
        })
    }
}

fn slot_eq(a: &Slot, b: &Slot) -> bool {
    match (a, b) {
        (Slot::None, Slot::None) => true,
        (Slot::Tok(x), Slot::Tok(y)) => {
            Rc::ptr_eq(x, y) || {
                let (x, y) = (x.borrow(), y.borrow());
                x.value == y.value && x.line == y.line && x.column == y.column
            }
        }
        (Slot::Toks(x), Slot::Toks(y)) => {
            Rc::ptr_eq(x, y) || {
                let (x, y) = (x.borrow(), y.borrow());
                x.len() == y.len()
                    && x.iter()
                        .zip(y.iter())
                        .all(|(a, b)| slot_eq(&Slot::Tok(a.clone()), &Slot::Tok(b.clone())))
            }
        }
        _ => false,
    }
}

/// `RoundTripRepresenter.merge_comments`.
fn merge_comments(node: &mut RNode, comments: Option<CList>) -> Result<(), Error> {
    let Some(comments) = comments else {
        return Ok(());
    };
    if let Some(nc) = &node.comment {
        let n = comments.borrow().len();
        for idx in 0..n {
            if idx >= nc.borrow().len() {
                continue;
            }
            let ncv = get(nc, idx);
            if !ncv.is_none() {
                let val = get(&comments, idx);
                if !(val.is_none() || slot_eq(&val, &ncv)) {
                    return Err(Error::Python(
                        "AssertionError: conflicting comments in merge_comments".into(),
                    ));
                }
                set(&comments, idx, ncv);
            }
        }
    }
    node.comment = Some(comments);
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Serializer

fn serialize_node(node: &RNode, out: &mut Vec<EEv>, v11: bool) {
    match &node.kind {
        RKind::Scalar(v) => {
            let detected = resolve_v(v, true, v11);
            let default = resolve_v(v, false, v11);
            let t = node.tag.trval();
            let implicit = (
                t == detected.trval(),
                t == default.trval(),
                t.starts_with("tag:yaml.org,2002:"),
            );
            out.push(EEv {
                k: EK::Scalar,
                tag: node.tag.clone(),
                implicit,
                value: v.clone(),
                style: node.style,
                comment: node.comment.clone(),
                flow_style: None,
                nr_items: 0,
                anchor: node.anchor.clone(),
            });
        }
        RKind::Seq(items) => {
            let implicit = node.tag.trval() == "tag:yaml.org,2002:seq";
            let (seq_comment, end_comment) = collection_end_comment(node);
            out.push(EEv {
                k: EK::SequenceStart,
                tag: node.tag.clone(),
                implicit: (implicit, false, false),
                value: String::new(),
                style: None,
                comment: node.comment.clone(),
                flow_style: node.flow_style,
                nr_items: items.len(),
                anchor: node.anchor.clone(),
            });
            for i in items {
                serialize_node(i, out, v11);
            }
            out.push(EEv::end(
                EK::SequenceEnd,
                clist(vec![seq_comment, end_comment]),
            ));
        }
        RKind::Map(pairs) => {
            let implicit = node.tag.trval() == "tag:yaml.org,2002:map";
            let (map_comment, end_comment) = collection_end_comment(node);
            out.push(EEv {
                k: EK::MappingStart,
                tag: node.tag.clone(),
                implicit: (implicit, false, false),
                value: String::new(),
                style: None,
                comment: node.comment.clone(),
                flow_style: node.flow_style,
                nr_items: pairs.len(),
                anchor: node.anchor.clone(),
            });
            for (k, v) in pairs {
                serialize_node(k, out, v11);
                serialize_node(v, out, v11);
            }
            out.push(EEv::end(
                EK::MappingEnd,
                clist(vec![map_comment, end_comment]),
            ));
        }
    }
}

fn collection_end_comment(node: &RNode) -> (Slot, Slot) {
    let truthy = node
        .comment
        .as_ref()
        .is_some_and(|c| !c.borrow().is_empty());
    let mut first = Slot::None;
    let mut end = Slot::None;
    if let Some(c) = node.comment.as_ref().filter(|_| truthy) {
        if node.flow_style == Some(true) {
            first = get(c, 0);
        }
        if c.borrow().len() > 2 {
            end = get(c, 2);
        }
    }
    (first, end)
}

/// `representer.represent(data)` -> the serializer's events.
pub fn serialize(data: &Data, info: &DocInfo) -> Result<Vec<EEv>, Error> {
    let v11 = info.version_tuple() == (1, 1);
    let node = Rep { v11 }.represent(data)?;
    let mut out = vec![
        EEv::end(EK::StreamStart, clist(Vec::new())),
        EEv::end(EK::DocumentStart, clist(Vec::new())),
    ];
    for e in out.iter_mut() {
        e.comment = None;
    }
    serialize_node(&node, &mut out, v11);
    let mut tail = vec![
        EEv::end(EK::DocumentEnd, clist(Vec::new())),
        EEv::end(EK::StreamEnd, clist(Vec::new())),
    ];
    for e in tail.iter_mut() {
        e.comment = None;
    }
    out.extend(tail);
    Ok(out)
}
