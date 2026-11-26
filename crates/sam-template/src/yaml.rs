//! CloudFormation YAML with PyYAML `SafeLoader` (YAML 1.1) semantics.
//!
//! Upstream: `samtranslator/yaml_helper.py` (translator) and `samcli/yamlhelper.py` (CLI).
//! Both use PyYAML's `SafeLoader` plus a multi-constructor for the CloudFormation
//! short-form tags. The syntax is parsed by `saphyr-parser` (event API, see
//! `docs/ARCHITECTURE.md` §8); everything that YAML 1.1 and 1.2 disagree on is done
//! here, on the events:
//!
//! * implicit scalar resolution follows PyYAML's resolver table exactly (`yes`/`no`/`on`/
//!   `off` booleans, `0777` octal, `0b`/`0x`, `_` separators, sexagesimal `1:30`,
//!   floats that need a `.`, `~`/`null`/empty null, timestamps, `<<` merge keys);
//! * `!Ref x` -> `{"Ref": "x"}`, `!GetAtt a.b` -> `{"Fn::GetAtt": ["a", "b"]}`, any other
//!   `!Name` -> `{"Fn::Name": ...}` (`!Condition` keeps no prefix); a tagged scalar is
//!   always a string, as PyYAML's `construct_scalar`;
//! * mapping keys become JSON object keys the way `json.dumps` writes them
//!   (`1` -> `"1"`, `true` -> `"true"`, `null` -> `"null"`, floats by `repr`);
//!   [`load_keyed`] also reports which keys were not strings ([`NonStringKeys`]), so a
//!   caller can tell the int key `0` from the string `"0"` as upstream does.
//!
//! The result is an order-preserving [`serde_json::Value`]. Values JSON cannot hold
//! (`.inf`, `.nan`, integers outside i64/u64, `!!binary`, `!!set`) are load errors.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::LazyLock;

use regex::Regex;
use saphyr_parser::{Event, Parser, ScalarStyle, Span, Tag};
use serde_json::{Map, Number, Value};

use crate::pyjson;

/// Which upstream loader to imitate. They differ only in timestamps (and the CLI's
/// JSON-first attempt, see [`load_template`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LoadMode {
    /// `samtranslator.yaml_helper.yaml_parse`: PyYAML builds `datetime.date`/`datetime`
    /// objects. They are rendered as Python `str()` of that object (`2010-09-09`,
    /// `2001-12-14 21:59:43.100000-05:00`), which is what `json.dumps(..., default=str)`
    /// produces. None of the 905 translator fixtures contains a timestamp.
    #[default]
    Translator,
    /// `samcli.yamlhelper.yaml_parse`: the timestamp constructor is replaced by the string
    /// constructor, so a timestamp keeps its source text (`2010-09-09`).
    Cli,
}

#[derive(Debug, thiserror::Error)]
pub enum YamlError {
    /// PyYAML's own error text (`str(exc)`, see [`crate::pyyaml`]).
    #[error("{0}")]
    PyYaml(String),
    #[error("YAML syntax error: {0}")]
    Syntax(String),
    #[error("{message} (line {line}, column {column})")]
    Construct {
        message: String,
        line: usize,
        column: usize,
    },
    #[error("expected a single document in the stream")]
    MultipleDocuments,
}

const CORE: &str = "tag:yaml.org,2002:";

#[derive(Debug)]
enum Node {
    Scalar {
        value: String,
        plain: bool,
        tag: Option<Tag>,
        span: Span,
    },
    Seq {
        tag: Option<Tag>,
        items: Vec<Rc<Node>>,
        span: Span,
    },
    Map {
        tag: Option<Tag>,
        pairs: Vec<(Rc<Node>, Rc<Node>)>,
        span: Span,
    },
}

impl Node {
    fn span(&self) -> Span {
        match self {
            Node::Scalar { span, .. } | Node::Seq { span, .. } | Node::Map { span, .. } => *span,
        }
    }
    fn tag(&self) -> Option<&Tag> {
        match self {
            Node::Scalar { tag, .. } | Node::Seq { tag, .. } | Node::Map { tag, .. } => {
                tag.as_ref()
            }
        }
    }
}

fn err_at(span: Span, message: impl Into<String>) -> YamlError {
    YamlError::Construct {
        message: message.into(),
        line: span.start.line(),
        column: span.start.col() + 1,
    }
}

// ---------------------------------------------------------------------------------------
// Composer: events -> node graph (aliases share the anchored node).

struct Composer<'a> {
    parser: Parser<'a, saphyr_parser::StrInput<'a>>,
    anchors: std::collections::HashMap<usize, Rc<Node>>,
    depth: usize,
    /// Character index of a double-quoted scalar the scanner rejected for an escape that
    /// is not a Unicode scalar value (a UTF-16 surrogate, see [`join_surrogate_escapes`]).
    bad_escape: Option<usize>,
}

const MAX_DEPTH: usize = 512;

impl<'a> Composer<'a> {
    fn next(&mut self) -> Result<(Event<'a>, Span), YamlError> {
        match self.parser.next_event() {
            Some(Ok(ev)) => Ok(ev),
            Some(Err(e)) => {
                if e.info()
                    .ends_with("found invalid Unicode character escape code")
                {
                    self.bad_escape = Some(e.marker().index());
                }
                Err(YamlError::Syntax(e.to_string()))
            }
            None => Err(YamlError::Syntax("unexpected end of stream".into())),
        }
    }

