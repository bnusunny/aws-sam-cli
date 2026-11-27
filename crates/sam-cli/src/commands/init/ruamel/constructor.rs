//! `Composer` + `RoundTripConstructor`: events -> nodes -> `CommentedMap` / `CommentedSeq`
//! data with ruamel's comment attachment (`ca`).
//!
//! Nodes are shared (`Rc`): an alias is the anchored node itself, as in Python, so the
//! constructor's in-place edits of a node (comments moved off it, `<<` removed) are seen
//! through every alias, and an aliased node is constructed once.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::comments::{clist, get, set, slice, some, toklist, CList, Slot};
use super::num::Big;
use super::parser::{EvK, Parser};
use super::{
    resolve_v, Anchored, BlockStr, CMap, CSeq, Ca, Data, Error, IntKind, Key, MapKind, Merge,
    PyInt, Tag, Tagged,
};

#[derive(Debug)]
pub enum NodeKind {
    Scalar(String),
    Seq(Vec<NodeRef>),
    Map(Vec<(NodeRef, NodeRef)>),
}

#[derive(Debug)]
pub struct Node {
    pub tag: Tag,
    pub kind: NodeKind,
    pub comment: Option<CList>,
    pub style: Option<char>,
    pub flow_style: Option<bool>,
    pub anchor: Option<String>,
}

pub type NodeRef = Rc<RefCell<Node>>;

// ---------------------------------------------------------------------------------------
// Composer

pub fn compose(p: &mut Parser) -> Result<Option<NodeRef>, Error> {
    p.get_event()?; // STREAM-START
    let mut doc = None;
    let mut deepest = 0;
    if !p.check_event(EvK::StreamEnd)? {
        p.get_event()?; // DOCUMENT-START
        let mut anchors = HashMap::new();
        doc = Some(compose_node(p, &mut anchors, 1, &mut deepest)?);
        p.get_event()?; // DOCUMENT-END
    }
    if !p.check_event(EvK::StreamEnd)? {
        return Err(Error::Composer(
            "expected a single document in the stream, but found another document".into(),
        ));
    }
    if deepest >= CONSTRUCT_DEPTH {
        return Err(recursion_error());
    }
    p.get_event()?;
    Ok(doc)
}

/// Python's recursion limit (1000 frames) as `sam init` reaches it, in node depth (the
/// root is 1), measured with Python sam 1.174.1 (cases init/w3bfix-deep-*): the composer
/// (2 frames a level) fails on reaching a node this deep, before the rest of the
/// document is read ...
const COMPOSE_DEPTH: usize = 485;
/// ... and the round-trip constructor (4 frames a level, after the whole document is
/// composed, so a later syntax error wins) on a document with a node this deep.
/// shortcut: one depth for every shape; Python's frame count at the deepest node differs
/// by a frame or two between them, so the exact level can be off by one for some shapes.
const CONSTRUCT_DEPTH: usize = 245;

fn recursion_error() -> Error {
    Error::Python("RecursionError: maximum recursion depth exceeded".into())
}

/// A collection being composed: its node, and a mapping's key waiting for its value.
struct Open {
    node: NodeRef,
    end_k: EvK,
    key: Option<NodeRef>,
}

/// `compose_node`, with an explicit stack instead of recursion (a deep document must
/// fail like Python's recursion limit, never overflow ours).
fn compose_node(
    p: &mut Parser,
    anchors: &mut HashMap<String, NodeRef>,
    depth: usize,
    deepest: &mut usize,
) -> Result<NodeRef, Error> {
    let mut stack: Vec<Open> = Vec::new();
    loop {
        // the next node: a finished collection, or a child of the innermost open one
        let top = stack.last().map(|o| (o.end_k, o.key.is_some()));
        let done = match top {
            Some((end_k, false)) if p.check_event(end_k)? => {
                let open = stack.pop().expect("open");
                close_collection(p, &open.node)?;
                open.node
            }
            _ => match start_node(p, anchors, depth + stack.len(), deepest)? {
                Ok(node) => node,
                Err(open) => {
                    stack.push(open);
                    continue;
                }
            },
        };
        let Some(parent) = stack.last_mut() else {
            return Ok(done);
        };
        let mut pn = parent.node.borrow_mut();
        match &mut pn.kind {
            NodeKind::Seq(v) => v.push(done),
            NodeKind::Map(v) => match parent.key.take() {
                Some(key) => v.push((key, done)),
                None => parent.key = Some(done),
            },
            NodeKind::Scalar(_) => unreachable!(),
        }
    }
}

/// One node's start event: an alias or a scalar is finished (`Ok`), a collection is
/// opened (`Err`) for [`compose_node`] to fill.
fn start_node(
    p: &mut Parser,
    anchors: &mut HashMap<String, NodeRef>,
    depth: usize,
    deepest: &mut usize,
) -> Result<Result<NodeRef, Open>, Error> {
    if depth >= COMPOSE_DEPTH {
        return Err(recursion_error());
    }
    *deepest = (*deepest).max(depth);
    let k = p
        .peek_event()?
        .map(|e| e.k)
        .ok_or_else(|| Error::Composer("unexpected end of events".into()))?;
    if k == EvK::Alias {
        let e = p.get_event()?;
        let alias = e.anchor.unwrap_or_default();
        return anchors
            .get(&alias)
            .cloned()
            .map(Ok)
            .ok_or_else(|| Error::Composer(format!("found undefined alias {alias:?}")));
    }
    // (a reused anchor is a ReusedAnchorWarning upstream; the new node replaces it)
    let v11 = p.scanner.processing_version() == (1, 1);
    match k {
        EvK::Scalar => {
            let e = p.get_event()?;
            let tag = match e.tag {
                Some(t) if t.trval() != "!" => t,
                _ => resolve_v(&e.value, e.implicit.0, v11),
            };
            let node = Rc::new(RefCell::new(Node {
                tag,
                kind: NodeKind::Scalar(e.value),
                comment: e.comment,
                style: e.style,
                flow_style: None,
                anchor: e.anchor.clone(),
            }));
            if let Some(a) = e.anchor {
                anchors.insert(a, node.clone());
            }
            Ok(Ok(node))
        }
        EvK::SequenceStart | EvK::MappingStart => {
            let seq = k == EvK::SequenceStart;
            let start = p.get_event()?;
            let tag = match start.tag {
                Some(t) if t.trval() != "!" => t,
                _ => Tag::core(if seq { "seq" } else { "map" }),
            };
            let node = Rc::new(RefCell::new(Node {
                tag,
                kind: if seq {
                    NodeKind::Seq(Vec::new())
                } else {
                    NodeKind::Map(Vec::new())
                },
                comment: start.comment,
                style: None,
                flow_style: start.flow_style,
                anchor: start.anchor.clone(),
            }));
            if let Some(a) = start.anchor {
                anchors.insert(a, node.clone());
            }
            let end_k = if seq {
                EvK::SequenceEnd
            } else {
                EvK::MappingEnd
            };
            Ok(Err(Open {
                node,
                end_k,
                key: None,
            }))
        }
        _ => Err(Error::Composer(format!("unexpected event {k:?}"))),
    }
}

