//! samconfig YAML read and write on `saphyr-parser`, the workspace's YAML parser
//! (`docs/ARCHITECTURE.md` §8 #1).
//!
//! Upstream reads and writes `samconfig.yaml` with `ruamel.yaml` round-trip mode, which is
//! YAML 1.2: `yes`/`on` stay strings, `012` is 12, `0o12`/`0x1F`/`0b11` and `1_000` are
//! integers. That differs from the PyYAML 1.1 resolver in `sam-template::yaml`, so the core
//! schema resolution is done here. Values JSON cannot hold (`.inf`, `.nan`, timestamps) are
//! kept as their source text.
//!
//! shortcut: writes do not keep comments or quoting style (ruamel's round trip does);
//! upgrade if a comment-preserving YAML emitter is chosen for the workspace.

use std::collections::HashMap;

use saphyr_parser::{Event, Parser, ScalarStyle};
use serde_json::{Map, Number, Value};

/// Parses the first document of `text`. `Ok(None)` for an empty stream.
pub fn load(text: &str) -> Result<Option<Value>, String> {
    let mut l = Loader {
        parser: Parser::new_from_str(text),
        anchors: HashMap::new(),
        depth: 0,
    };
    loop {
        match l.next()? {
            Event::StreamStart | Event::Nothing => {}
            Event::StreamEnd => return Ok(None),
            Event::DocumentStart(_) => {
                let ev = l.next()?;
                return l.node(ev)?.map(Some).ok_or_else(|| "empty document".into());
            }
            other => return Err(format!("unexpected YAML event {other:?}")),
        }
    }
}

struct Loader<'a> {
    parser: Parser<'a, saphyr_parser::StrInput<'a>>,
    anchors: HashMap<usize, Value>,
    depth: usize,
}

impl<'a> Loader<'a> {
    fn next(&mut self) -> Result<Event<'a>, String> {
        match self.parser.next_event() {
            Some(Ok((ev, _))) => Ok(ev),
            Some(Err(e)) => Err(e.to_string()),
            None => Err("unexpected end of stream".into()),
        }
    }

    fn remember(&mut self, anchor: usize, v: &Value) {
        if anchor != 0 {
            self.anchors.insert(anchor, v.clone());
        }
    }

    /// The value that starts with `ev`; `None` for an end event.
    fn node(&mut self, ev: Event<'a>) -> Result<Option<Value>, String> {
        let v = match ev {
            Event::Alias(id) => self
                .anchors
                .get(&id)
                .cloned()
                .ok_or("found undefined alias")?,
            Event::Scalar(value, style, anchor, tag) => {
                let explicit_str = tag.as_ref().is_some_and(|t| t.suffix == "str");
                let v = if style == ScalarStyle::Plain && !explicit_str {
                    resolve_plain(&value)
                } else {
                    Value::String(value.into_owned())
                };
                self.remember(anchor, &v);
                v
            }
            Event::SequenceStart(anchor, _) => {
                self.enter()?;
                let mut items = Vec::new();
                loop {
                    let ev = self.next()?;
                    match self.node(ev)? {
                        Some(v) => items.push(v),
                        None => break,
                    }
                }
                self.depth -= 1;
                let v = Value::Array(items);
                self.remember(anchor, &v);
                v
            }
            Event::MappingStart(anchor, _) => {
                self.enter()?;
                let mut m = Map::new();
                loop {
                    let ev = self.next()?;
                    let Some(k) = self.node(ev)? else { break };
                    let ev = self.next()?;
                    let v = self.node(ev)?.ok_or("mapping key without a value")?;
                    let key = match k {
                        Value::String(s) => s,
                        Value::Null => "null".to_owned(),
                        other => other.to_string(),
                    };
                    m.insert(key, v);
                }
                self.depth -= 1;
                let v = Value::Object(m);
                self.remember(anchor, &v);
                v
            }
            Event::SequenceEnd | Event::MappingEnd => return Ok(None),
            other => return Err(format!("unexpected YAML event {other:?}")),
        };
        Ok(Some(v))
    }

    fn enter(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > 256 {
            return Err("document is nested too deeply".into());
        }
        Ok(())
    }
}

/// YAML 1.2 core schema, as ruamel's 1.2 resolver applies it to a plain scalar.
fn resolve_plain(s: &str) -> Value {
    match s {
        "" | "~" | "null" | "Null" | "NULL" => return Value::Null,
        "true" | "True" | "TRUE" => return Value::Bool(true),
        "false" | "False" | "FALSE" => return Value::Bool(false),
        _ => {}
    }
    if let Some(i) = resolve_int(s) {
        return Value::from(i);
    }
    if is_float(s) {
        if let Some(n) = s
            .replace('_', "")
            .parse::<f64>()
            .ok()
            .and_then(Number::from_f64)
        {
            return Value::Number(n);
        }
    }
    Value::String(s.to_owned())
}

fn resolve_int(s: &str) -> Option<i64> {
    let (neg, body) = match s.as_bytes().first()? {
        b'-' => (true, &s[1..]),
        b'+' => (false, &s[1..]),
        _ => (false, s),
    };
    let (radix, digits) = if let Some(d) = body.strip_prefix("0x") {
        (16, d)
    } else if let Some(d) = body.strip_prefix("0o") {
        (8, d)
    } else if let Some(d) = body.strip_prefix("0b") {
        (2, d)
    } else {
        (10, body)
    };
    let digits = digits.replace('_', "");
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    let v = i64::from_str_radix(&digits, radix).ok()?;
    Some(if neg { -v } else { v })
}