    fn remember(&mut self, anchor: usize, node: &Rc<Node>) {
        if anchor != 0 {
            self.anchors.insert(anchor, Rc::clone(node));
        }
    }

    /// Composes the node that starts with `ev`. Returns `None` for an end event.
    fn node(&mut self, ev: Event<'a>, span: Span) -> Result<Option<Rc<Node>>, YamlError> {
        Ok(Some(match ev {
            Event::Alias(id) => match self.anchors.get(&id) {
                Some(n) => Rc::clone(n),
                None => return Err(err_at(span, "found undefined alias")),
            },
            Event::Scalar(value, style, anchor, tag) => {
                let n = Rc::new(Node::Scalar {
                    value: value.into_owned(),
                    plain: style == ScalarStyle::Plain && tag.is_none(),
                    tag: tag.map(|t| t.into_owned()),
                    span,
                });
                self.remember(anchor, &n);
                n
            }
            Event::SequenceStart(anchor, tag) => {
                self.enter(span)?;
                let mut items = Vec::new();
                loop {
                    let (ev, sp) = self.next()?;
                    match self.node(ev, sp)? {
                        Some(n) => items.push(n),
                        None => break,
                    }
                }
                self.depth -= 1;
                let n = Rc::new(Node::Seq {
                    tag: tag.map(|t| t.into_owned()),
                    items,
                    span,
                });
                self.remember(anchor, &n);
                n
            }
            Event::MappingStart(anchor, tag) => {
                self.enter(span)?;
                let mut pairs = Vec::new();
                loop {
                    let (ev, sp) = self.next()?;
                    let Some(k) = self.node(ev, sp)? else { break };
                    let (ev, sp) = self.next()?;
                    let Some(v) = self.node(ev, sp)? else {
                        return Err(err_at(sp, "mapping key without a value"));
                    };
                    pairs.push((k, v));
                }
                self.depth -= 1;
                let n = Rc::new(Node::Map {
                    tag: tag.map(|t| t.into_owned()),
                    pairs,
                    span,
                });
                self.remember(anchor, &n);
                n
            }
            Event::SequenceEnd | Event::MappingEnd => return Ok(None),
            other => return Err(err_at(span, format!("unexpected YAML event {other:?}"))),
        }))
    }

    fn enter(&mut self, span: Span) -> Result<(), YamlError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(err_at(span, "document is nested too deeply"));
        }
        Ok(())
    }

    /// The single document of the stream, `None` for an empty stream (PyYAML returns
    /// `None`).
    fn document(&mut self) -> Result<Option<Rc<Node>>, YamlError> {
        let mut root = None;
        loop {
            let (ev, span) = self.next()?;
            match ev {
                Event::StreamStart | Event::Nothing => {}
                Event::StreamEnd => return Ok(root),
                Event::DocumentStart(_) => {
                    if root.is_some() {
                        return Err(YamlError::MultipleDocuments);
                    }
                    let (ev, sp) = self.next()?;
                    root = self.node(ev, sp)?;
                    if root.is_none() {
                        return Err(err_at(span, "empty document"));
                    }
                    let (end, _) = self.next()?;
                    if !matches!(end, Event::DocumentEnd) {
                        return Err(err_at(span, "expected document end"));
                    }
                }
                other => return Err(err_at(span, format!("unexpected YAML event {other:?}"))),
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// PyYAML implicit resolver (yaml/resolver.py, `Resolver` = YAML 1.1 types).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Implicit {
    Bool,
    Float,
    Int,
    Merge,
    Null,
    Timestamp,
    Value,
    Str,
}

static BOOL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:yes|Yes|YES|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF)$")
        .unwrap()
});
static FLOAT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+][0-9]+)?",
        r"|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?",
        r"|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*",
        r"|[-+]?\.(?:inf|Inf|INF)",
        r"|\.(?:nan|NaN|NAN))$"
    ))
    .unwrap()
});
static INT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:[-+]?0b[0-1_]+",
        r"|[-+]?0[0-7_]+",
        r"|[-+]?(?:0|[1-9][0-9_]*)",
        r"|[-+]?0x[0-9a-fA-F_]+",
        r"|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+)$"
    ))
    .unwrap()
});
static NULL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:~|null|Null|NULL|)$").unwrap());
static TIMESTAMP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]",
        r"|[0-9][0-9][0-9][0-9]-[0-9][0-9]?-[0-9][0-9]?",
        r"(?:[Tt]|[ \t]+)[0-9][0-9]?",
        r":[0-9][0-9]:[0-9][0-9](?:\.[0-9]*)?",
        r"(?:[ \t]*(?:Z|[-+][0-9][0-9]?(?::[0-9][0-9])?))?)$"
    ))
    .unwrap()
});
// The constructor's own (looser) regexp, `SafeConstructor.timestamp_regexp`.
static TIMESTAMP_PARTS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?P<year>[0-9][0-9][0-9][0-9])-(?P<month>[0-9][0-9]?)-(?P<day>[0-9][0-9]?)",
        r"(?:(?:[Tt]|[ \t]+)(?P<hour>[0-9][0-9]?):(?P<minute>[0-9][0-9]):(?P<second>[0-9][0-9])",
        r"(?:\.(?P<fraction>[0-9]*))?",
        r"(?:[ \t]*(?P<tz>Z|(?P<tz_sign>[-+])(?P<tz_hour>[0-9][0-9]?)(?::(?P<tz_minute>[0-9][0-9]))?))?)?$"
    ))
    .unwrap()
});