/// The end event of a collection and its comments.
fn close_collection(p: &mut Parser, node: &NodeRef) -> Result<(), Error> {
    let end = p.get_event()?;
    let mut n = node.borrow_mut();
    if n.flow_style == Some(true) && end.comment.is_some() {
        n.comment = end.comment.clone();
    }
    // check_end_doc_comment
    if let Some(ec) = &end.comment {
        if get(ec, 1).truthy() {
            let nc = n
                .comment
                .get_or_insert_with(|| clist(vec![Slot::None, Slot::None]))
                .clone();
            nc.borrow_mut().push(get(ec, 1));
            set(ec, 1, Slot::None);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Constructor

/// `RoundTripConstructor` state: `constructed_objects` / `recursive_objects`, and the
/// document's YAML version (`resolver.processing_version`).
pub struct Constructor {
    done: HashMap<usize, Data>,
    busy: HashSet<usize>,
    v11: bool,
    v12: bool,
}

fn id(n: &NodeRef) -> usize {
    Rc::as_ptr(n) as usize
}

fn node_id_name(n: &Node) -> &'static str {
    match n.kind {
        NodeKind::Scalar(_) => "scalar",
        NodeKind::Seq(_) => "sequence",
        NodeKind::Map(_) => "mapping",
    }
}

fn ctor_err(problem: String) -> Error {
    Error::Constructor(problem)
}

fn py(m: impl Into<String>) -> Error {
    Error::Python(m.into())
}

pub fn construct(root: &NodeRef, version: (u32, u32)) -> Result<Data, Error> {
    let mut c = Constructor {
        done: HashMap::new(),
        busy: HashSet::new(),
        v11: version == (1, 1),
        v12: version == (1, 2),
    };
    c.object(root)
}

impl Constructor {
    /// `construct_object`: an aliased node is built once; a node met again while it is
    /// being built (a recursive alias) is `None`, as `recursive_objects` gives.
    fn object(&mut self, n: &NodeRef) -> Result<Data, Error> {
        let k = id(n);
        if let Some(d) = self.done.get(&k) {
            return Ok(d.clone());
        }
        if self.busy.contains(&k) {
            return Ok(Data::Null);
        }
        self.busy.insert(k);
        let d = self.dispatch(n)?;
        self.busy.remove(&k);
        self.done.insert(k, d.clone());
        Ok(d)
    }

    fn dispatch(&mut self, n: &NodeRef) -> Result<Data, Error> {
        let tag = n.borrow().tag.trval();
        match tag.as_str() {
            "tag:yaml.org,2002:null" => {
                scalar_value(&n.borrow())?;
                Ok(Data::Null)
            }
            "tag:yaml.org,2002:bool" => {
                let v = scalar_text(&n.borrow())?;
                let b = match v.to_lowercase().as_str() {
                    "yes" | "y" | "true" | "on" => true,
                    "no" | "n" | "false" | "off" => false,
                    other => return Err(py(format!("KeyError: '{other}'"))),
                };
                Ok(with_anchor(&n.borrow(), Data::Bool(b)))
            }
            "tag:yaml.org,2002:int" => self.construct_int(n),
            "tag:yaml.org,2002:float" => self.construct_float(n),
            "tag:yaml.org,2002:binary" => construct_binary(&n.borrow()),
            "tag:yaml.org,2002:timestamp" => construct_timestamp(&n.borrow()),
            "tag:yaml.org,2002:omap" => self.construct_omap(n),
            "tag:yaml.org,2002:pairs" => self.construct_pairs(n),
            "tag:yaml.org,2002:set" => self.construct_set(n),
            "tag:yaml.org,2002:str" => {
                if n.borrow().tag.handle.is_some() {
                    self.construct_unknown(n)
                } else {
                    construct_scalar(&n.borrow())
                }
            }
            "tag:yaml.org,2002:seq" => self.construct_yaml_seq(n),
            "tag:yaml.org,2002:map" => self.construct_yaml_map(n),
            _ => self.construct_unknown(n),
        }
    }

    /// `RoundTripConstructor.construct_yaml_int`.
    fn construct_int(&mut self, n: &NodeRef) -> Result<Data, Error> {
        let node = n.borrow();
        let su: Vec<char> = scalar_text(&node)?.chars().collect();
        let sx: Vec<char> = {
            let mut v = su.clone();
            while v.last() == Some(&'_') {
                v.pop();
            }
            v
        };
        let mut underscore: Option<(usize, bool, bool)> = sx
            .iter()
            .rposition(|c| *c == '_')
            .map(|i| (sx.len() - i - 1, false, false));
        let mut vs: Vec<char> = su.iter().copied().filter(|c| *c != '_').collect();
        let first = *vs
            .first()
            .ok_or_else(|| py("IndexError: string index out of range"))?;
        let mut neg = false;
        if first == '+' || first == '-' {
            neg = first == '-';
            vs.remove(0);
        }
        let s: String = vs.iter().collect();
        let at = |v: &[char], i: usize| -> Result<char, Error> {
            v.get(i)
                .copied()
                .ok_or_else(|| py("IndexError: string index out of range"))
        };
        let bad = |base: u32, digits: &str| {
            py(format!(
                "ValueError: invalid literal for int() with base {base}: '{digits}'"
            ))
        };
        let parse = |digits: &str, base: u32| -> Result<Big, Error> {
            // int() accepts its own sign and surrounding whitespace; the resolver never
            // passes those, an explicit `!!int` might.
            let t = digits.trim();
            let (n2, d) = match t.strip_prefix('-') {
                Some(d) => (true, d),
                None => (false, t.strip_prefix('+').unwrap_or(t)),
            };
            Big::parse(d, base, n2 != neg).ok_or_else(|| bad(base, digits))
        };
        let prefixed = |p: &str| s.starts_with(p);
        let kind_of = |p: &str| match p {
            "0b" => (2, IntKind::Bin),
            "0x" => (16, IntKind::Hex),
            _ => (8, IntKind::Oct),
        };
        for p in ["0b", "0x", "0o"] {
            if !prefixed(p) {
                continue;
            }
            let mut width = None;
            if !self.v11 && at(&vs, 2)? == '0' {
                width = Some(vs.len() - 2);
            }
            let (base, mut kind) = kind_of(p);
            if kind == IntKind::Hex {
                for ch in vs[2..].iter() {
                    if "ABCDEF".contains(*ch) {
                        kind = IntKind::HexCaps;
                        break;
                    }
                    if "abcdef".contains(*ch) {
                        break;
                    }
                }
            }
            if let Some(u) = underscore.as_mut() {
                u.1 = at(&su, 2)? == '_';
                u.2 = su.len() > 3 && su.last() == Some(&'_');
            }
            let digits: String = vs[2..].iter().collect();
            let value = parse(&digits, base)?;
            return Ok(with_anchor(
                &node,
                Data::Int(Rc::new(PyInt {
                    kind,
                    width,
                    underscore,
                    value,
                })),
            ));
        }
        if !self.v12 && vs.len() > 1 && vs[0] == '0' {
            let value = parse(&s, 8)?;
            return Ok(with_anchor(
                &node,
                Data::Int(Rc::new(PyInt {
                    kind: IntKind::Oct,
                    width: None,
                    underscore,
                    value,
                })),
            ));
        }
        if !self.v12 && s.contains(':') {
            let mut value = Big::from_u64(0);
            for part in s.split(':') {
                let d: u32 = part.parse().map_err(|_| bad(10, part))?;
                value = value.mul_add(60, 0);
                value = add_small(&value, d);
            }
            if neg {
                value = value.negate();
            }
            return Ok(Data::Int(Rc::new(PyInt {
                kind: IntKind::Plain,
                width: None,
                underscore: None,
                value,
            })));
        }
        let value = parse(&s, 10)?;
        let anchored = node.anchor.is_some();
        let (width, keep) = if !self.v11 && vs[0] == '0' {
            if let Some(u) = underscore.as_mut() {
                u.2 = su.len() > 1 && su.last() == Some(&'_');
            }
            (Some(vs.len()), true)
        } else if let Some(u) = underscore.as_mut() {
            u.2 = su.len() > 1 && su.last() == Some(&'_');
            (None, true)
        } else {
            (None, anchored)
        };
        let kind = if keep { IntKind::Dec } else { IntKind::Plain };
        Ok(with_anchor(
            &node,
            Data::Int(Rc::new(PyInt {
                kind,
                width,
                underscore,
                value,
            })),
        ))
    }

    /// `RoundTripConstructor.construct_yaml_float` + `represent_scalar_float`: the text
    /// ruamel writes back.
    fn construct_float(&mut self, n: &NodeRef) -> Result<Data, Error> {
        let node = n.borrow();
        let so = scalar_text(&node)?;
        let mut vs: String = so.replace('_', "").to_lowercase();
        let first = vs
            .chars()
            .next()
            .ok_or_else(|| py("IndexError: string index out of range"))?;
        let negative = first == '-';
        let mut m_sign = String::new();
        if first == '+' || first == '-' {
            m_sign = first.to_string();
            vs.remove(0);
        }
        let sign = if negative { -1.0 } else { 1.0 };
        let plain = |v: f64| -> Data {
            // a plain `float`: represent_float
            Data::float(represent_plain_float(v), v, true)
        };
        if vs == ".inf" {
            return Ok(plain(sign * f64::INFINITY));
        }
        if vs == ".nan" {
            return Ok(plain(f64::NAN));
        }
        if !self.v12 && vs.contains(':') {
            let mut value = 0.0;
            for part in vs.split(':') {
                let d: f64 = py_float(part)?;
                value = value * 60.0 + d;
            }
            return Ok(plain(sign * value));
        }
        let value = sign * py_float(&vs)?;
        let f = if vs.contains('e') {
            let (mantissa, exponent, exp) = match split_once_only(&so, 'e') {
                Some((m, e)) => (m, e, 'e'),
                None => match split_once_only(&so, 'E') {
                    Some((m, e)) => (m, e, 'E'),
                    None => {
                        return Err(py(
                            "ValueError: not enough values to unpack (expected 2, got 1)",
                        ))
                    }
                },
            };
            let mut width = mantissa.chars().count();
            let prec = find(&mantissa, '.');
            if !m_sign.is_empty() {
                width -= 1;
            }
            let e_sign = exponent
                .chars()
                .next()
                .map(|c| c == '+' || c == '-')
                .ok_or_else(|| py("IndexError: string index out of range"))?;
            ScalarFloat {
                value,
                width,
                prec,
                m_sign,
                m_lead0: leading_zeros(&mantissa),
                exp: Some(exp),
                e_width: exponent.chars().count(),
                e_sign,
            }
        } else {
            ScalarFloat {
                value,
                width: so.chars().count(),
                prec: find(&so, '.'),
                m_sign,
                m_lead0: leading_zeros(&so),
                exp: None,
                e_width: 0,
                e_sign: false,
            }
        };
        Ok(with_anchor(&node, Data::float(f.represent(), value, false)))
    }

    fn construct_unknown(&mut self, n: &NodeRef) -> Result<Data, Error> {
        let (tag, flow, is_map, is_seq) = {
            let node = n.borrow();
            (
                node.tag.clone(),
                node.flow_style,
                matches!(node.kind, NodeKind::Map(_)),
                matches!(node.kind, NodeKind::Seq(_)),
            )
        };
        if is_map {
            let m = Rc::new(RefCell::new(CMap {
                flow,
                tag: Some(tag),
                ..CMap::default()
            }));
            self.construct_mapping(n, &m)?;
            return Ok(Data::Map(m));
        }
        if is_seq {
            // BaseConstructor.construct_sequence: the children's comments are not moved
            // to the sequence (and are lost with them).
            let children: Vec<NodeRef> = match &n.borrow().kind {
                NodeKind::Seq(c) => c.clone(),
                _ => unreachable!(),
            };
            let mut items = Vec::new();
            for c in &children {
                items.push(self.object(c)?);
            }
            return Ok(Data::Seq(Rc::new(RefCell::new(CSeq {
                items,
                ca: None,
                flow,
                tag: Some(tag),
            }))));
        }
        let node = n.borrow();
        let value = construct_scalar_plain(&node)?;
        let t = Data::Tagged(Rc::new(Tagged {
            tag,
            value,
            style: node.style,
        }));
        Ok(with_anchor(&node, t))
    }

    fn construct_yaml_seq(&mut self, n: &NodeRef) -> Result<Data, Error> {
        let s = Rc::new(RefCell::new(CSeq::default()));
        let (comment, children, flow) = {
            let node = n.borrow();
            let children = match &node.kind {
                NodeKind::Seq(c) => c.clone(),
                _ => {
                    return Err(ctor_err(format!(
                        "expected a sequence node, but found {}",
                        node_id_name(&node)
                    )))
                }
            };
            (node.comment.clone(), children, node.flow_style)
        };
        // construct_rt_sequence
        if some(&comment) {
            let c = comment.expect("comment");
            let ca = s.borrow_mut().ca_mut_ptr();
            ca.borrow_mut().comment = Some(slice(&c, 0, Some(2)));
            if c.borrow().len() > 2 {
                end_comment_extend(&ca, get(&c, 2));
            }
        }
        for (idx, child) in children.iter().enumerate() {
            let cc = child.borrow().comment.clone();
            if some(&cc) {
                let c = cc.expect("comment");
                let ca = s.borrow_mut().ca_mut_ptr();
                key_comment_extend(&mut ca.borrow_mut().items, idx, &c)?;
                child.borrow_mut().comment = None;
            }
            let d = self.object(child)?;
            s.borrow_mut().items.push(d);
        }
        if !s.borrow().items.is_empty() {
            s.borrow_mut().flow = flow;
        }
        Ok(Data::Seq(s))
    }

    fn construct_yaml_map(&mut self, n: &NodeRef) -> Result<Data, Error> {
        let m = Rc::new(RefCell::new(CMap::default()));
        self.construct_mapping(n, &m)?;
        if !m.borrow().items.is_empty() {
            m.borrow_mut().flow = n.borrow().flow_style;
        }
        Ok(Data::Map(m))
    }

    /// `flatten_mapping` (RT): removes the `<<` item from the node and returns what it
    /// merges.
    fn flatten_mapping(&mut self, n: &NodeRef) -> Result<Option<Merge>, Error> {
        let mut merge: Option<Merge> = None;
        let mut index = 0;
        loop {
            let pair = match &n.borrow().kind {
                NodeKind::Map(v) => v.get(index).cloned(),
                _ => None,
            };
            let Some((key_node, value_node)) = pair else {
                break;
            };
            let kt = key_node.borrow().tag.trval();
            if kt == "tag:yaml.org,2002:merge" {
                if merge.as_ref().is_some_and(|m| !m.maps.is_empty()) {
                    return Err(Error::Python(
                        "DuplicateKeyError: while constructing a mapping: found duplicate merge key \"<<\"".into(),
                    ));
                }
                if let NodeKind::Map(v) = &mut n.borrow_mut().kind {
                    v.remove(index);
                }
                let m = merge.get_or_insert(Merge {
                    maps: Vec::new(),
                    sequence: None,
                    pos: 0,
                });
                m.pos = index;
                let vkind = match &value_node.borrow().kind {
                    NodeKind::Map(_) => 0,
                    NodeKind::Seq(_) => 1,
                    NodeKind::Scalar(_) => 2,
                };
                match vkind {
                    0 => match self.object(&value_node)? {
                        Data::Map(mm) => m.maps.push(mm),
                        _ => return Err(py("AttributeError: merged value is not a mapping")),
                    },
                    1 => {
                        let seq = self.object(&value_node)?;
                        let subs: Vec<NodeRef> = match &value_node.borrow().kind {
                            NodeKind::Seq(c) => c.clone(),
                            _ => unreachable!(),
                        };
                        let m = merge.as_mut().expect("merge");
                        if let Data::Seq(s) = &seq {
                            m.sequence = Some(s.clone());
                        }
                        for sub in &subs {
                            if !matches!(sub.borrow().kind, NodeKind::Map(_)) {
                                return Err(ctor_err(format!(
                                    "while constructing a mapping: expected a mapping for merging, but found {}",
                                    node_id_name(&sub.borrow())
                                )));
                            }
                            match self.object(sub)? {
                                Data::Map(mm) => m.maps.push(mm),
                                _ => {
                                    return Err(py("AttributeError: merged value is not a mapping"))
                                }
                            }
                        }
                    }
                    _ => {
                        return Err(ctor_err(format!(
                            "while constructing a mapping: expected a mapping or list of mappings for merging, but found {}",
                            node_id_name(&value_node.borrow())
                        )))
                    }
                }
            } else {
                if kt == "tag:yaml.org,2002:value" {
                    key_node.borrow_mut().tag = Tag::core("str");
                }
                index += 1;
            }
        }
        Ok(merge.filter(|m| !m.maps.is_empty()))
    }

    /// `RoundTripConstructor.construct_mapping`.
    fn construct_mapping(&mut self, n: &NodeRef, m: &Rc<RefCell<CMap>>) -> Result<(), Error> {
        if !matches!(n.borrow().kind, NodeKind::Map(_)) {
            return Err(ctor_err(format!(
                "expected a mapping node, but found {}",
                node_id_name(&n.borrow())
            )));
        }
        let merge = self.flatten_mapping(n)?;
        let comment = n.borrow().comment.clone();
        if some(&comment) {
            let c = comment.expect("comment");
            let ca = m.borrow_mut().ca_mut_ptr();
            ca.borrow_mut().comment = Some(slice(&c, 0, Some(2)));
            if c.borrow().len() > 2 {
                end_comment_extend(&ca, get(&c, 2));
            }
        }
        let pairs: Vec<(NodeRef, NodeRef)> = match &n.borrow().kind {
            NodeKind::Map(v) => v.clone(),
            _ => unreachable!(),
        };
        let mut last: Option<(Key, bool)> = None; // (key, value is None)
        let mut keys = KeyIndex::default();
        for (key_node, value_node) in &pairs {
            let key = self.object(key_node)?;
            let key = match key {
                // CommentedKeySeq / CommentedKeyMap: the items, no comments, the node's
                // flow style
                Data::Seq(s) => Data::Seq(Rc::new(RefCell::new(CSeq {
                    items: s.borrow().items.clone(),
                    ca: None,
                    flow: key_node.borrow().flow_style,
                    tag: None,
                }))),
                Data::Map(mm) => Data::Map(Rc::new(RefCell::new(CMap {
                    items: mm.borrow().items.clone(),
                    flow: key_node.borrow().flow_style,
                    plain: true,
                    ..CMap::default()
                }))),
                k => k,
            };
            let value = self.object(value_node)?;
            let dup = keys.seen(&key, key_eq);
            if dup {
                return Err(Error::Python(format!(
                    "DuplicateKeyError: while constructing a mapping: found duplicate key {:?}",
                    key.str_value().unwrap_or("")
                )));
            }
            let ca = || m.borrow_mut().ca_mut_ptr();
            let kc = key_node.borrow().comment.clone();
            if let Some(kc) = kc {
                let has4 = kc.borrow().len() > 4 && get(&kc, 4).truthy();
                if has4 {
                    let popped = kc.borrow_mut().remove(4);
                    match &last {
                        Some((lk, true)) => {
                            set(&kc, 0, popped);
                            let ca = ca();
                            value_comment_extend(&mut ca.borrow_mut().items, lk.clone(), &kc)?;
                        }
                        _ => {
                            set(&kc, 2, popped);
                            let ca = ca();
                            key_comment_extend(&mut ca.borrow_mut().items, key.clone(), &kc)?;
                        }
                    }
                    key_node.borrow_mut().comment = None;
                }
            }
            let kc = key_node.borrow().comment.clone();
            if some(&kc) {
                let kc = kc.expect("comment");
                let ca = ca();
                key_comment_extend(&mut ca.borrow_mut().items, key.clone(), &kc)?;
            }
            let vc = value_node.borrow().comment.clone();
            if some(&vc) {
                let vc = vc.expect("comment");
                let ca = ca();
                value_comment_extend(&mut ca.borrow_mut().items, key.clone(), &vc)?;
            }
            let is_none = matches!(value, Data::Null);
            m.borrow_mut().items.push((key.clone(), value));
            last = Some((key, is_none));
        }
        // add_yaml_merge: the merged maps' items not already present, after the own keys
        if let Some(mg) = merge {
            for mm in &mg.maps {
                let items = mm.borrow().items.clone();
                let mut b = m.borrow_mut();
                for (k, v) in items {
                    if !b.items.iter().any(|(x, _)| *x == k) {
                        b.items.push((k.clone(), v));
                        b.merged.push(k);
                    }
                }
            }
            m.borrow_mut().merge = Some(mg);
        }
        Ok(())
    }

    /// `construct_yaml_omap` (RT).
    fn construct_omap(&mut self, n: &NodeRef) -> Result<Data, Error> {
        let m = Rc::new(RefCell::new(CMap {
            kind: MapKind::Omap,
            flow: n.borrow().flow_style,
            ..CMap::default()
        }));
        let comment = n.borrow().comment.clone();
        if some(&comment) {
            let c = comment.expect("comment");
            let ca = m.borrow_mut().ca_mut_ptr();
            ca.borrow_mut().comment = Some(slice(&c, 0, Some(2)));
            if c.borrow().len() > 2 {
                end_comment_extend(&ca, get(&c, 2));
            }
        }
        let subs: Vec<NodeRef> = match &n.borrow().kind {
            NodeKind::Seq(c) => c.clone(),
            other => {
                return Err(ctor_err(format!(
                    "while constructing an ordered map: expected a sequence, but found {}",
                    match other {
                        NodeKind::Map(_) => "mapping",
                        _ => "scalar",
                    }
                )))
            }
        };
        let mut keys = KeyIndex::default();
        for sub in &subs {
            let pair = match &sub.borrow().kind {
                NodeKind::Map(v) if v.len() == 1 => v[0].clone(),
                NodeKind::Map(v) => {
                    return Err(ctor_err(format!(
                        "while constructing an ordered map: expected a single mapping item, but found {} items",
                        v.len()
                    )))
                }
                _ => {
                    return Err(ctor_err(format!(
                        "while constructing an ordered map: expected a mapping of length 1, but found {}",
                        node_id_name(&sub.borrow())
                    )))
                }
            };
            let (key_node, value_node) = pair;
            let key = self.object(&key_node)?;
            let dup = keys.seen(&key, |a, b| a == b);
            if dup {
                return Err(py("AssertionError: "));
            }
            let value = self.object(&value_node)?;
            let ca = m.borrow_mut().ca_mut_ptr();
            for c in [
                key_node.borrow().comment.clone(),
                sub.borrow().comment.clone(),
            ] {
                if some(&c) {
                    key_comment_extend(&mut ca.borrow_mut().items, key.clone(), &c.expect("c"))?;
                }
            }
            let vc = value_node.borrow().comment.clone();
            if some(&vc) {
                value_comment_extend(&mut ca.borrow_mut().items, key.clone(), &vc.expect("c"))?;
            }
            m.borrow_mut().items.push((key, value));
        }
        Ok(Data::Map(m))
    }

    /// `SafeConstructor.construct_yaml_pairs`: a list of 2-tuples.
    fn construct_pairs(&mut self, n: &NodeRef) -> Result<Data, Error> {
        let subs: Vec<NodeRef> = match &n.borrow().kind {
            NodeKind::Seq(c) => c.clone(),
            _ => {
                return Err(ctor_err(format!(
                    "while constructing pairs: expected a sequence, but found {}",
                    node_id_name(&n.borrow())
                )))
            }
        };
        let mut items = Vec::new();
        for sub in &subs {
            let pair = match &sub.borrow().kind {
                NodeKind::Map(v) if v.len() == 1 => v[0].clone(),
                NodeKind::Map(v) => {
                    return Err(ctor_err(format!(
                    "while constructing pairs: expected a single mapping item, but found {} items",
                    v.len()
                )))
                }
                _ => {
                    return Err(ctor_err(format!(
                        "while constructing pairs: expected a mapping of length 1, but found {}",
                        node_id_name(&sub.borrow())
                    )))
                }
            };
            let k = self.object(&pair.0)?;
            let v = self.object(&pair.1)?;
            items.push(Data::Seq(Rc::new(RefCell::new(CSeq {
                items: vec![k, v],
                ..CSeq::default()
            }))));
        }
        Ok(Data::Seq(Rc::new(RefCell::new(CSeq {
            items,
            ..CSeq::default()
        }))))
    }

    /// `construct_yaml_set` / `construct_setting`.
    fn construct_set(&mut self, n: &NodeRef) -> Result<Data, Error> {
        let flow = n.borrow().flow_style;
        let m = Rc::new(RefCell::new(CMap {
            kind: MapKind::Set,
            flow,
            ..CMap::default()
        }));
        if !matches!(n.borrow().kind, NodeKind::Map(_)) {
            return Err(ctor_err(format!(
                "expected a mapping node, but found {}",
                node_id_name(&n.borrow())
            )));
        }
        let comment = n.borrow().comment.clone();
        if some(&comment) {
            let c = comment.expect("comment");
            let ca = m.borrow_mut().ca_mut_ptr();
            ca.borrow_mut().comment = Some(slice(&c, 0, Some(2)));
            if c.borrow().len() > 2 {
                end_comment_extend(&ca, get(&c, 2));
            }
        }
        let pairs: Vec<(NodeRef, NodeRef)> = match &n.borrow().kind {
            NodeKind::Map(v) => v.clone(),
            _ => unreachable!(),
        };
        let mut keys = KeyIndex::default();
        for (key_node, value_node) in &pairs {
            let key = self.object(key_node)?;
            self.object(value_node)?;
            let dup = keys.seen(&key, |a, b| a == b);
            if dup {
                return Err(py(
                    "DuplicateKeyError: while constructing a set: found duplicate key",
                ));
            }
            let ca = m.borrow_mut().ca_mut_ptr();
            let kc = key_node.borrow().comment.clone();
            if some(&kc) {
                key_comment_extend(&mut ca.borrow_mut().items, key.clone(), &kc.expect("c"))?;
            }
            let vc = value_node.borrow().comment.clone();
            if some(&vc) {
                value_comment_extend(&mut ca.borrow_mut().items, key.clone(), &vc.expect("c"))?;
            }
            m.borrow_mut().items.push((key, Data::Null));
        }
        Ok(Data::Map(m))
    }
}

fn add_small(b: &Big, d: u32) -> Big {
    b.mul_add(1, d)
}

/// Python `str.split(sep)` into exactly two parts.
fn split_once_only(s: &str, sep: char) -> Option<(String, String)> {
    let parts: Vec<&str> = s.split(sep).collect();
    (parts.len() == 2).then(|| (parts[0].to_owned(), parts[1].to_owned()))
}

/// `str.find(ch)` in characters (`-1` as `None`).
fn find(s: &str, ch: char) -> i64 {
    s.chars().position(|c| c == ch).map_or(-1, |p| p as i64)
}

fn leading_zeros(v: &str) -> usize {
    let mut lead0 = 0;
    for c in v.chars() {
        if c == '0' {
            lead0 += 1;
        } else if c != '.' {
            break;
        }
    }
    lead0
}

/// Python `float(s)` for the forms the resolver (or an explicit tag) passes.
fn py_float(s: &str) -> Result<f64, Error> {
    let t = s.trim();
    let ok = !t.is_empty()
        && t.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))
        && t.chars().any(|c| c.is_ascii_digit());
    let v = if ok { t.parse::<f64>().ok() } else { None };
    match v {
        Some(v) => Ok(v),
        None => match t.to_ascii_lowercase().as_str() {
            "inf" | "+inf" | "infinity" | "+infinity" => Ok(f64::INFINITY),
            "-inf" | "-infinity" => Ok(f64::NEG_INFINITY),
            "nan" | "+nan" | "-nan" => Ok(f64::NAN),
            _ => Err(py(format!(
                "ValueError: could not convert string to float: '{s}'"
            ))),
        },
    }
}

