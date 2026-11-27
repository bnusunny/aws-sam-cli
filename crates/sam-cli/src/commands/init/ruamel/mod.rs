//! Byte-exact emulation of the `ruamel.yaml` 0.19.1 round trip that sam-cli's template
//! modifiers do (`YAML()` defaults, `NonAliasingRTRepresenter`): `load` builds
//! `CommentedMap` / `CommentedSeq` data carrying ruamel's comment attachment, `dump`
//! re-emits it (block style, indent 2, width 80; the document's `%YAML` / `%TAG`
//! directives kept, YAML 1.2 rules unless it says 1.1).
//!
//! Each stage is a port of the matching ruamel module (reader + `RoundTripScanner`,
//! `RoundTripParser`, `Composer`, `RoundTripConstructor`, `RoundTripRepresenter`,
//! `Serializer`, `RoundTripEmitter`): anchors (dumped on scalars, dropped on
//! collections, aliases expanded), merge keys, non-string and collection keys, `!!` /
//! local / verbatim / named tags, int / float / timestamp forms, `!!binary`, `!!set`,
//! `!!omap`, `!!pairs`, comments after a block scalar indicator. Corpus:
//! `tests/w3b-ruamel` (recorded from samcli 1.174.1 with ruamel.yaml 0.19.1).
//!
//! [`pyyaml_check`] runs the same scanner/parser with PyYAML 6's YAML 1.1 rules and
//! walks the result as samcli's `SafeLoader` would, for the modifiers' `parse_yaml_file`
//! sanity check of the written file.

mod comments;
mod constructor;
mod emitter;
mod num;
mod parser;
mod pyyaml;
mod represent;
mod scanner;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::LazyLock;

use regex::Regex;

pub use comments::{clist, ct, toklist, CList, Ct, Slot, TokList};
pub use constructor::b64_decode;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Reader(String),
    Scanner(String),
    Parser(String),
    Composer(String),
    Constructor(String),
    /// Python's `NotImplementedError` (ruamel's comment-overlap guard).
    NotImplemented(String),
    /// A Python exception in the modifier code itself (`AttributeError`, `KeyError`, ...).
    Python(String),
}

/// Lone surrogates (`"\uD800"` in a double-quoted scalar) cannot live in a Rust `char`;
/// they are carried as U+10F800..U+10FFFF and written back as `\uDXXX`.
/// shortcut: a real character of that plane-16 private-use block in a template would be
/// escaped too; upgrade to a code-unit string type if one ever shows up.
pub(crate) const SURROGATE_BASE: u32 = 0x10F800;

