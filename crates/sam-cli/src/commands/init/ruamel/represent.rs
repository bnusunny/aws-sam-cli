//! `RoundTripRepresenter` (data -> nodes, comments moved onto nodes) and `Serializer`
//! (nodes -> events).

use std::rc::Rc;

use super::comments::{clist, get, set, slice, CList, Slot};
use super::emitter::{EEv, EK};
use super::{resolve, Data, Error, Key, Tag};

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
}

fn scalar(tag: Tag, value: String, style: Option<char>, comment: Option<CList>) -> RNode {
    RNode {
        tag,
        kind: RKind::Scalar(value),
        style,
        comment,
        flow_style: None,
    }
}

fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

fn reset_list(s: &Slot) {
    if let Slot::Toks(l) = s {
        for c in l.borrow().iter() {
            c.borrow_mut().pre_done = false;
        }
    }
}

fn represent(data: &Data) -> Result<RNode, Error> {
    Ok(match data {
        Data::Str(s) => scalar(Tag::core("str"), s.clone(), None, None),
        Data::Int(s) => scalar(Tag::core("int"), s.clone(), None, None),
        Data::Float(s) => scalar(Tag::core("float"), s.clone(), None, None),
        Data::Bool(b) => scalar(
            Tag::core("bool"),
            if *b { "true" } else { "false" }.into(),
            None,
            None,
        ),
        // represent_none: nothing is ever "represented" with aliases ignored.
        Data::Null => scalar(Tag::core("null"), "null".into(), None, None),
        Data::Date(s) => scalar(Tag::core("timestamp"), s.clone(), None, None),
        Data::Block(b) => {
            let (value, keeps_comment) = if b.literal {
                (b.value.clone(), true)
            } else {
                // represent_folded_scalarstring: re-insert the fold markers (the result is
                // a plain str, which drops the `.comment` attribute).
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
                b.comment
                    .clone()
                    .map(|c| clist(vec![Slot::None, Slot::Toks(super::toklist(vec![c]))]))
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
                Data::Str(s) => (s.clone(), None),
                Data::Block(b) => (
                    b.value.clone(),
                    if matches!(t.style, Some('|') | Some('>')) {
                        b.comment
                            .clone()
                            .map(|c| clist(vec![Slot::None, Slot::Toks(super::toklist(vec![c]))]))
                    } else {
                        None
                    },
                ),
                other => {
                    return Err(Error::unsupported(format!(
                        "tagged {} scalar",
                        other.kind_name()
                    )))
                }
            };
            scalar(t.tag.clone(), value, t.style, comment)
        }
        Data::Seq(s) => {
            let s = s.borrow();
            let tag = s.tag.clone().unwrap_or_else(|| Tag::core("seq"));
            let mut node_comment: Option<CList> = None;
            let mut item_comments: Vec<(usize, CList)> = Vec::new();
            if let Some(ca) = &s.ca {
                let ca = ca.borrow();
                if let Some(c) = &ca.comment {
                    if !c.borrow().is_empty() && get(c, 1).truthy() {
                        reset_list(&get(c, 1));
                    }
                }
                for (_, v) in &ca.items {
                    if !v.borrow().is_empty() {
                        reset_list(&get(v, 1));
                    }
                }
                item_comments = ca.items.clone();
                // a copy, as it is extended
                node_comment = ca.comment.as_ref().map(|c| slice(c, 0, None));
                if let Some(nc) = &node_comment {
                    nc.borrow_mut().push(Slot::Toks(ca.end.clone()));
                }
            }
            let mut value = Vec::new();
            let mut best_style = true;
            for (idx, item) in s.items.iter().enumerate() {
                let mut ni = represent(item)?;
                let ic = item_comments
                    .iter()
                    .find(|(k, _)| *k == idx)
                    .map(|(_, l)| l.clone());
                merge_comments(&mut ni, ic)?;
                if !(matches!(ni.kind, RKind::Scalar(_)) && ni.style.is_none()) {
                    best_style = false;
                }
                value.push(ni);
            }
            let flow_style = match s.flow {
                Some(f) => Some(f),
                None if !s.items.is_empty() => Some(false),
                None => Some(best_style),
            };
            RNode {
                tag,
                kind: RKind::Seq(value),
                style: None,
                comment: node_comment,
                flow_style,
            }
        }
        Data::Map(m) => {
            let m = m.borrow();
            let tag = m.tag.clone().unwrap_or_else(|| Tag::core("map"));
            let mut node_comment: Option<CList> = None;
            let mut item_comments: Vec<(Key, CList)> = Vec::new();
            if let Some(ca) = &m.ca {
                let ca = ca.borrow();
                node_comment = ca.comment.clone();
                if let Some(c) = &node_comment {
                    if !c.borrow().is_empty() && get(c, 1).truthy() {
                        reset_list(&get(c, 1));
                    }
                }
                item_comments = ca.items.clone();
                for (_, v) in &item_comments {
                    if !v.borrow().is_empty() {
                        reset_list(&get(v, 1));
                    }
                }
                // shares (and mutates) `ca.comment`
                if let Some(nc) = &node_comment {
                    nc.borrow_mut().push(Slot::Toks(ca.end.clone()));
                }
            }
            let mut value = Vec::new();
            let mut best_style = true;
            for (k, v) in &m.items {
                let mut nk = match k {
                    Key::Str(t) => scalar(Tag::core("str"), t.clone(), None, None),
                    Key::Int(t) => scalar(Tag::core("int"), t.clone(), None, None),
                };
                let mut nv = represent(v)?;
                if let Some((_, ic)) = item_comments.iter().find(|(key, _)| key == k) {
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
                if !(matches!(nv.kind, RKind::Scalar(_)) && nv.style.is_none()) {
                    best_style = false;
                }
                value.push((nk, nv));
            }
            let flow_style = match m.flow {
                Some(f) => Some(f),
                None if !m.items.is_empty() => Some(false),
                None => Some(best_style),
            };
            RNode {
                tag,
                kind: RKind::Map(value),
                style: None,
                comment: node_comment,
                flow_style,
            }
        }
    })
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

fn serialize_node(node: &RNode, out: &mut Vec<EEv>) {
    match &node.kind {
        RKind::Scalar(v) => {
            let detected = resolve(v, true);
            let default = resolve(v, false);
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
            });
            for i in items {
                serialize_node(i, out);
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
            });
            for (k, v) in pairs {
                serialize_node(k, out);
                serialize_node(v, out);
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
pub fn serialize(data: &Data) -> Result<Vec<EEv>, Error> {
    let node = represent(data)?;
    let mut out = vec![
        EEv::end(EK::StreamStart, clist(Vec::new())),
        EEv::end(EK::DocumentStart, clist(Vec::new())),
    ];
    for e in out.iter_mut() {
        e.comment = None;
    }
    serialize_node(&node, &mut out);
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