/// Resolve a plain, untagged scalar. Mirrors the first-character dispatch and the
/// registration order (bool, float, int, merge, null, timestamp, value) of PyYAML.
fn resolve(value: &str) -> Implicit {
    let first = value.chars().next();
    let candidates: &[Implicit] = match first {
        None => &[Implicit::Null],
        Some(c) => match c {
            'y' | 'Y' | 'n' | 'N' | 't' | 'T' | 'f' | 'F' | 'o' | 'O' => {
                if matches!(c, 'n' | 'N') {
                    &[Implicit::Bool, Implicit::Null]
                } else {
                    &[Implicit::Bool]
                }
            }
            '-' | '+' => &[Implicit::Float, Implicit::Int],
            '0'..='9' => &[Implicit::Float, Implicit::Int, Implicit::Timestamp],
            '.' => &[Implicit::Float],
            '<' => &[Implicit::Merge],
            '~' => &[Implicit::Null],
            '=' => &[Implicit::Value],
            _ => &[],
        },
    };
    for c in candidates {
        let hit = match c {
            Implicit::Bool => BOOL_RE.is_match(value),
            Implicit::Float => FLOAT_RE.is_match(value),
            Implicit::Int => INT_RE.is_match(value),
            Implicit::Merge => value == "<<",
            Implicit::Null => NULL_RE.is_match(value),
            Implicit::Timestamp => TIMESTAMP_RE.is_match(value),
            Implicit::Value => value == "=",
            Implicit::Str => false,
        };
        if hit {
            return *c;
        }
    }
    Implicit::Str
}

/// The YAML 1.1 type a plain scalar would load as, used by the emitter to decide quoting.
pub(crate) fn plain_is_string(value: &str) -> bool {
    resolve(value) == Implicit::Str
}

// ---------------------------------------------------------------------------------------
// Scalar constructors (yaml/constructor.py, SafeConstructor).

fn construct_int(text: &str, span: Span) -> Result<Value, YamlError> {
    let bad = || err_at(span, format!("invalid literal for int(): '{text}'"));
    let mut v: String = text.chars().filter(|&c| c != '_').collect();
    let mut sign: i128 = 1;
    if v.starts_with('-') {
        sign = -1;
    }
    if v.starts_with(['-', '+']) {
        v.remove(0);
    }
    let parsed: i128 = if v == "0" {
        0
    } else if let Some(b) = v.strip_prefix("0b") {
        i128::from_str_radix(b, 2).map_err(|_| bad())?
    } else if let Some(h) = v.strip_prefix("0x") {
        i128::from_str_radix(h, 16).map_err(|_| bad())?
    } else if v.starts_with('0') {
        i128::from_str_radix(&v, 8).map_err(|_| bad())?
    } else if v.contains(':') {
        let mut total: i128 = 0;
        let mut base: i128 = 1;
        for part in v.split(':').rev() {
            let d: i128 = part.parse().map_err(|_| bad())?;
            total = total
                .checked_add(d.checked_mul(base).ok_or_else(bad)?)
                .ok_or_else(bad)?;
            base = base.checked_mul(60).ok_or_else(bad)?;
        }
        total
    } else {
        v.parse().map_err(|_| bad())?
    };
    let n = sign * parsed;
    if let Ok(i) = i64::try_from(n) {
        Ok(Value::Number(i.into()))
    } else if let Ok(u) = u64::try_from(n) {
        Ok(Value::Number(u.into()))
    } else {
        Err(err_at(
            span,
            format!("integer {n} does not fit in 64 bits (JSON value model)"),
        ))
    }
}

/// Python `float(text)` for the strings PyYAML hands it.
fn py_float(text: &str) -> Option<f64> {
    let t = text.trim();
    let lower = t.to_ascii_lowercase();
    let body = lower.trim_start_matches(['+', '-']);
    if matches!(body, "inf" | "infinity" | "nan") {
        return None; // not representable in JSON; the caller reports it
    }
    // Rust does not accept "1." / "1.e+5"; Python does.
    let fixed = lower.replace(".e", ".0e");
    let fixed = if fixed.ends_with('.') {
        format!("{fixed}0")
    } else {
        fixed
    };
    fixed.parse::<f64>().ok()
}

fn float_value(f: f64, span: Span) -> Result<Value, YamlError> {
    Number::from_f64(f)
        .map(Value::Number)
        .ok_or_else(|| err_at(span, "non-finite float (.inf/.nan) cannot be represented"))
}

fn construct_float(text: &str, span: Span) -> Result<Value, YamlError> {
    let bad = || err_at(span, format!("could not convert string to float: '{text}'"));
    let mut v: String = text
        .chars()
        .filter(|&c| c != '_')
        .collect::<String>()
        .to_ascii_lowercase();
    let mut sign = 1.0;
    if v.starts_with('-') {
        sign = -1.0;
    }
    if v.starts_with(['-', '+']) {
        v.remove(0);
    }
    if v == ".inf" || v == ".nan" {
        return Err(err_at(
            span,
            "non-finite float (.inf/.nan) cannot be represented",
        ));
    }
    if v.contains(':') {
        let mut total = 0.0;
        let mut base = 1.0;
        for part in v.split(':').rev() {
            total += py_float(part).ok_or_else(bad)? * base;
            base *= 60.0;
        }
        return float_value(sign * total, span);
    }
    float_value(sign * py_float(&v).ok_or_else(bad)?, span)
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 0,
    }
}