/// The surrogate a stand-in character carries.
pub(crate) fn surrogate(c: char) -> Option<u32> {
    let c = c as u32;
    (SURROGATE_BASE..=0x10FFFF)
        .contains(&c)
        .then(|| 0xD800 + c - SURROGATE_BASE)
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
    /// The Python exception class.
    pub fn class(&self) -> &'static str {
        match self {
            Error::Reader(_) => "ReaderError",
            Error::Scanner(_) => "ScannerError",
            Error::Parser(_) => "ParserError",
            Error::Composer(_) => "ComposerError",
            Error::Constructor(_) => "ConstructorError",
            Error::NotImplemented(_) => "NotImplementedError",
            Error::Python(m) => {
                let n = m.split(':').next().unwrap_or("");
                [
                    "AttributeError",
                    "TypeError",
                    "KeyError",
                    "IndexError",
                    "AssertionError",
                    "EmitterError",
                    "ValueError",
                    "DuplicateKeyError",
                    "RecursionError",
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
            Error::Python(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for Error {}

/// `ruamel.yaml.tag.Tag` (round-trip mode).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub handle: Option<String>,
    pub suffix: String,
    /// `handles[handle]`: the prefix the document's tag handles give `handle` (`None`
    /// for an undefined handle, or no handle).
    pub prefix: Option<String>,
}

impl Tag {
    pub fn core(name: &str) -> Tag {
        Tag::plain(format!("tag:yaml.org,2002:{name}"))
    }
    /// `Tag(suffix=...)`: no handle.
    pub fn plain(suffix: String) -> Tag {
        Tag {
            handle: None,
            suffix,
            prefix: None,
        }
    }
    /// `str(tag)` (`trval`): the handle's prefix plus the %-decoded suffix.
    pub fn trval(&self) -> String {
        let suffix = uri_decoded(&self.suffix);
        match self.handle.as_deref() {
            None => suffix,
            Some(h) => {
                let p = self.prefix.clone().unwrap_or_else(|| match h {
                    "!!" => "tag:yaml.org,2002:".into(),
                    _ => h.to_owned(),
                });
                format!("{p}{suffix}")
            }
        }
    }
}

/// `Tag.uri_decoded_suffix`: each `%XX` becomes `chr(0xXX)`.
fn uri_decoded(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() + 1 && s.is_char_boundary(i + 1) {
            if let Some(v) = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                out.push(char::from(v));
                i += 3;
                continue;
            }
        }
        let c = s[i..].chars().next().expect("char");
        out.push(c);
        i += c.len_utf8();
    }
    out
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

/// A mapping key: any hashable value, compared as Python dict keys are (`1 == 1.0 ==
/// True`, a `PlainScalarString` equals its `str`, a `TaggedScalar` only itself).
pub type Key = Data;

/// Which ruamel mapping type a [`CMap`] is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MapKind {
    #[default]
    Map,
    /// `CommentedOrderedMap` (`!!omap`).
    Omap,
    /// `CommentedSet` (`!!set`): every value is `None`.
    Set,
}

/// `MergeValue`: the `<<` of a mapping.
#[derive(Debug, Clone)]
pub struct Merge {
    pub maps: Vec<MapRef>,
    /// The `[*a, *b]` sequence when `<<` held one.
    pub sequence: Option<SeqRef>,
    /// `merge_pos`: where `<<` stood among the mapping's own keys.
    pub pos: usize,
}

/// A `CommentedMap` (or, with `plain`, a Python `dict` the modifiers create).
#[derive(Debug, Default)]
pub struct CMap {
    /// The ordereddict: own keys, then the keys merged in by `<<`.
    pub items: Vec<(Key, Data)>,
    pub ca: Option<Rc<RefCell<Ca<Key>>>>,
    /// `fa.flow_style()`.
    pub flow: Option<bool>,
    pub tag: Option<Tag>,
    pub plain: bool,
    pub kind: MapKind,
    pub merge: Option<Merge>,
    /// Keys present only through the merge (not in `_ok`).
    pub merged: Vec<Key>,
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
    /// `__setitem__`: replaces in place, else appends; the key becomes an own key.
    pub fn insert(&mut self, key: &str, value: Data) {
        self.merged.retain(|k| !k.is_str(key));
        match self.items.iter_mut().find(|(k, _)| k.is_str(key)) {
            Some((_, v)) => *v = value,
            None => self.items.push((Data::Str(key.to_owned()), value)),
        }
    }
    /// `non_merged_items()`.
    pub fn own_items(&self) -> impl Iterator<Item = &(Key, Data)> {
        self.items
            .iter()
            .filter(|(k, _)| !self.merged.iter().any(|m| m == k))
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

/// Which `int` type the constructor made (how the representer writes it back).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntKind {
    /// `int`.
    Plain,
    /// `ScalarInt`.
    Dec,
    Bin,
    Oct,
    Hex,
    HexCaps,
}

/// An `int` (`ScalarInt`, `HexInt`, `OctalInt`, ... keep their width and underscores).
#[derive(Debug)]
pub struct PyInt {
    pub kind: IntKind,
    /// `_width`.
    pub width: Option<usize>,
    /// `_underscore`: `[group, leading, trailing]`.
    pub underscore: Option<(usize, bool, bool)>,
    pub value: num::Big,
}

/// A `ScalarFloat` (or `float` for `.inf` / `.nan` / sexagesimal).
#[derive(Debug)]
pub struct PyFloat {
    /// What ruamel writes back.
    pub text: String,
    pub value: f64,
    /// A plain `float` (`represent_float`, which adds `.0` before a dotless exponent
    /// under YAML 1.1); a `ScalarFloat` keeps its text.
    pub plain: bool,
}

/// A scalar loaded with an anchor (`PlainScalarString(anchor=...)`, `ScalarInt`,
/// `ScalarBoolean`, ... with `always_dump`): the anchor is written on every dump.
#[derive(Debug)]
pub struct Anchored {
    pub anchor: String,
    pub value: Data,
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
    Int(Rc<PyInt>),
    Float(Rc<PyFloat>),
    Bool(bool),
    Null,
    /// `datetime.date`, ISO format.
    Date(String),
    /// `datetime.datetime` / `TimeStamp`, as ruamel writes it back.
    Timestamp(String),
    /// `bytes` (`!!binary`).
    Binary(Rc<Vec<u8>>),
    Tagged(Rc<Tagged>),
    Anchored(Rc<Anchored>),
}

impl PartialEq for Data {
    /// Python `==` as dict keys use it (hashable values only; collections by identity).
    fn eq(&self, other: &Data) -> bool {
        use Data::*;
        match (self, other) {
            (Anchored(a), b) => a.value == *b,
            (a, Anchored(b)) => *a == b.value,
            (Map(a), Map(b)) => Rc::ptr_eq(a, b),
            (Seq(a), Seq(b)) => Rc::ptr_eq(a, b),
            (Tagged(a), Tagged(b)) => Rc::ptr_eq(a, b),
            (Null, Null) => true,
            (Date(a), Date(b)) | (Timestamp(a), Timestamp(b)) => a == b,
            (Binary(a), Binary(b)) => a == b,
            (a, b) if a.str_value().is_some() || b.str_value().is_some() => {
                a.str_value().is_some() && a.str_value() == b.str_value()
            }
            (a, b) => match (a.num_value(), b.num_value()) {
                (Some(x), Some(y)) => x.eq(&y),
                _ => false,
            },
        }
    }
}

impl Data {
    pub fn float(text: String, value: f64, plain: bool) -> Data {
        Data::Float(Rc::new(PyFloat { text, value, plain }))
    }
    /// The `str` value of a string type.
    pub fn str_value(&self) -> Option<&str> {
        match self {
            Data::Str(s) => Some(s),
            Data::Block(b) => Some(&b.value),
            Data::Anchored(a) => a.value.str_value(),
            _ => None,
        }
    }
    fn num_value(&self) -> Option<num::Num> {
        match self {
            Data::Int(i) => Some(num::Num::Int(i.value.clone())),
            Data::Float(f) => Some(num::Num::Float(f.value)),
            Data::Bool(b) => Some(num::Num::Int(num::Big::from_u64(*b as u64))),
            Data::Anchored(a) => a.value.num_value(),
            _ => None,
        }
    }
    /// `== key` for a `str` key.
    pub fn is_str(&self, key: &str) -> bool {
        self.str_value() == Some(key)
    }
    /// The value under an anchor.
    pub fn inner(&self) -> &Data {
        match self {
            Data::Anchored(a) => &a.value,
            d => d,
        }
    }
    pub fn kind_name(&self) -> &'static str {
        match self {
            Data::Map(m) if m.borrow().plain => "dict",
            Data::Map(m) => match m.borrow().kind {
                MapKind::Map => "CommentedMap",
                MapKind::Omap => "CommentedOrderedMap",
                MapKind::Set => "CommentedSet",
            },
            Data::Seq(_) => "CommentedSeq",
            Data::Str(_) => "str",
            Data::Block(b) if b.literal => "LiteralScalarString",
            Data::Block(_) => "FoldedScalarString",
            Data::Int(_) => "int",
            Data::Float(_) => "ScalarFloat",
            Data::Bool(_) => "bool",
            Data::Null => "NoneType",
            Data::Date(_) => "date",
            Data::Timestamp(_) => "datetime",
            Data::Binary(_) => "bytes",
            Data::Tagged(_) => "TaggedScalar",
            Data::Anchored(a) => match &a.value {
                Data::Str(_) => "PlainScalarString",
                Data::Int(_) => "ScalarInt",
                Data::Bool(_) => "ScalarBoolean",
                other => other.kind_name(),
            },
        }
    }
    /// Python truthiness.
    pub fn truthy(&self) -> bool {
        match self {
            Data::Map(m) => !m.borrow().items.is_empty(),
            Data::Seq(s) => !s.borrow().items.is_empty(),
            Data::Str(s) => !s.is_empty(),
            Data::Block(b) => !b.value.is_empty(),
            Data::Int(i) => !i.value.is_zero(),
            Data::Float(f) => f.value != 0.0,
            Data::Bool(b) => *b,
            Data::Null => false,
            Data::Binary(b) => !b.is_empty(),
            Data::Date(_) | Data::Timestamp(_) | Data::Tagged(_) => true,
            Data::Anchored(a) => a.value.truthy(),
        }
    }
    pub fn new_map(items: Vec<(&str, Data)>, plain: bool) -> Data {
        Data::Map(Rc::new(RefCell::new(CMap {
            items: items
                .into_iter()
                .map(|(k, v)| (Data::Str(k.to_owned()), v))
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
static R_BOOL11: LazyLock<Regex> = LazyLock::new(|| {
    re("y|Y|yes|Yes|YES|n|N|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF")
});
static R_FLOAT11: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+]?[0-9]+)?|[-+]?(?:[0-9][0-9_]*)(?:[eE][-+]?[0-9]+)|\.[0-9_]+(?:[eE][-+][0-9]+)?|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN)",
    )
});
static R_INT11: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"[-+]?0b[0-1_]+|[-+]?0?[0-7_]+|[-+]?(?:0|[1-9][0-9_]*)|[-+]?0x[0-9a-fA-F_]+|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+",
    )
});
static R_VALUE: LazyLock<Regex> = LazyLock::new(|| re("="));
static R_YAML: LazyLock<Regex> = LazyLock::new(|| re(r"!|&|\*"));