/// `repr(float)` lowered, as `represent_float` writes a plain float.
fn represent_plain_float(v: f64) -> String {
    if v.is_nan() {
        ".nan".into()
    } else if v == f64::INFINITY {
        ".inf".into()
    } else if v == f64::NEG_INFINITY {
        "-.inf".into()
    } else {
        super::represent::py_float_repr(v).to_lowercase()
    }
}

/// The `ScalarFloat` attributes `construct_yaml_float` records.
struct ScalarFloat {
    value: f64,
    width: usize,
    prec: i64,
    m_sign: String,
    m_lead0: usize,
    exp: Option<char>,
    e_width: usize,
    e_sign: bool,
}

/// `f'{e:{esgn}0{w}d}'`.
fn fmt_exp(e: i64, plus: bool, w: usize) -> String {
    let sign = if e < 0 {
        "-"
    } else if plus {
        "+"
    } else {
        ""
    };
    let d = e.unsigned_abs().to_string();
    let pad = w.saturating_sub(sign.len() + d.len());
    format!("{sign}{}{d}", "0".repeat(pad))
}

impl ScalarFloat {
    /// `RoundTripRepresenter.represent_scalar_float`.
    fn represent(&self) -> String {
        let data = self.value;
        if data.is_nan() {
            return ".nan".into();
        }
        if data == f64::INFINITY {
            return ".inf".into();
        }
        if data == f64::NEG_INFINITY {
            return "-.inf".into();
        }
        let width = self.width;
        let prec = self.prec;
        let ms = self.m_sign.as_str();
        let Some(exp) = self.exp else {
            if prec > 0 && prec as usize == width - 1 {
                return format!("{ms}{}.", int_part(data));
            }
            let mut value = if prec < 0 {
                let w = width.saturating_sub(ms.len());
                format!("{ms}{:0>w$}", int_part(data))
            } else {
                let w = width.saturating_sub(ms.len());
                let p = width.saturating_sub(prec as usize + 1);
                let mut v = format!("{ms}{:0w$.p$}", data.abs());
                if prec == 0 || (prec == 1 && !ms.is_empty()) {
                    v = v.replacen("0.", ".", usize::MAX);
                }
                v
            };
            while value.chars().count() < width {
                value.push('0');
            }
            return value;
        };
        // exponent
        let p = width + usize::from(!ms.is_empty());
        let formatted = py_format_e(data, p);
        let formatted = format!("{formatted:>width$}");
        let (m, es) = formatted.split_once('e').expect("exponent");
        let mut w = if prec > 0 { width } else { width + 1 };
        if data < 0.0 {
            w += 1;
        }
        let m: String = m.chars().take(w).collect();
        let mut e: i64 = es.parse().expect("exponent digits");
        let (m1, m2) = m.split_once('.').unwrap_or((&m, ""));
        let (mut m1, mut m2) = (m1.to_owned(), m2.to_owned());
        let lim = width.saturating_sub(usize::from(prec >= 0));
        while m1.chars().count() + m2.chars().count() < lim {
            m2.push('0');
        }
        if !ms.is_empty() && data > 0.0 {
            m1 = format!("+{m1}");
        }
        let es_plus = self.e_sign;
        let ew = self.e_width;
        if prec < 0 {
            if m2 != "0" {
                e -= m2.chars().count() as i64;
            } else {
                m2.clear();
            }
            while m1.chars().count() + m2.chars().count() - usize::from(!ms.is_empty()) < width {
                m2.push('0');
                e -= 1;
            }
            format!("{m1}{m2}{exp}{}", fmt_exp(e, es_plus, ew))
        } else if prec == 0 {
            e -= m2.chars().count() as i64;
            format!("{m1}{m2}.{exp}{}", fmt_exp(e, es_plus, ew))
        } else {
            if self.m_lead0 > 0 {
                m2 = format!("{}{m1}{m2}", "0".repeat(self.m_lead0 - 1));
                m1 = "0".into();
                let keep = m2.chars().count().saturating_sub(self.m_lead0);
                m2 = m2.chars().take(keep).collect();
                e += self.m_lead0 as i64;
            }
            while (m1.chars().count() as i64) < prec {
                let c = m2.chars().next().unwrap_or('0');
                m1.push(c);
                m2 = m2.chars().skip(1).collect();
                e -= 1;
            }
            format!("{m1}.{m2}{exp}{}", fmt_exp(e, es_plus, ew))
        }
    }
}

