//! `Composer` + `RoundTripConstructor`: events -> nodes -> `CommentedMap` / `CommentedSeq`
//! data with ruamel's comment attachment (`ca`).

use std::cell::RefCell;
use std::rc::Rc;

use super::comments::{clist, get, set, slice, some, toklist, CList, Slot};
use super::parser::{EvK, Parser};
use super::{resolve, BlockStr, CMap, CSeq, Ca, Data, Error, Key, Tag, Tagged};

#[derive(Debug)]
pub enum NodeKind {
    Scalar(String),
    Seq(Vec<Node>),
    Map(Vec<(Node, Node)>),
}

#[derive(Debug)]
pub struct Node {
    pub tag: Tag,
    pub kind: NodeKind,
    pub comment: Option<CList>,
    pub style: Option<char>,
    pub flow_style: Option<bool>,
}

// ---------------------------------------------------------------------------------------
// Composer

pub fn compose(p: &mut Parser) -> Result<Option<Node>, Error> {
    p.get_event()?; // STREAM-START
    let mut doc = None;
    if !p.check_event(EvK::StreamEnd)? {
        p.get_event()?; // DOCUMENT-START
        doc = Some(compose_node(p)?);
        p.get_event()?; // DOCUMENT-END
    }
    if !p.check_event(EvK::StreamEnd)? {
        return Err(Error::Composer(
            "expected a single document in the stream, but found another document".into(),
        ));
    }
    p.get_event()?;
    Ok(doc)
}

fn compose_node(p: &mut Parser) -> Result<Node, Error> {
    let k = p
        .peek_event()?
        .map(|e| e.k)
        .ok_or_else(|| Error::Composer("unexpected end of events".into()))?;
    match k {
        EvK::Scalar => {
            let e = p.get_event()?;
            let tag = match e.tag {
                Some(t) if t.trval() != "!" => t,
                _ => resolve(&e.value, e.implicit.0),
            };
            Ok(Node {
                tag,
                kind: NodeKind::Scalar(e.value),
                comment: e.comment,
                style: e.style,
                flow_style: None,
            })
        }
        EvK::SequenceStart | EvK::MappingStart => {
            let seq = k == EvK::SequenceStart;
            let start = p.get_event()?;
            let tag = match start.tag {
                Some(t) if t.trval() != "!" => t,
                _ => Tag::core(if seq { "seq" } else { "map" }),
            };
            let mut node = Node {
                tag,
                kind: if seq {
                    NodeKind::Seq(Vec::new())
                } else {
                    NodeKind::Map(Vec::new())
                },
                comment: start.comment,
                style: None,
                flow_style: start.flow_style,
            };
            let end_k = if seq {
                EvK::SequenceEnd
            } else {
                EvK::MappingEnd
            };
            while !p.check_event(end_k)? {
                match &mut node.kind {
                    NodeKind::Seq(v) => v.push(compose_node(p)?),
                    NodeKind::Map(v) => {
                        let key = compose_node(p)?;
                        let value = compose_node(p)?;
                        v.push((key, value));
                    }
                    NodeKind::Scalar(_) => unreachable!(),
                }
            }
            let end = p.get_event()?;
            if node.flow_style == Some(true) && end.comment.is_some() {
                node.comment = end.comment.clone();
            }
            // check_end_doc_comment
            if let Some(ec) = &end.comment {
                if get(ec, 1).truthy() {
                    let nc = node
                        .comment
                        .get_or_insert_with(|| clist(vec![Slot::None, Slot::None]))
                        .clone();
                    nc.borrow_mut().push(get(ec, 1));
                    set(ec, 1, Slot::None);
                }
            }
            Ok(node)
        }
        _ => Err(Error::Composer(format!("unexpected event {k:?}"))),
    }
}

// ---------------------------------------------------------------------------------------
// Constructor

pub fn construct(node: &mut Node) -> Result<Data, Error> {
    if node.tag.handle.as_deref() == Some("!!") {
        return Err(Error::unsupported(format!(
            "explicit core tag !!{}",
            node.tag.suffix
        )));
    }
    let tag = node.tag.trval();
    match tag.as_str() {
        "tag:yaml.org,2002:null" => Ok(Data::Null),
        "tag:yaml.org,2002:bool" => {
            let v = scalar_value(node)?;
            Ok(Data::Bool(matches!(
                v.to_ascii_lowercase().as_str(),
                "true" | "yes" | "on" | "y"
            )))
        }
        "tag:yaml.org,2002:int" => construct_int(node),
        "tag:yaml.org,2002:float" => construct_float(node),
        "tag:yaml.org,2002:timestamp" => {
            let v = scalar_value(node)?;
            if v.len() == 10 && v.as_bytes()[4] == b'-' && v.as_bytes()[7] == b'-' {
                // datetime.date(...).isoformat(); an impossible date raises ValueError
                let n = |r: std::ops::Range<usize>| v[r].parse::<u32>().unwrap_or(0);
                let (y, mo, d) = (n(0..4), n(5..7), n(8..10));
                let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
                let dim = match mo {
                    1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
                    4 | 6 | 9 | 11 => 30,
                    2 if leap => 29,
                    2 => 28,
                    _ => 0,
                };
                if y == 0 || d == 0 || d > dim {
                    return Err(Error::Constructor(format!("invalid date {v:?}")));
                }
                Ok(Data::Date(v))
            } else {
                Err(Error::unsupported(format!("timestamp scalar {v:?}")))
            }
        }
        "tag:yaml.org,2002:str" => {
            if node.tag.handle.is_some() {
                return Err(Error::unsupported(format!(
                    "explicit tag {}",
                    node.tag.trval()
                )));
            }
            construct_scalar(node)
        }
        "tag:yaml.org,2002:seq" if node.tag.handle.is_none() => construct_yaml_seq(node),
        "tag:yaml.org,2002:map" if node.tag.handle.is_none() => construct_yaml_map(node),
        t if t.starts_with("tag:yaml.org,2002:") => Err(Error::unsupported(format!(
            "YAML type {}",
            t.replacen("tag:yaml.org,2002:", "!!", 1)
        ))),
        _ => construct_unknown(node),
    }
}