/// `VersionedResolver.resolve(ScalarNode, value, (implicit, ...))` for YAML 1.2.
pub fn resolve(value: &str, implicit: bool) -> Tag {
    resolve_v(value, implicit, false)
}

/// [`resolve`] for YAML 1.1 (`v11`) or 1.2.
pub fn resolve_v(value: &str, implicit: bool, v11: bool) -> Tag {
    if implicit {
        let first = value.chars().next();
        let (b, f, i): (&LazyLock<Regex>, &LazyLock<Regex>, &LazyLock<Regex>) = if v11 {
            (&R_BOOL11, &R_FLOAT11, &R_INT11)
        } else {
            (&R_BOOL, &R_FLOAT, &R_INT)
        };
        let candidates: &[(&LazyLock<Regex>, &str, &str)] = &[
            (b, "bool", if v11 { "yYnNtTfFoO" } else { "tTfF" }),
            (f, "float", "-+0123456789."),
            (i, "int", "-+0123456789"),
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

/// What `YAML()` keeps from the load for its dump: `version` (a `%YAML` directive) and
/// `tags` (the `%TAG` handles).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocInfo {
    pub version: Option<(String, String)>,
    pub tags: Vec<(String, String)>,
}

impl DocInfo {
    /// The YAML version the dump resolves and writes with (1.2 without a directive).
    pub fn version_tuple(&self) -> (u32, u32) {
        match &self.version {
            Some((a, b)) => (a.parse().unwrap_or(1), b.parse().unwrap_or(2)),
            None => (1, 2),
        }
    }
}

/// `YAML().load(text)`.
pub fn load(text: &str) -> Result<(Data, DocInfo), Error> {
    let mut p = parser::Parser::new(text, false)?;
    let node = constructor::compose(&mut p)?;
    let version = p.scanner.processing_version();
    let info = DocInfo {
        version: p.version.clone(),
        tags: p.tags.clone(),
    };
    let data = match node {
        Some(node) => constructor::construct(&node, version)?,
        None => Data::Null,
    };
    Ok((data, info))
}

/// `YAML().dump(data, stream)` with `NonAliasingRTRepresenter`. Dumping mutates the
/// data's comment lists the way ruamel does (a second dump of the same data is what
/// sam-cli writes when its sanity check fails).
pub fn dump(data: &Data, info: &DocInfo) -> Result<String, Error> {
    let events = represent::serialize(data, info)?;
    emitter::emit(events, info)
}

/// Outcome of samcli's `parse_yaml_file` on modifier output.
#[derive(Debug, PartialEq, Eq)]
pub enum Check {
    Ok,
    /// `yaml.parser.ParserError` (caught by the modifiers: warning, file rewritten).
    ParserError(String),
}

/// samcli's `parse_yaml_file` on `text` (PyYAML 6 `SafeLoader`, YAML 1.1). Only a
/// `ParserError` is caught by the modifiers; anything else is returned as `Err`.
pub fn pyyaml_check(text: &str) -> Result<Check, Error> {
    let mut p = parser::Parser::new(text, true)?;
    match pyyaml::safe_load(&mut p) {
        Ok(()) => Ok(Check::Ok),
        Err(Error::Parser(m)) => Ok(Check::ParserError(m)),
        Err(e) => Err(e),
    }
}