/// `abs(int(data))` (truncation) as digits.
fn int_part(v: f64) -> String {
    let t = v.abs().trunc();
    if t < 1e16 {
        format!("{}", t as u64)
    } else {
        format!("{t:.0}")
    }
}

/// Python `format(v, '.{p}e')`: mantissa with `p` decimals, `e`, signed two-digit
/// exponent.
fn py_format_e(v: f64, p: usize) -> String {
    let s = format!("{v:.p$e}");
    let (m, e) = s.split_once('e').expect("exponent");
    let e: i64 = e.parse().expect("exponent");
    format!("{m}e{}", fmt_exp(e, true, 3))
}

fn with_anchor(node: &Node, d: Data) -> Data {
    match &node.anchor {
        Some(a) => Data::Anchored(Rc::new(Anchored {
            anchor: a.clone(),
            value: d,
        })),
        None => d,
    }
}

fn scalar_value(node: &Node) -> Result<String, Error> {
    match &node.kind {
        NodeKind::Scalar(v) => Ok(v.clone()),
        _ => Err(ctor_err(format!(
            "expected a scalar node, but found {}",
            node_id_name(node)
        ))),
    }
}

/// The `str` value `construct_scalar` gives (any scalar string type).
fn scalar_text(node: &Node) -> Result<String, Error> {
    let v = scalar_value(node)?;
    Ok(if node.style == Some('>') {
        v.replace('\u{7}', "")
    } else {
        v
    })
}

