//! Byte-exact emulation of the `ruamel.yaml` 0.19.1 round trip that sam-cli's template
//! modifiers do (`YAML()` defaults, `NonAliasingRTRepresenter`): `load` builds
//! `CommentedMap` / `CommentedSeq` data carrying ruamel's comment attachment, `dump`
//! re-emits it (block style, indent 2, width 80, YAML 1.2 resolver).
//!
//! Each stage is a port of the matching ruamel module (reader + `RoundTripScanner`,
//! `RoundTripParser`, `Composer`, `RoundTripConstructor`, `RoundTripRepresenter`,
//! `Serializer`, `RoundTripEmitter`), restricted to what CloudFormation templates use.
//! Constructs outside that subset (anchors/aliases, directives and document markers,
//! complex or non-string keys, floats, `!!` tags, merge keys, ...) are refused with
//! [`Error::Unsupported`] rather than approximated.
//!
//! [`pyyaml_check`] runs the same scanner/parser with PyYAML 6's YAML 1.1 rules, for the
//! modifiers' `parse_yaml_file` sanity check of the written file.

mod comments;
mod constructor;
mod emitter;
mod parser;
mod represent;
mod scanner;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::LazyLock;

use regex::Regex;

pub use comments::{clist, ct, toklist, CList, Ct, Slot, TokList};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Reader(String),
    Scanner(String),
    Parser(String),
    Composer(String),
    Constructor(String),
    /// Python's `NotImplementedError` (ruamel's comment-overlap guard).
    NotImplemented(String),
    /// Valid YAML outside the emulated subset.
    Unsupported(String),
    /// A Python exception in the modifier code itself (`AttributeError`, `KeyError`, ...).
    Python(String),
}

/// Stands for the stream name in a marked error until [`Error::with_name`] fills it in.
pub(crate) const NAME_SLOT: &str = "\u{1}stream-name\u{1}";