/// `construct_yaml_timestamp`, rendered as Python `str(date)` / `str(datetime)`.
fn construct_timestamp(text: &str, span: Span) -> Result<Value, YamlError> {
    let caps = TIMESTAMP_PARTS_RE
        .captures(text)
        .ok_or_else(|| err_at(span, format!("invalid timestamp '{text}'")))?;
    let num = |name: &str| -> u32 {
        caps.name(name)
            .map_or(0, |m| m.as_str().parse().unwrap_or(0))
    };
    let (year, month, day) = (num("year"), num("month"), num("day"));
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) || year == 0 {
        return Err(err_at(span, format!("invalid date '{text}'")));
    }
    let date = format!("{year:04}-{month:02}-{day:02}");
    if caps.name("hour").is_none() {
        return Ok(Value::String(date));
    }
    let (hour, minute, second) = (num("hour"), num("minute"), num("second"));
    if hour > 23 || minute > 59 || second > 59 {
        return Err(err_at(span, format!("invalid time '{text}'")));
    }
    let mut out = format!("{date} {hour:02}:{minute:02}:{second:02}");
    if let Some(f) = caps.name("fraction").map(|m| m.as_str()) {
        let mut frac: String = f.chars().take(6).collect();
        while frac.len() < 6 {
            frac.push('0');
        }
        if frac != "000000" {
            out.push('.');
            out.push_str(&frac);
        }
    }
    if let Some(sign) = caps.name("tz_sign").map(|m| m.as_str()) {
        let (h, m) = (num("tz_hour"), num("tz_minute"));
        if h >= 24 {
            return Err(err_at(span, format!("invalid time zone in '{text}'")));
        }
        if h == 0 && m == 0 {
            out.push_str("+00:00");
        } else {
            out.push_str(&format!("{sign}{h:02}:{m:02}"));
        }
    } else if caps.name("tz").is_some() {
        out.push_str("+00:00");
    }
    Ok(Value::String(out))
}

fn construct_bool(text: &str, span: Span) -> Result<Value, YamlError> {
    match text.to_ascii_lowercase().as_str() {
        "yes" | "true" | "on" => Ok(Value::Bool(true)),
        "no" | "false" | "off" => Ok(Value::Bool(false)),
        _ => Err(err_at(span, format!("invalid boolean '{text}'"))),
    }
}

// ---------------------------------------------------------------------------------------
// Constructor: node graph -> Value.

struct Constructor {
    mode: LoadMode,
    /// Object keys / array indices from the root to the value being constructed.
    path: RefCell<Vec<String>>,
    non_string: RefCell<BTreeSet<Vec<String>>>,
}

/// Paths (object keys and array indices from the root, the last element being the key
/// itself) of mapping keys that PyYAML constructs as something other than `str`: ints,
/// floats, bools, null. In the [`Value`] they are strings written like `json.dumps`.
///
/// shortcut: a non-string key and a string key that render alike (`0` and `"0"`) are one
/// key here, the later one wins; upstream keeps both. No fixture has that.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NonStringKeys(BTreeSet<Vec<String>>);