/// `[-+]?(\.[0-9_]+|[0-9][0-9_]*(\.[0-9_]*)?)([eE][-+]?[0-9]+)?` with a `.` or an exponent.
fn is_float(s: &str) -> bool {
    let s = s.strip_prefix(['-', '+']).unwrap_or(s);
    let (mantissa, exp) = match s.find(['e', 'E']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let exp_ok = exp.is_none_or(|e| {
        let e = e.strip_prefix(['-', '+']).unwrap_or(e);
        !e.is_empty() && e.bytes().all(|b| b.is_ascii_digit())
    });
    let digits = |p: &str| p.bytes().all(|b| b.is_ascii_digit() || b == b'_');
    let mantissa_ok = match mantissa.split_once('.') {
        Some((int, frac)) => {
            digits(int)
                && digits(frac)
                && (!int.is_empty() || !frac.is_empty())
                && (!int.is_empty() || frac.bytes().next().is_some_and(|b| b.is_ascii_digit()))
        }
        None => !mantissa.is_empty() && mantissa.as_bytes()[0].is_ascii_digit() && digits(mantissa),
    };
    exp_ok && mantissa_ok && (mantissa.contains('.') || exp.is_some())
}

/// Block-style YAML for a samconfig document (ruamel's default layout: 2-space mappings,
/// sequences not indented under their key).
pub fn emit(m: &Map<String, Value>) -> String {
    let mut out = String::new();
    emit_map(m, 0, &mut out);
    out
}

fn emit_map(m: &Map<String, Value>, ind: usize, out: &mut String) {
    for (k, v) in m {
        out.push_str(&" ".repeat(ind));
        out.push_str(&string_text(k));
        out.push(':');
        match v {
            Value::Object(c) if !c.is_empty() => {
                out.push('\n');
                emit_map(c, ind + 2, out);
            }
            Value::Array(a) if !a.is_empty() => {
                out.push('\n');
                emit_seq(a, ind, out);
            }
            scalar => {
                out.push(' ');
                out.push_str(&scalar_text(scalar));
                out.push('\n');
            }
        }
    }
}

fn emit_seq(a: &[Value], ind: usize, out: &mut String) {
    for v in a {
        out.push_str(&" ".repeat(ind));
        out.push_str("- ");
        match v {
            Value::Object(c) if !c.is_empty() => {
                // The first key goes on the dash line, the rest align under it.
                let mut inner = String::new();
                emit_map(c, ind + 2, &mut inner);
                out.push_str(inner.trim_start());
            }
            Value::Array(n) if !n.is_empty() => {
                let mut inner = String::new();
                emit_seq(n, ind + 2, &mut inner);
                out.push_str(inner.trim_start());
            }
            scalar => {
                out.push_str(&scalar_text(scalar));
                out.push('\n');
            }
        }
    }
}

fn scalar_text(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => string_text(s),
        Value::Array(_) => "[]".into(),
        Value::Object(_) => "{}".into(),
    }
}

/// A string, plain when it reads back as the same string, else double-quoted (a JSON
/// string literal is a valid YAML double-quoted scalar).
fn string_text(s: &str) -> String {
    let plain_ok = !s.is_empty()
        && resolve_plain(s) == Value::String(s.to_owned())
        && !s.starts_with([
            '-', '?', ':', ',', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"', '%',
            '@', '`', ' ',
        ])
        && !s.ends_with([' ', ':'])
        && !s.contains(": ")
        && !s.contains(" #")
        && !s.chars().any(|c| c.is_control());
    if plain_ok {
        s.to_owned()
    } else {
        serde_json::to_string(s).expect("a string serialises")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolves_like_ruamel_yaml_1_2() {
        // Each value as ruamel.yaml (round-trip, YAML 1.2) loads it; see analysis/fix-r2-cli.md.
        let doc = load(
            "a: yes\nb: 012\nc: 0o12\nd: 1_000\ne: 1:30\nf: ~\ng:\nh: 0x1F\ni: 1e3\nj: .5\n\
             k: True\nm: +12\nn: 0b11\np: 1.0\nq: \"x\"\nr: !!str 12\ns: &x [1, 2]\nt: *x\n\
             u: NULL\nv: on\nw: -7\n",
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            doc,
            json!({"a": "yes", "b": 12, "c": 10, "d": 1000, "e": "1:30", "f": null, "g": null,
                   "h": 31, "i": 1000.0, "j": 0.5, "k": true, "m": 12, "n": 3, "p": 1.0,
                   "q": "x", "r": "12", "s": [1, 2], "t": [1, 2], "u": null, "v": "on",
                   "w": -7})
        );
        assert_eq!(load("").unwrap(), None);
        assert!(load("a: [unclosed\n").is_err());
    }

    #[test]
    fn emit_reads_back_identically() {
        let doc = json!({
            "version": 0.1,
            "default": {"deploy": {"parameters": {
                "stack_name": "s", "capabilities": ["CAPABILITY_IAM", "CAPABILITY_NAMED_IAM"],
                "tricky": ["yes", "012", "true", "", " x", "a: b", "#c", "null", "1e3", "- d"],
                "port": 3000, "confirm": false, "empty": {}, "none": [],
                "nested": [{"a": 1, "b": [2, 3]}, [4, 5]],
            }}}
        });
        let text = emit(doc.as_object().unwrap());
        assert!(
            text.starts_with(
                "version: 0.1\ndefault:\n  deploy:\n    parameters:\n      stack_name: s\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("      capabilities:\n      - CAPABILITY_IAM\n"),
            "{text}"
        );
        assert_eq!(load(&text).unwrap().unwrap(), doc, "{text}");
    }
}