impl Error {
    /// The error with its stream name: the file path ruamel was given, or
    /// `<unicode string>` for text.
    pub fn with_name(self, name: &str) -> Error {
        let f = |m: String| m.replace(NAME_SLOT, name);
        match self {
            Error::Reader(m) => Error::Reader(f(m)),
            Error::Scanner(m) => Error::Scanner(f(m)),
            Error::Parser(m) => Error::Parser(f(m)),
            Error::Composer(m) => Error::Composer(f(m)),
            Error::Constructor(m) => Error::Constructor(f(m)),
            other => other,
        }
    }
    pub fn unsupported(what: impl Into<String>) -> Error {
        Error::Unsupported(what.into())
    }
    /// The Python exception class (`NotImplemented` for a refused construct).
    pub fn class(&self) -> &'static str {
        match self {
            Error::Reader(_) => "ReaderError",
            Error::Scanner(_) => "ScannerError",
            Error::Parser(_) => "ParserError",
            Error::Composer(_) => "ComposerError",
            Error::Constructor(_) => "ConstructorError",
            Error::NotImplemented(_) => "NotImplementedError",
            Error::Unsupported(_) => "NotImplemented",
            Error::Python(m) => {
                let n = m.split(':').next().unwrap_or("");
                [
                    "AttributeError",
                    "TypeError",
                    "KeyError",
                    "IndexError",
                    "AssertionError",
                    "EmitterError",
                ]
                .into_iter()
                .find(|c| *c == n)
                .unwrap_or("Exception")
            }
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Reader(m) => write!(f, "ReaderError: {m}"),
            Error::Scanner(m) => write!(f, "ScannerError: {m}"),
            Error::Parser(m) => write!(f, "ParserError: {m}"),
            Error::Composer(m) => write!(f, "ComposerError: {m}"),
            Error::Constructor(m) => write!(f, "ConstructorError: {m}"),
            Error::NotImplemented(m) => write!(f, "NotImplementedError: {m}"),
            Error::Unsupported(m) => write!(
                f,
                "not implemented yet in sam-rs: the template uses {m}, which the ruamel.yaml round-trip emulation does not support"
            ),
            Error::Python(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for Error {}

/// `ruamel.yaml.tag.Tag` (round-trip mode, default tag handles).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub handle: Option<String>,
    pub suffix: String,
}

impl Tag {
    pub fn core(name: &str) -> Tag {
        Tag {
            handle: None,
            suffix: format!("tag:yaml.org,2002:{name}"),
        }
    }
    /// `str(tag)`.
    pub fn trval(&self) -> String {
        match self.handle.as_deref() {
            None => self.suffix.clone(),
            Some("!") => format!("!{}", self.suffix),
            Some("!!") => format!("tag:yaml.org,2002:{}", self.suffix),
            Some(h) => format!("{h}{}", self.suffix),
        }
    }
}

/// `CommentedBase.ca`: `comment` (`[post, pre, ...]`), `items` (per key or index:
/// `[post_key, pre_key, post_value, pre_value]`), `end`.
#[derive(Debug)]
pub struct Ca<K> {
    pub comment: Option<CList>,
    pub items: Vec<(K, CList)>,
    pub end: TokList,
}

impl<K> Default for Ca<K> {
    fn default() -> Self {
        Ca {
            comment: None,
            items: Vec::new(),
            end: toklist(Vec::new()),
        }
    }
}

/// A mapping key: a `str`, or an `int` (kept as ruamel writes it back; equal by value,
/// as Python dict keys are).
#[derive(Debug, Clone)]
pub enum Key {
    Str(String),
    Int(String),
}

impl Key {
    pub fn text(&self) -> &str {
        match self {
            Key::Str(s) | Key::Int(s) => s,
        }
    }
    fn int_value(s: &str) -> (bool, &str) {
        let (neg, d) = match s.strip_prefix('-') {
            Some(d) => (true, d),
            None => (false, s.strip_prefix('+').unwrap_or(s)),
        };
        let d = d.trim_start_matches('0');
        (neg && !d.is_empty(), d)
    }
    pub fn is_str(&self, key: &str) -> bool {
        matches!(self, Key::Str(s) if s == key)
    }
}

impl PartialEq for Key {
    fn eq(&self, other: &Key) -> bool {
        match (self, other) {
            (Key::Str(a), Key::Str(b)) => a == b,
            (Key::Int(a), Key::Int(b)) => Key::int_value(a) == Key::int_value(b),
            _ => false,
        }
    }
}

/// A `CommentedMap` (or, with `plain`, a Python `dict` the modifiers create).
#[derive(Debug, Default)]
pub struct CMap {
    pub items: Vec<(Key, Data)>,
    pub ca: Option<Rc<RefCell<Ca<Key>>>>,
    /// `fa.flow_style()`.
    pub flow: Option<bool>,
    pub tag: Option<Tag>,
    pub plain: bool,
}

impl CMap {
    pub fn ca_mut_ptr(&mut self) -> Rc<RefCell<Ca<Key>>> {
        self.ca
            .get_or_insert_with(|| Rc::new(RefCell::new(Ca::default())))
            .clone()
    }
    pub fn get(&self, key: &str) -> Option<&Data> {
        self.items
            .iter()
            .find(|(k, _)| k.is_str(key))
            .map(|(_, v)| v)
    }
    /// `__setitem__`: replaces in place, else appends.
    pub fn insert(&mut self, key: &str, value: Data) {
        match self.items.iter_mut().find(|(k, _)| k.is_str(key)) {
            Some((_, v)) => *v = value,
            None => self.items.push((Key::Str(key.to_owned()), value)),
        }
    }
}

#[derive(Debug, Default)]
pub struct CSeq {
    pub items: Vec<Data>,
    pub ca: Option<Rc<RefCell<Ca<usize>>>>,
    pub flow: Option<bool>,
    pub tag: Option<Tag>,
}

impl CSeq {
    pub fn ca_mut_ptr(&mut self) -> Rc<RefCell<Ca<usize>>> {
        self.ca
            .get_or_insert_with(|| Rc::new(RefCell::new(Ca::default())))
            .clone()
    }
}

/// `LiteralScalarString` / `FoldedScalarString`.
#[derive(Debug)]
pub struct BlockStr {
    pub literal: bool,
    pub value: String,
    /// `fold_pos` (character indices).
    pub fold_pos: Vec<usize>,
    pub comment: Option<Ct>,
}

/// `TaggedScalar`.
#[derive(Debug)]
pub struct Tagged {
    pub tag: Tag,
    /// `Data::Str` or `Data::Block`.
    pub value: Data,
    pub style: Option<char>,
}

pub type MapRef = Rc<RefCell<CMap>>;
pub type SeqRef = Rc<RefCell<CSeq>>;

/// A loaded value.
#[derive(Debug, Clone)]
pub enum Data {
    Map(MapRef),
    Seq(SeqRef),
    Str(String),
    Block(Rc<BlockStr>),
    /// An int (`int` / `ScalarInt`), as ruamel writes it back.
    Int(String),
    /// A `ScalarFloat`, as ruamel writes it back.
    Float(String),
    Bool(bool),
    Null,
    /// `datetime.date`, ISO format.
    Date(String),
    Tagged(Rc<Tagged>),
}

impl Data {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Data::Map(m) if m.borrow().plain => "dict",
            Data::Map(_) => "CommentedMap",
            Data::Seq(_) => "CommentedSeq",
            Data::Str(_) => "str",
            Data::Block(b) if b.literal => "LiteralScalarString",
            Data::Block(_) => "FoldedScalarString",
            Data::Int(_) => "int",
            Data::Float(_) => "ScalarFloat",
            Data::Bool(_) => "bool",
            Data::Null => "NoneType",
            Data::Date(_) => "date",
            Data::Tagged(_) => "TaggedScalar",
        }
    }
    /// Python truthiness.
    pub fn truthy(&self) -> bool {
        match self {
            Data::Map(m) => !m.borrow().items.is_empty(),
            Data::Seq(s) => !s.borrow().items.is_empty(),
            Data::Str(s) => !s.is_empty(),
            Data::Block(b) => !b.value.is_empty(),
            Data::Int(s) => s.trim_start_matches(['-', '+']).bytes().any(|b| b != b'0'),
            Data::Float(s) => s.bytes().any(|b| b.is_ascii_digit() && b != b'0'),
            Data::Bool(b) => *b,
            Data::Null => false,
            Data::Date(_) | Data::Tagged(_) => true,
        }
    }
    pub fn new_map(items: Vec<(&str, Data)>, plain: bool) -> Data {
        Data::Map(Rc::new(RefCell::new(CMap {
            items: items
                .into_iter()
                .map(|(k, v)| (Key::Str(k.to_owned()), v))
                .collect(),
            plain,
            ..CMap::default()
        })))
    }
}