impl NonStringKeys {
    /// Whether the key at `path` (e.g. `["Resources", "0"]`) was not a string.
    pub fn contains(&self, path: &[&str]) -> bool {
        self.0
            .iter()
            .any(|p| p.iter().map(String::as_str).eq(path.iter().copied()))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Constructor {
    fn scalar_by_tag(&self, kind: &str, text: &str, span: Span) -> Result<Value, YamlError> {
        match kind {
            "str" => Ok(Value::String(text.to_owned())),
            "int" => construct_int(text, span),
            "float" => construct_float(text, span),
            "bool" => construct_bool(text, span),
            "null" => Ok(Value::Null),
            "timestamp" => match self.mode {
                LoadMode::Translator => construct_timestamp(text, span),
                LoadMode::Cli => Ok(Value::String(text.to_owned())),
            },
            other => Err(err_at(
                span,
                format!("could not determine a constructor for the tag '{CORE}{other}'"),
            )),
        }
    }

    /// Construct `node` as the child `segment` of the value being built.
    fn construct_at(&self, segment: String, node: &Node) -> Result<Value, YamlError> {
        self.path.borrow_mut().push(segment);
        let out = self.construct(node);
        self.path.borrow_mut().pop();
        out
    }

    fn construct(&self, node: &Node) -> Result<Value, YamlError> {
        if let Some(tag) = node.tag() {
            if tag.handle == "!" {
                return self.cfn_intrinsic(&tag.suffix, node);
            }
            if tag.handle != CORE {
                return Err(err_at(
                    node.span(),
                    format!(
                        "could not determine a constructor for the tag '{}{}'",
                        tag.handle, tag.suffix
                    ),
                ));
            }
        }
        let core = node.tag().map(|t| t.suffix.as_str());
        match node {
            Node::Scalar {
                value, plain, span, ..
            } => {
                let kind = match core {
                    Some(k) => k,
                    None if *plain => match resolve(value) {
                        Implicit::Bool => "bool",
                        Implicit::Float => "float",
                        Implicit::Int => "int",
                        Implicit::Null => "null",
                        Implicit::Timestamp => "timestamp",
                        Implicit::Merge => "merge",
                        Implicit::Value => "value",
                        Implicit::Str => "str",
                    },
                    None => "str",
                };
                self.scalar_by_tag(kind, value, *span)
            }
            Node::Seq { items, span, .. } => match core {
                None | Some("seq") => Ok(Value::Array(
                    items
                        .iter()
                        .enumerate()
                        .map(|(i, n)| self.construct_at(i.to_string(), n))
                        .collect::<Result<_, _>>()?,
                )),
                Some("omap") | Some("pairs") => {
                    let mut out = Vec::new();
                    for item in items {
                        let Node::Map { pairs, span, .. } = &**item else {
                            return Err(err_at(*span, "expected a mapping of length 1"));
                        };
                        if pairs.len() != 1 {
                            return Err(err_at(*span, "expected a single mapping item"));
                        }
                        let (k, v) = &pairs[0];
                        out.push(Value::Array(vec![self.construct(k)?, self.construct(v)?]));
                    }
                    Ok(Value::Array(out))
                }
                Some(other) => Err(err_at(
                    *span,
                    format!("could not determine a constructor for the tag '{CORE}{other}'"),
                )),
            },
            Node::Map { span, .. } => match core {
                None | Some("map") => self.mapping(node),
                Some(other) => Err(err_at(
                    *span,
                    format!("could not determine a constructor for the tag '{CORE}{other}'"),
                )),
            },
        }
    }

    /// `intrinsics_multi_constructor` from both upstream yaml helpers.
    fn cfn_intrinsic(&self, tag: &str, node: &Node) -> Result<Value, YamlError> {
        let key = if tag == "Ref" || tag == "Condition" {
            tag.to_owned()
        } else {
            format!("Fn::{tag}")
        };
        let value = match node {
            Node::Scalar { value, .. } if tag == "GetAtt" => Value::Array(
                value
                    .splitn(2, '.')
                    .map(|s| Value::String(s.to_owned()))
                    .collect(),
            ),
            Node::Scalar { value, .. } => Value::String(value.clone()),
            Node::Seq { items, .. } => {
                self.path.borrow_mut().push(key.clone());
                let items = items
                    .iter()
                    .enumerate()
                    .map(|(i, n)| self.construct_at(i.to_string(), n))
                    .collect::<Result<_, _>>();
                self.path.borrow_mut().pop();
                Value::Array(items?)
            }
            Node::Map { .. } => {
                self.path.borrow_mut().push(key.clone());
                let m = self.mapping(node);
                self.path.borrow_mut().pop();
                m?
            }
        };
        let mut m = Map::new();
        m.insert(key, value);
        Ok(Value::Object(m))
    }

    fn is_merge_key(node: &Node) -> bool {
        match node {
            Node::Scalar {
                value, plain, tag, ..
            } => {
                (*plain && value == "<<")
                    || tag
                        .as_ref()
                        .is_some_and(|t| t.handle == CORE && t.suffix == "merge")
            }
            _ => false,
        }
    }

    fn is_value_key(node: &Node) -> bool {
        match node {
            Node::Scalar {
                value, plain, tag, ..
            } => {
                (*plain && value == "=")
                    || tag
                        .as_ref()
                        .is_some_and(|t| t.handle == CORE && t.suffix == "value")
            }
            _ => false,
        }
    }

    /// `SafeConstructor.flatten_mapping`: merged pairs go first, in PyYAML's order, so
    /// later (local) keys override them.
    fn flatten<'n>(
        &self,
        node: &'n Node,
        out: &mut Vec<(&'n Node, &'n Node)>,
    ) -> Result<(), YamlError> {
        let Node::Map { pairs, .. } = node else {
            return Err(err_at(node.span(), "expected a mapping for merging"));
        };
        let mut merge: Vec<(&Node, &Node)> = Vec::new();
        let mut own: Vec<(&Node, &Node)> = Vec::new();
        for (k, v) in pairs {
            if Self::is_merge_key(k) {
                match &**v {
                    Node::Map { .. } => self.flatten(v, &mut merge)?,
                    Node::Seq { items, .. } => {
                        let mut sub = Vec::new();
                        for item in items {
                            if !matches!(&**item, Node::Map { .. }) {
                                return Err(err_at(
                                    item.span(),
                                    "expected a mapping for merging, but found a non-mapping node",
                                ));
                            }
                            let mut flat = Vec::new();
                            self.flatten(item, &mut flat)?;
                            sub.push(flat);
                        }
                        for flat in sub.into_iter().rev() {
                            merge.extend(flat);
                        }
                    }
                    other => {
                        return Err(err_at(
                            other.span(),
                            "expected a mapping or list of mappings for merging",
                        ))
                    }
                }
            } else {
                own.push((&**k, &**v));
            }
        }
        out.extend(merge);
        out.extend(own);
        Ok(())
    }

    fn mapping(&self, node: &Node) -> Result<Value, YamlError> {
        let mut pairs = Vec::new();
        self.flatten(node, &mut pairs)?;
        let mut m = Map::new();
        for (k, v) in pairs {
            let (key, is_str) = if Self::is_value_key(k) {
                ("=".to_owned(), true)
            } else {
                let k_value = self.construct(k)?;
                let is_str = k_value.is_string();
                (key_string(k_value, k.span())?, is_str)
            };
            let value = self.construct_at(key.clone(), v)?;
            let mut key_path = self.path.borrow().clone();
            key_path.push(key.clone());
            let mut non_string = self.non_string.borrow_mut();
            if is_str {
                non_string.remove(&key_path);
            } else {
                non_string.insert(key_path);
            }
            m.insert(key, value);
        }
        Ok(Value::Object(m))
    }
}

/// How `json.dumps` writes a non-string dict key.
fn key_string(key: Value, span: Span) -> Result<String, YamlError> {
    match key {
        Value::String(s) => Ok(s),
        Value::Bool(b) => Ok(if b { "true" } else { "false" }.to_owned()),
        Value::Null => Ok("null".to_owned()),
        Value::Number(n) => Ok(pyjson::number_repr(&n)),
        Value::Array(_) | Value::Object(_) => Err(err_at(
            span,
            "while constructing a mapping found unhashable key",
        )),
    }
}

/// Parse YAML text with PyYAML `SafeLoader` + CloudFormation tag semantics.
/// An empty stream yields `Value::Null` (PyYAML returns `None`).
pub fn load(text: &str, mode: LoadMode) -> Result<Value, YamlError> {
    load_keyed(text, mode).map(|(v, _)| v)
}

/// [`load`], also returning which mapping keys were not strings in the YAML.
pub fn load_keyed(text: &str, mode: LoadMode) -> Result<(Value, NonStringKeys), YamlError> {
    crate::pyyaml::check(text).map_err(YamlError::PyYaml)?;
    let mut text = std::borrow::Cow::Borrowed(text);
    loop {
        match load_once(&text, mode) {
            Err((e, Some(quote))) => match join_surrogate_escapes(&text, quote) {
                Some(fixed) => text = std::borrow::Cow::Owned(fixed),
                None => return Err(e),
            },
            r => return r.map_err(|(e, _)| e),
        }
    }
}

fn load_once(
    text: &str,
    mode: LoadMode,
) -> Result<(Value, NonStringKeys), (YamlError, Option<usize>)> {
    let mut composer = Composer {
        parser: Parser::new_from_str(text),
        anchors: Default::default(),
        depth: 0,
        bad_escape: None,
    };
    let root = match composer.document() {
        Ok(Some(root)) => root,
        Ok(None) => return Ok((Value::Null, NonStringKeys::default())),
        Err(e) => return Err((e, composer.bad_escape)),
    };
    let c = Constructor {
        mode,
        path: Default::default(),
        non_string: Default::default(),
    };
    let v = c.construct(&root).map_err(|e| (e, None))?;
    Ok((v, NonStringKeys(c.non_string.into_inner())))
}

/// `json.dump` (default `ensure_ascii`) writes a character beyond U+FFFF as a UTF-16
/// surrogate pair (`"\ud83d\ude00"`), which the YAML scanner rejects as an escape. Rewrite
/// the pairs inside the double-quoted scalar starting at character `quote` as one
/// `\UXXXXXXXX` escape, as `json.loads` (sam-cli's first try) decodes them. `None` when the
/// scalar has no such pair (a lone surrogate stays an error).
// shortcut: PyYAML (samtranslator's own `yaml_parse`) keeps the two lone surrogates,
// which a Rust `String` cannot hold, so a swagger body hash over such a string differs
// from that loader's (not from sam-cli's, whose `json.loads` joins them).
fn join_surrogate_escapes(text: &str, quote: usize) -> Option<String> {
    let start = text.char_indices().nth(quote).map(|(i, _)| i)?;
    if !text[start..].starts_with('"') {
        return None;
    }
    let hex4 = |s: &str| {
        let h = s.get(2..6)?;
        (s.starts_with("\\u") && h.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| u32::from_str_radix(h, 16).ok())
            .flatten()
    };
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..=start]);
    let mut i = start + 1;
    let mut joined = false;
    while let Some(c) = text[i..].chars().next() {
        let rest = &text[i..];
        match c {
            '"' => break,
            '\\' => {
                let hi = hex4(rest).filter(|h| (0xD800..0xDC00).contains(h));
                let lo = rest
                    .get(6..)
                    .and_then(hex4)
                    .filter(|l| (0xDC00..0xE000).contains(l));
                if let (Some(hi), Some(lo)) = (hi, lo) {
                    let cp = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                    out.push_str(&format!("\\U{cp:08X}"));
                    i += 12;
                    joined = true;
                } else {
                    // Any other escape: copy the backslash and the escaped character.
                    let next = rest[1..].chars().next().map_or(0, char::len_utf8);
                    out.push_str(&rest[..1 + next]);
                    i += 1 + next;
                }
            }
            c => {
                out.push(c);
                i += c.len_utf8();
            }
        }
    }
    out.push_str(&text[i..]);
    joined.then_some(out)
}