/// `RoundTripConstructor.construct_scalar`.
fn construct_scalar(node: &Node) -> Result<Data, Error> {
    let d = construct_scalar_plain(node)?;
    Ok(with_anchor(node, d))
}

/// [`construct_scalar`] without the anchor (a `TaggedScalar`'s value).
fn construct_scalar_plain(node: &Node) -> Result<Data, Error> {
    let v = scalar_value(node)?;
    let comment = || {
        node.comment
            .as_ref()
            .filter(|c| get(c, 1).truthy())
            .and_then(|c| get(c, 1).toks())
            .and_then(|l| l.borrow().first().cloned())
    };
    match node.style {
        Some('|') => Ok(Data::Block(Rc::new(BlockStr {
            literal: true,
            value: v,
            fold_pos: Vec::new(),
            comment: comment(),
        }))),
        Some('>') => {
            let mut fold_pos = Vec::new();
            for (n, (i, _)) in v
                .chars()
                .enumerate()
                .filter(|(_, c)| *c == '\u{7}')
                .enumerate()
            {
                fold_pos.push(i - n);
            }
            Ok(Data::Block(Rc::new(BlockStr {
                literal: false,
                value: v.replace('\u{7}', ""),
                fold_pos,
                comment: comment(),
            })))
        }
        _ => Ok(Data::Str(v)),
    }
}