// ---------------------------------------------------------------------------------------
// VersionedResolver, YAML 1.2 implicit resolvers.

fn re(p: &str) -> Regex {
    // Python `re.match(...)` with a trailing `$` also matches before a final newline.
    Regex::new(&format!(r"\A(?:{p})\n?\z")).expect("resolver regex")
}

static R_BOOL: LazyLock<Regex> = LazyLock::new(|| re("true|True|TRUE|false|False|FALSE"));
static R_FLOAT: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+]?[0-9]+)?|[-+]?(?:[0-9][0-9_]*)(?:[eE][-+]?[0-9]+)|[-+]?\.[0-9_]+(?:[eE][-+][0-9]+)?|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN)",
    )
});
static R_INT: LazyLock<Regex> =
    LazyLock::new(|| re(r"[-+]?0b[0-1_]+|[-+]?0o?[0-7_]+|[-+]?[0-9_]+|[-+]?0x[0-9a-fA-F_]+"));
static R_MERGE: LazyLock<Regex> = LazyLock::new(|| re("<<"));
static R_NULL: LazyLock<Regex> = LazyLock::new(|| re("~|null|Null|NULL|"));
static R_TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]|[0-9][0-9][0-9][0-9]-[0-9][0-9]?-[0-9][0-9]?(?:[Tt]|[ \t]+)[0-9][0-9]?:[0-9][0-9]:[0-9][0-9](?:\.[0-9]*)?(?:[ \t]*(?:Z|[-+][0-9][0-9]?(?::[0-9][0-9])?))?",
    )
});
static R_VALUE: LazyLock<Regex> = LazyLock::new(|| re("="));
static R_YAML: LazyLock<Regex> = LazyLock::new(|| re(r"!|&|\*"));

/// `VersionedResolver.resolve(ScalarNode, value, (implicit, ...))` for version 1.2.
pub fn resolve(value: &str, implicit: bool) -> Tag {
    if implicit {
        let first = value.chars().next();
        let candidates: &[(&LazyLock<Regex>, &str, &str)] = &[
            (&R_BOOL, "bool", "tTfF"),
            (&R_FLOAT, "float", "-+0123456789."),
            (&R_INT, "int", "-+0123456789"),
            (&R_MERGE, "merge", "<"),
            (&R_NULL, "null", "~nN"),
            (&R_TIMESTAMP, "timestamp", "0123456789"),
            (&R_VALUE, "value", "="),
            (&R_YAML, "yaml", "!&*"),
        ];
        for (r, name, firsts) in candidates {
            let applies = match first {
                None => *name == "null",
                Some(c) => firsts.contains(c),
            };
            if applies && r.is_match(value) {
                return Tag::core(name);
            }
        }
    }
    Tag::core("str")
}

// ---------------------------------------------------------------------------------------

/// `YAML().load(text)`.
pub fn load(text: &str) -> Result<Data, Error> {
    let mut p = parser::Parser::new(text, false)?;
    match constructor::compose(&mut p)? {
        Some(mut node) => constructor::construct(&mut node),
        None => Ok(Data::Null),
    }
}

/// `YAML().dump(data, stream)` with `NonAliasingRTRepresenter`. Dumping mutates the
/// data's comment lists the way ruamel does (a second dump of the same data is what
/// sam-cli writes when its sanity check fails).
pub fn dump(data: &Data) -> Result<String, Error> {
    let events = represent::serialize(data)?;
    emitter::emit(events)
}

/// Outcome of samcli's `parse_yaml_file` on modifier output.
#[derive(Debug, PartialEq, Eq)]
pub enum Check {
    Ok,
    /// `yaml.parser.ParserError` (caught by the modifiers: warning, file rewritten).
    ParserError(String),
}

/// PyYAML 6 `SafeLoader` scan + parse of `text` (YAML 1.1). A scanner error is
/// returned as `Err` (samcli does not catch it).
pub fn pyyaml_check(text: &str) -> Result<Check, Error> {
    let mut p = parser::Parser::new(text, true)?;
    loop {
        match p.get_event() {
            Ok(e) if e.k == parser::EvK::StreamEnd => return Ok(Check::Ok),
            Ok(_) => {}
            Err(Error::Parser(m)) => return Ok(Check::ParserError(m)),
            Err(e) => return Err(e),
        }
    }
}