/// Parse a template the way the named upstream loader does. In [`LoadMode::Cli`] the text
/// is tried as JSON first with Python `json.loads`'s grammar
/// (`samcli.yamlhelper.yaml_parse`), then as YAML; the PyYAML check only sees text that
/// `json.loads` refused.
pub fn load_template(text: &str, mode: LoadMode) -> Result<Value, YamlError> {
    if mode == LoadMode::Cli {
        if let Ok(v) = pyjson::loads(text) {
            return Ok(v);
        }
    }
    load(text, mode)
}

// ---------------------------------------------------------------------------------------
// Emitter.

/// Write a value as block-style YAML that [`load`] (and PyYAML) read back to the same
/// value. Like upstream `yaml_dump` (`default_flow_style=False`, no aliases, keys in
/// document order, strings starting with `0` single-quoted), intrinsics are written in
/// their long form. Byte-identical PyYAML output (line folding at 80 columns, its exact
/// quoting choices) is not a goal.
pub fn to_yaml_string(value: &Value) -> String {
    let mut out = String::new();
    match value {
        Value::Object(m) if !m.is_empty() => emit_map(m, 0, &mut out),
        Value::Array(a) if !a.is_empty() => emit_seq(a, 0, &mut out),
        scalar => {
            out.push_str(&scalar_text(scalar));
            out.push('\n');
        }
    }
    out
}