/// `SafeConstructor.construct_yaml_binary`: `base64.decodebytes`.
fn construct_binary(node: &Node) -> Result<Data, Error> {
    let v = scalar_text(node)?;
    if !v.is_ascii() {
        return Err(ctor_err("failed to convert base64 data into ascii".into()));
    }
    match b64_decode(&v) {
        Some(b) => Ok(Data::Binary(Rc::new(b))),
        None => Err(ctor_err(
            "failed to decode base64 data: Incorrect padding".into(),
        )),
    }
}

/// `binascii.a2b_base64` (non-strict): characters outside the alphabet are skipped,
/// decoding stops at a complete pad.
pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut n = 0;
    let mut pads = 0;
    for &c in s.as_bytes() {
        if c == b'=' {
            if n >= 2 {
                pads += 1;
                if n + pads == 4 {
                    // a complete pad: the 1 or 2 bytes of the last group
                    if n == 2 {
                        out.push((acc >> 4) as u8);
                    } else {
                        out.extend_from_slice(&[(acc >> 10) as u8, (acc >> 2) as u8]);
                    }
                    return Some(out);
                }
            }
            continue;
        }
        let Some(v) = val(c) else { continue };
        if pads > 0 {
            pads = 0;
        }
        acc = (acc << 6) | v;
        n += 1;
        if n == 4 {
            out.extend_from_slice(&[(acc >> 16) as u8, (acc >> 8) as u8, acc as u8]);
            acc = 0;
            n = 0;
        }
    }
    if n == 0 {
        Some(out)
    } else {
        None
    }
}