fn scalar_value(node: &Node) -> Result<String, Error> {
    match &node.kind {
        NodeKind::Scalar(v) => Ok(v.clone()),
        _ => Err(Error::Constructor(format!(
            "expected a scalar node, but found {}",
            if matches!(node.kind, NodeKind::Seq(_)) {
                "sequence"
            } else {
                "mapping"
            }
        ))),
    }
}

/// `RoundTripConstructor.construct_scalar`.
fn construct_scalar(node: &Node) -> Result<Data, Error> {
    let v = scalar_value(node)?;
    match node.style {
        Some('|') => {
            let comment = node
                .comment
                .as_ref()
                .filter(|c| get(c, 1).truthy())
                .and_then(|c| get(c, 1).toks())
                .and_then(|l| l.borrow().first().cloned());
            Ok(Data::Block(Rc::new(BlockStr {
                literal: true,
                value: v,
                fold_pos: Vec::new(),
                comment,
            })))
        }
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
            let comment = node
                .comment
                .as_ref()
                .filter(|c| get(c, 1).truthy())
                .and_then(|c| get(c, 1).toks())
                .and_then(|l| l.borrow().first().cloned());
            Ok(Data::Block(Rc::new(BlockStr {
                literal: false,
                value: v.replace('\u{7}', ""),
                fold_pos,
                comment,
            })))
        }
        _ => Ok(Data::Str(v)),
    }
}

/// `RoundTripConstructor.construct_yaml_int`, for the forms whose representation is
/// unambiguous here; returns the text ruamel writes back.
fn construct_int(node: &Node) -> Result<Data, Error> {
    let su = scalar_value(node)?;
    let unsupported = || Error::unsupported(format!("integer scalar {su:?}"));
    if su.contains('_') {
        return Err(unsupported());
    }
    let (sign, digits) = match su.strip_prefix('-') {
        Some(d) => ("-", d),
        None => ("", su.strip_prefix('+').unwrap_or(&su)),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(unsupported());
    }
    // ScalarInt(width=len) keeps leading zeros, but its width then counts the sign.
    if digits.starts_with('0') && sign == "-" {
        return Err(unsupported());
    }
    Ok(Data::Int(format!("{sign}{digits}")))
}

/// `RoundTripConstructor.construct_yaml_float` + `RoundTripRepresenter.represent_scalar_float`
/// for the forms without exponent (the text ruamel writes back).
fn construct_float(node: &Node) -> Result<Data, Error> {
    let so = scalar_value(node)?;
    let unsupported = || Error::unsupported(format!("float scalar {so:?}"));
    let lower = so.to_ascii_lowercase();
    if so.contains('_') || lower.contains('e') || lower.contains("inf") || lower.contains("nan") {
        return Err(unsupported());
    }
    let (m_sign, body) = match so.chars().next() {
        Some(c @ ('-' | '+')) => (c.to_string(), &so[1..]),
        _ => (String::new(), so.as_str()),
    };
    let v: f64 = body.parse().map_err(|_| unsupported())?;
    if !v.is_finite() {
        return Err(unsupported());
    }
    let width = so.chars().count();
    let prec = so.find('.').ok_or_else(unsupported)?;
    let value = if prec > 0 && prec == width - 1 {
        // trailing dot: abs(int(data))
        format!("{m_sign}{}.", v.trunc() as u128)
    } else {
        let w = width - m_sign.len();
        let digits = width - prec - 1;
        let mut value = format!("{m_sign}{v:0w$.digits$}");
        if prec == 0 || (prec == 1 && !m_sign.is_empty()) {
            value = value.replace("0.", ".");
        }
        while value.chars().count() < width {
            value.push('0');
        }
        value
    };
    Ok(Data::Float(value))
}