fn indent(out: &mut String, n: usize) {
    out.extend(std::iter::repeat_n(' ', n));
}

fn emit_map(m: &Map<String, Value>, ind: usize, out: &mut String) {
    for (i, (k, v)) in m.iter().enumerate() {
        if i > 0 {
            indent(out, ind);
        }
        out.push_str(&string_text(k));
        out.push(':');
        match v {
            Value::Object(c) if !c.is_empty() => {
                out.push('\n');
                indent(out, ind + 2);
                emit_map(c, ind + 2, out);
            }
            Value::Array(a) if !a.is_empty() => {
                // PyYAML writes sequences inside mappings without extra indentation.
                out.push('\n');
                indent(out, ind);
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
    for (i, v) in a.iter().enumerate() {
        if i > 0 {
            indent(out, ind);
        }
        out.push_str("- ");
        match v {
            Value::Object(c) if !c.is_empty() => emit_map(c, ind + 2, out),
            Value::Array(c) if !c.is_empty() => emit_seq(c, ind + 2, out),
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
        Value::Number(n) => yaml_number(n),
        Value::String(s) => string_text(s),
        Value::Array(_) => "[]".into(),
        Value::Object(_) => "{}".into(),
    }
}

/// PyYAML `represent_float`: `repr()`, plus `.0` before an exponent so YAML 1.1 still
/// reads a float.
fn yaml_number(n: &Number) -> String {
    let s = pyjson::number_repr(n);
    if n.is_f64() && !s.contains('.') && s.contains('e') {
        s.replacen('e', ".0e", 1)
    } else {
        s
    }
}

fn plain_ok(s: &str) -> bool {
    let Some(first) = s.chars().next() else {
        return false;
    };
    let last = s.chars().last().unwrap_or(first);
    if first.is_whitespace() || last.is_whitespace() || last == ':' {
        return false;
    }
    // Indicators that cannot start a plain scalar; `0` is quoted like upstream yaml_dump
    // (account IDs must stay strings).
    if "-?:,[]{}#&*!|>'\"%@`0".contains(first) {
        return false;
    }
    if s.contains(": ") || s.contains(" #") || s.contains(" :") {
        return false;
    }
    if s.chars()
        .any(|c| c.is_control() || matches!(c, '\u{feff}' | '\u{2028}' | '\u{2029}' | '\u{85}'))
    {
        return false;
    }
    plain_is_string(s)
}

fn string_text(s: &str) -> String {
    if plain_ok(s) {
        return s.to_owned();
    }
    if s.chars()
        .any(|c| c.is_control() || !c.is_ascii() && !printable(c))
    {
        double_quoted(s)
    } else {
        format!("'{}'", s.replace('\'', "''"))
    }
}

fn printable(c: char) -> bool {
    // YAML printable set (what PyYAML accepts unescaped).
    !matches!(c, '\u{85}' | '\u{2028}' | '\u{2029}' | '\u{feff}')
        && (matches!(c, '\u{a0}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..))
}

fn double_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_ascii() && !c.is_control() => out.push(c),
            c if !c.is_ascii() && printable(c) => out.push(c),
            c if (c as u32) <= 0xff => out.push_str(&format!("\\x{:02x}", c as u32)),
            c if (c as u32) <= 0xffff => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push_str(&format!("\\U{:08x}", c as u32)),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `json.dumps({"a😀": ["é😀x", "\\ud83d"]})` with the default `ensure_ascii`, and a
    /// plain scalar whose backslashes are literal text.
    #[test]
    fn json_surrogate_pair_escapes_load_as_one_character() {
        let text = r#"{"a\ud83d\ude00": ["\u00e9\ud83d\ude00x", "\\ud83d"], "b": [a\ud83d\ude00]}"#;
        let v = load(text, LoadMode::Translator).unwrap();
        assert_eq!(
            v,
            json!({"a\u{1f600}": ["\u{e9}\u{1f600}x", "\\ud83d"], "b": ["a\\ud83d\\ude00"]})
        );
        // A lone surrogate is still an error.
        assert!(load(r#"{"a": "\ud83d"}"#, LoadMode::Translator).is_err());
    }

    fn t(s: &str) -> Value {
        load(s, LoadMode::Translator).unwrap()
    }

    #[test]
    fn non_string_keys_are_reported_by_path() {
        let (v, keys) = load_keyed(
            "Resources:\n  0:\n    Type: X\n  '1': {}\n  A: {}\nL:\n- true: !Sub\n    x: 1\n    2.5: y\n",
            LoadMode::Translator,
        )
        .unwrap();
        assert_eq!(v["Resources"]["0"]["Type"], json!("X"));
        assert!(keys.contains(&["Resources", "0"]));
        assert!(!keys.contains(&["Resources", "1"]));
        assert!(!keys.contains(&["Resources", "A"]));
        assert!(!keys.contains(&["Resources"]));
        assert!(keys.contains(&["L", "0", "true"]));
        assert!(keys.contains(&["L", "0", "true", "Fn::Sub", "2.5"]));
        assert!(!keys.contains(&["L", "0", "true", "Fn::Sub", "x"]));
        // A later string key replaces an earlier non-string one that renders alike.
        let (_, keys) = load_keyed("0: a\n'0': b\n", LoadMode::Translator).unwrap();
        assert!(keys.is_empty());
    }

    #[test]
    fn yaml11_scalars() {
        let v = t(
            "a: yes\nb: Off\nc: 0777\nd: 0x1F\ne: 0b101\nf: 1_000\ng: 1:30\nh: 1.5\ni: 1e5\n\
                   j: ~\nk:\nl: '1'\nm: 1.0e+3\nn: .5\no: -0\np: 190:20:30.15\nq: +12\nr: 08\n",
        );
        assert_eq!(
            v,
            json!({"a": true, "b": false, "c": 511, "d": 31, "e": 5, "f": 1000, "g": 90,
                   "h": 1.5, "i": "1e5", "j": null, "k": null, "l": "1", "m": 1000.0, "n": 0.5,
                   "o": 0, "p": 685230.15, "q": 12, "r": "08"})
        );
    }

    #[test]
    fn cfn_short_tags() {
        let v = t("A: !Ref X\nB: !GetAtt R.Arn.Sub\nC: !Sub [\"${a}\", {a: 1}]\nD: !If [C, !Ref A, !Ref AWS::NoValue]\n\
                   E: !Condition C\nF: !GetAtt [R, Arn]\nG: !Ref 123\nH: !Base64 {Ref: x}\n");
        assert_eq!(
            v,
            json!({"A": {"Ref": "X"}, "B": {"Fn::GetAtt": ["R", "Arn.Sub"]},
                   "C": {"Fn::Sub": ["${a}", {"a": 1}]},
                   "D": {"Fn::If": ["C", {"Ref": "A"}, {"Ref": "AWS::NoValue"}]},
                   "E": {"Condition": "C"}, "F": {"Fn::GetAtt": ["R", "Arn"]}, "G": {"Ref": "123"},
                   "H": {"Fn::Base64": {"Ref": "x"}}})
        );
    }

    #[test]
    fn timestamps_by_mode() {
        let src = "a: 2010-09-09\nb: 2001-12-14t21:59:43.10-05:00\nc: 2001-12-14 21:59:43Z\n";
        assert_eq!(
            t(src),
            json!({"a": "2010-09-09", "b": "2001-12-14 21:59:43.100000-05:00",
                   "c": "2001-12-14 21:59:43+00:00"})
        );
        assert_eq!(
            load(src, LoadMode::Cli).unwrap(),
            json!({"a": "2010-09-09", "b": "2001-12-14t21:59:43.10-05:00", "c": "2001-12-14 21:59:43Z"})
        );
    }

    #[test]
    fn merge_keys_and_aliases() {
        let v = t(
            "base: &b {x: 1, y: 2}\nother: &o {y: 3, z: 4}\nm:\n  <<: [*b, *o]\n  x: 9\nn: *b\n",
        );
        assert_eq!(v["m"], json!({"y": 2, "z": 4, "x": 9}));
        assert_eq!(
            serde_json::to_string(&v["m"]).unwrap(),
            r#"{"y":2,"z":4,"x":9}"#
        );
        assert_eq!(v["n"], json!({"x": 1, "y": 2}));
    }

    #[test]
    fn keys_like_json_dumps() {
        let v = t("200: a\ntrue: b\n~: c\n1.5: d\n");
        assert_eq!(
            serde_json::to_string(&v).unwrap(),
            r#"{"200":"a","true":"b","null":"c","1.5":"d"}"#
        );
    }

    #[test]
    fn duplicate_key_keeps_first_position_last_value() {
        assert_eq!(
            serde_json::to_string(&t("a: 1\nb: 2\na: 3\n")).unwrap(),
            r#"{"a":3,"b":2}"#
        );
    }

    #[test]
    fn errors() {
        assert!(load("a: .inf\n", LoadMode::Translator).is_err());
        assert!(load("--- 1\n--- 2\n", LoadMode::Translator).is_err());
        assert!(load("a: !!binary aGVsbG8=\n", LoadMode::Translator).is_err());
        assert!(load("a: [\n", LoadMode::Translator).is_err());
        assert_eq!(t(""), Value::Null);
    }

    #[test]
    fn cli_mode_tries_json_first() {
        let v = load_template(r#"{"b": 1, "a": "2010-09-09"}"#, LoadMode::Cli).unwrap();
        assert_eq!(
            serde_json::to_string(&v).unwrap(),
            r#"{"b":1,"a":"2010-09-09"}"#
        );
    }

    #[test]
    fn emitter_round_trips() {
        let v = json!({
            "s": ["yes", "0123", "1.5", "", " lead", "a: b", "x #y", "multi\nline", "q'uote",
                  "${AWS::Region}", "null", "-dash", "ünï", "tab\there", "2010-09-09", "<<", "="],
            "n": [1, -2, 1.5, 1e-5, 1e16, 0.0],
            "b": [true, false, null],
            "e": {}, "l": [], "nested": [{"a": [1, [2, 3]], "b": {"c": {}}}],
            "Fn": {"Fn::GetAtt": ["A", "B"]}
        });
        let y = to_yaml_string(&v);
        let back = t(&y);
        assert_eq!(
            serde_json::to_string(&back).unwrap(),
            serde_json::to_string(&v).unwrap(),
            "{y}"
        );
    }
}