/// `RoundTripConstructor.construct_yaml_timestamp` and how ruamel writes it back
/// (`represent_date` / SafeRepresenter `represent_datetime` / RT `represent_datetime`).
fn construct_timestamp(node: &Node) -> Result<Data, Error> {
    use std::sync::LazyLock;
    static TS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"^(?P<year>[0-9][0-9][0-9][0-9])-(?P<month>[0-9][0-9]?)-(?P<day>[0-9][0-9]?)(?:((?P<t>[Tt])|[ \t]+)(?P<hour>[0-9][0-9]?):(?P<minute>[0-9][0-9]):(?P<second>[0-9][0-9])(?:\.(?P<fraction>[0-9]*))?(?:[ \t]*(?P<tz>Z|(?P<tz_sign>[-+])(?P<tz_hour>[0-9][0-9]?)(?::(?P<tz_minute>[0-9][0-9]))?))?)?\n?$",
        )
        .expect("timestamp regex")
    });
    let v = scalar_value(node)?;
    let c = TS
        .captures(&v)
        .ok_or_else(|| ctor_err(format!("failed to construct timestamp from \"{v}\"")))?;
    let g = |n: &str| c.name(n).map(|m| m.as_str());
    let num = |s: &str| s.parse::<u32>().unwrap_or(0);
    let (y, mo, d) = (
        num(g("year").unwrap()),
        num(g("month").unwrap()),
        num(g("day").unwrap()),
    );
    let value_err = |m: &str| py(format!("ValueError: {m}"));
    let date = chrono::NaiveDate::from_ymd_opt(y as i32, mo, d)
        .filter(|_| y >= 1)
        .ok_or_else(|| {
            value_err(if !(1..=12).contains(&mo) {
                "month must be in 1..12"
            } else {
                "day is out of range for month"
            })
        })?;
    let Some(hour) = g("hour") else {
        return Ok(Data::Date(date.format("%Y-%m-%d").to_string()));
    };
    let (h, mi, s) = (
        num(hour),
        num(g("minute").unwrap()),
        num(g("second").unwrap()),
    );
    let mut frac = 0u32;
    let mut delta = false;
    if let Some(f) = g("fraction").filter(|f| !f.is_empty()) {
        let mut fs: String = f.chars().take(6).collect();
        while fs.len() < 6 {
            fs.push('0');
        }
        let mut fr: u32 = fs.parse().unwrap_or(0);
        if f.len() > 6 && f.as_bytes()[6] > b'4' {
            fr += 1;
        }
        if fr > 999_999 {
            delta = true;
        } else {
            frac = fr;
        }
    }
    let time = chrono::NaiveTime::from_hms_micro_opt(h, mi, s, frac).ok_or_else(|| {
        value_err(if h > 23 {
            "hour must be in 0..23"
        } else if mi > 59 {
            "minute must be in 0..59"
        } else {
            "second must be in 0..59"
        })
    })?;
    let mut dt = chrono::NaiveDateTime::new(date, time);
    if delta {
        dt += chrono::Duration::seconds(1);
    }
    // tzinfo: timezone(td, name=tz) for a sign, timezone(0, 'Z') for Z
    let tz = g("tz");
    let offset: Option<i64> = match (g("tz_sign"), tz) {
        (Some(sign), _) => {
            let th = num(g("tz_hour").unwrap()) as i64;
            let tm = g("tz_minute").map_or(0, |m| num(m) as i64);
            let off = (th * 60 + tm) * if sign == "-" { -1 } else { 1 };
            if off.abs() >= 24 * 60 {
                return Err(value_err(
                    "offset must be a timedelta strictly between -timedelta(hours=24) and timedelta(hours=24).",
                ));
            }
            Some(off)
        }
        (None, Some("Z")) => Some(0),
        _ => None,
    };
    let t_flag = g("t").is_some();
    let ts_like = t_flag || g("tz_sign").is_some();
    let sep = if ts_like && t_flag { 'T' } else { ' ' };
    let mut value = dt.format("%Y-%m-%d").to_string();
    value.push(sep);
    value.push_str(&dt.format("%H:%M:%S").to_string());
    if dt.and_utc().timestamp_subsec_micros() != 0 {
        value.push_str(&format!(".{:06}", dt.and_utc().timestamp_subsec_micros()));
    }
    if let Some(off) = offset {
        let sign = if off < 0 { '-' } else { '+' };
        value.push_str(&format!(
            "{sign}{:02}:{:02}",
            off.abs() / 60,
            off.abs() % 60
        ));
        // TimeStamp: `value[:-6] + str(tzinfo)` (the name as written)
        if ts_like {
            if let Some(name) = tz {
                value.truncate(value.len() - 6);
                value.push_str(name);
            }
        }
    }
    Ok(Data::Timestamp(value))
}