fn construct_unknown(node: &mut Node) -> Result<Data, Error> {
    let tag = node.tag.clone();
    match &mut node.kind {
        NodeKind::Map(_) => {
            let m = Rc::new(RefCell::new(CMap {
                flow: node.flow_style,
                tag: Some(tag),
                ..CMap::default()
            }));
            construct_mapping(node, &m)?;
            Ok(Data::Map(m))
        }
        NodeKind::Scalar(_) => {
            let value = construct_scalar(node)?;
            Ok(Data::Tagged(Rc::new(Tagged {
                tag,
                value,
                style: node.style,
            })))
        }
        NodeKind::Seq(children) => {
            // BaseConstructor.construct_sequence: the children's comments are not moved
            // to the sequence (and are lost with them).
            let mut items = Vec::new();
            for c in children.iter_mut() {
                items.push(construct(c)?);
            }
            Ok(Data::Seq(Rc::new(RefCell::new(CSeq {
                items,
                ca: None,
                flow: node.flow_style,
                tag: Some(tag),
            }))))
        }
    }
}

fn construct_yaml_seq(node: &mut Node) -> Result<Data, Error> {
    let s = Rc::new(RefCell::new(CSeq::default()));
    // construct_rt_sequence
    if some(&node.comment) {
        let c = node.comment.clone().expect("comment");
        let ca = s.borrow_mut().ca_mut_ptr();
        ca.borrow_mut().comment = Some(slice(&c, 0, Some(2)));
        if c.borrow().len() > 2 {
            end_comment_extend(&ca, get(&c, 2));
        }
    }
    let NodeKind::Seq(children) = &mut node.kind else {
        unreachable!()
    };
    for (idx, child) in children.iter_mut().enumerate() {
        if some(&child.comment) {
            let c = child.comment.take().expect("comment");
            let ca = s.borrow_mut().ca_mut_ptr();
            key_comment_extend(&mut ca.borrow_mut().items, idx, &c)?;
        }
        child.comment = None;
        let d = construct(child)?;
        s.borrow_mut().items.push(d);
    }
    if !s.borrow().items.is_empty() {
        s.borrow_mut().flow = node.flow_style;
    }
    Ok(Data::Seq(s))
}

fn construct_yaml_map(node: &mut Node) -> Result<Data, Error> {
    let m = Rc::new(RefCell::new(CMap::default()));
    construct_mapping(node, &m)?;
    if !m.borrow().items.is_empty() {
        m.borrow_mut().flow = node.flow_style;
    }
    Ok(Data::Map(m))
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
        return Err(Error::unsupported("comment layout (key_comment_extend)"));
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
        return Err(Error::unsupported("comment layout (value_comment_extend)"));
    }
    set(&r, 2, get(comment, 0));
    Ok(())
}

/// `ca.items.setdefault(key, [None, None, None, None])`.
pub fn item_entry<K: PartialEq + Clone>(items: &mut Vec<(K, CList)>, key: K) -> CList {
    if let Some((_, l)) = items.iter().find(|(k, _)| *k == key) {
        return l.clone();
    }
    let l = clist(vec![Slot::None, Slot::None, Slot::None, Slot::None]);
    items.push((key, l.clone()));
    l
}

fn construct_mapping(node: &mut Node, m: &Rc<RefCell<CMap>>) -> Result<(), Error> {
    if some(&node.comment) {
        let c = node.comment.clone().expect("comment");
        let ca = m.borrow_mut().ca_mut_ptr();
        ca.borrow_mut().comment = Some(slice(&c, 0, Some(2)));
        if c.borrow().len() > 2 {
            end_comment_extend(&ca, get(&c, 2));
        }
    }
    let NodeKind::Map(pairs) = &mut node.kind else {
        unreachable!()
    };
    let mut last: Option<(Key, bool)> = None; // (key, value is None)
    for (key_node, value_node) in pairs.iter_mut() {
        let key = match construct(key_node)? {
            Data::Str(s) => Key::Str(s),
            Data::Int(s) => Key::Int(s),
            other => {
                return Err(Error::unsupported(format!(
                    "non-string mapping key ({})",
                    other.kind_name()
                )))
            }
        };
        let value = construct(value_node)?;
        if m.borrow().items.iter().any(|(k, _)| *k == key) {
            return Err(Error::Constructor(format!(
                "while constructing a mapping: found duplicate key \"{}\"",
                key.text()
            )));
        }
        let ca = || m.borrow_mut().ca_mut_ptr();
        if let Some(kc) = key_node.comment.clone() {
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
                key_node.comment = None;
            }
        }
        if some(&key_node.comment) {
            let kc = key_node.comment.clone().expect("comment");
            let ca = ca();
            key_comment_extend(&mut ca.borrow_mut().items, key.clone(), &kc)?;
        }
        if some(&value_node.comment) {
            let vc = value_node.comment.clone().expect("comment");
            let ca = ca();
            value_comment_extend(&mut ca.borrow_mut().items, key.clone(), &vc)?;
        }
        let is_none = matches!(value, Data::Null);
        m.borrow_mut().items.push((key.clone(), value));
        last = Some((key, is_none));
    }
    Ok(())
}