/// `ca.end` handling of `yaml_end_comment_extend(comment, clear=True)`.
fn end_comment_extend<K>(ca: &Rc<RefCell<Ca<K>>>, c: Slot) {
    match c {
        Slot::None => {}
        Slot::Toks(l) => {
            let v = l.borrow().clone();
            ca.borrow_mut().end = toklist(v);
        }
        Slot::Tok(t) => {
            ca.borrow_mut().end = toklist(vec![t]);
        }
    }
}

/// `r[i].extend(comment[0])`: a list extends; a token or `None` is not iterable.
fn extend_slot(r: &CList, i: usize, add: Slot) -> Result<(), Error> {
    match (get(r, i), add) {
        (Slot::Toks(l), Slot::Toks(a)) => {
            let v: Vec<_> = a.borrow().clone();
            l.borrow_mut().extend(v);
            Ok(())
        }
        (Slot::Toks(_), Slot::Tok(_)) => {
            Err(py("TypeError: 'CommentToken' object is not iterable"))
        }
        (Slot::Toks(_), Slot::None) => Err(py("TypeError: 'NoneType' object is not iterable")),
        _ => Err(py(
            "AttributeError: 'CommentToken' object has no attribute 'extend'",
        )),
    }
}

/// `yaml_key_comment_extend(key, comment)`: slots 0/1 of `ca.items[key]`.
fn key_comment_extend<K: PartialEq + Clone>(
    items: &mut Vec<(K, CList)>,
    key: K,
    comment: &CList,
) -> Result<(), Error> {
    let r = item_entry(items, key);
    if get(&r, 1).is_none() {
        set(&r, 1, get(comment, 1));
    } else {
        extend_slot(&r, 1, get(comment, 0))?;
    }
    set(&r, 0, get(comment, 0));
    Ok(())
}

/// `yaml_value_comment_extend(key, comment)`: slots 2/3 of `ca.items[key]`.
fn value_comment_extend<K: PartialEq + Clone>(
    items: &mut Vec<(K, CList)>,
    key: K,
    comment: &CList,
) -> Result<(), Error> {
    let r = item_entry(items, key);
    if get(&r, 3).is_none() {
        set(&r, 3, get(comment, 1));
    } else {
        extend_slot(&r, 3, get(comment, 0))?;
    }
    set(&r, 2, get(comment, 0));
    Ok(())
}

/// `key in mapping` while a mapping is built, as a hash lookup: str keys by value, the
/// (rare) others compared in turn.
#[derive(Default)]
struct KeyIndex {
    strs: HashSet<String>,
    others: Vec<Key>,
}

impl KeyIndex {
    /// Whether `key` was seen before; records it.
    fn seen(&mut self, key: &Key, eq: impl Fn(&Key, &Key) -> bool) -> bool {
        match key.str_value() {
            Some(k) => !self.strs.insert(k.to_owned()),
            None if self.others.iter().any(|k| eq(k, key)) => true,
            None => {
                self.others.push(key.clone());
                false
            }
        }
    }
}

/// Python `==` between two mapping keys: a `CommentedKeySeq` is a tuple and a
/// `CommentedKeyMap` a `Mapping`, both compared by value.
fn key_eq(a: &Key, b: &Key) -> bool {
    match (a, b) {
        (Data::Seq(x), Data::Seq(y)) => {
            let (x, y) = (x.borrow(), y.borrow());
            x.items.len() == y.items.len()
                && x.items.iter().zip(&y.items).all(|(p, q)| key_eq(p, q))
        }
        (Data::Map(x), Data::Map(y)) => {
            let (x, y) = (x.borrow(), y.borrow());
            x.items.len() == y.items.len()
                && x.items.iter().all(|(k, v)| {
                    y.items
                        .iter()
                        .any(|(k2, v2)| key_eq(k, k2) && key_eq(v, v2))
                })
        }
        _ => a == b,
    }
}

/// `ca.items.setdefault(key, [None, None, None, None])` while a collection is built: only
/// the current item or the one before it gets comments, and the keys are unique, so an
/// existing entry for `key` can only be the last one (a full scan made the load
/// quadratic).
fn item_entry<K: PartialEq + Clone>(items: &mut Vec<(K, CList)>, key: K) -> CList {
    if let Some((_, l)) = items.last().filter(|(k, _)| *k == key) {
        return l.clone();
    }
    let l = clist(vec![Slot::None, Slot::None, Slot::None, Slot::None]);
    items.push((key, l.clone()));
    l
}
