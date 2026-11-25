//! Byte-exact port of `samcli.yamlhelper.yaml_dump`: PyYAML 6 `yaml.dump(data,
//! default_flow_style=False, Dumper=CfnDumper)` with sam-cli's representers (strings
//! starting with `0` are single-quoted, no aliases).
//!
//! The output template of `sam package` and the nested-stack templates it uploads are
//! written with this, and a nested stack's S3 key is the MD5 of these bytes, so the
//! emitter follows PyYAML's `Emitter` state machine exactly: indentation (`best_indent`
//! 2, indentless sequences inside mappings), scalar analysis and style choice, 80-column
//! folding of plain and quoted scalars, and `allow_unicode=False` (non-ASCII is
//! double-quoted with `\u` escapes).
//!
//! Mapping keys come out in the order of the [`serde_json::Map`]; upstream dumps
//! `OrderedDict`s in insertion order and sorts plain `dict`s, so callers build the few
//! plain dicts sam-cli creates (`{"S3Bucket", "S3Key"}`, ...) in sorted key order.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};

use sam_template::pyjson;

const BEST_WIDTH: usize = 80;
const BEST_INDENT: usize = 2;

/// `yaml_dump(value)`.
pub fn dump(value: &Value) -> String {
    let mut e = Emitter {
        out: String::new(),
        indent: None,
        indents: Vec::new(),
        column: 0,
        whitespace: true,
        indention: true,
        flow_level: 0,
    };
    e.node(
        value,
        Ctx {
            root: true,
            ..Ctx::default()
        },
    );
    // expect_document_end
    e.write_indent();
    e.out
}

#[derive(Debug, Clone, Copy, Default)]
struct Ctx {
    root: bool,
    mapping: bool,
    simple_key: bool,
}

struct Emitter {
    out: String,
    indent: Option<usize>,
    indents: Vec<Option<usize>>,
    column: usize,
    whitespace: bool,
    indention: bool,
    flow_level: usize,
}

/// A scalar as the serializer hands it to the emitter.
struct Scalar {
    text: Vec<char>,
    /// `implicit[0]`: the plain text resolves back to the node's tag.
    plain_implicit: bool,
    /// Representer style: `None` or `'` (sam-cli's `0`-prefixed strings).
    single_quote_style: bool,
}

#[derive(Debug, Clone, Copy)]
struct Analysis {
    empty: bool,
    multiline: bool,
    allow_flow_plain: bool,
    allow_block_plain: bool,
    allow_single_quoted: bool,
}

fn is_break(c: char) -> bool {
    matches!(c, '\n' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

fn is_ws_or_end(c: char) -> bool {
    matches!(
        c,
        '\0' | ' ' | '\t' | '\r' | '\n' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

fn analyze(scalar: &[char]) -> Analysis {
    if scalar.is_empty() {
        return Analysis {
            empty: true,
            multiline: false,
            allow_flow_plain: false,
            allow_block_plain: true,
            allow_single_quoted: true,
        };
    }
    let mut block_indicators = false;
    let mut flow_indicators = false;
    let mut line_breaks = false;
    let mut special_characters = false;
    let mut leading_space = false;
    let mut leading_break = false;
    let mut trailing_space = false;
    let mut trailing_break = false;
    let mut break_space = false;
    let mut space_break = false;
    let starts = |p: &str| {
        let p: Vec<char> = p.chars().collect();
        scalar.len() >= p.len() && scalar[..p.len()] == p[..]
    };
    if starts("---") || starts("...") {
        block_indicators = true;
        flow_indicators = true;
    }
    let mut preceded_by_whitespace = true;
    let mut followed_by_whitespace = scalar.len() == 1 || is_ws_or_end(scalar[1]);
    let mut previous_space = false;
    let mut previous_break = false;
    let n = scalar.len();
    for (index, &ch) in scalar.iter().enumerate() {
        if index == 0 {
            if "#,[]{}&*!|>'\"%@`".contains(ch) {
                flow_indicators = true;
                block_indicators = true;
            }
            if ch == '?' || ch == ':' {
                flow_indicators = true;
                if followed_by_whitespace {
                    block_indicators = true;
                }
            }
            if ch == '-' && followed_by_whitespace {
                flow_indicators = true;
                block_indicators = true;
            }
        } else {
            if ",?[]{}".contains(ch) {
                flow_indicators = true;
            }
            if ch == ':' {
                flow_indicators = true;
                if followed_by_whitespace {
                    block_indicators = true;
                }
            }
            if ch == '#' && preceded_by_whitespace {
                flow_indicators = true;
                block_indicators = true;
            }
        }
        if is_break(ch) {
            line_breaks = true;
        }
        if !(ch == '\n' || ('\x20'..='\x7E').contains(&ch)) {
            // allow_unicode is False: every other character is special.
            special_characters = true;
        }
        if ch == ' ' {
            if index == 0 {
                leading_space = true;
            }
            if index == n - 1 {
                trailing_space = true;
            }
            if previous_break {
                break_space = true;
            }
            previous_space = true;
            previous_break = false;
        } else if is_break(ch) {
            if index == 0 {
                leading_break = true;
            }
            if index == n - 1 {
                trailing_break = true;
            }
            if previous_space {
                space_break = true;
            }
            previous_space = false;
            previous_break = true;
        } else {
            previous_space = false;
            previous_break = false;
        }
        preceded_by_whitespace = is_ws_or_end(ch);
        followed_by_whitespace = index + 2 >= n || is_ws_or_end(scalar[index + 2]);
    }
    let mut a = Analysis {
        empty: false,
        multiline: line_breaks,
        allow_flow_plain: true,
        allow_block_plain: true,
        allow_single_quoted: true,
    };
    if leading_space || leading_break || trailing_space || trailing_break {
        a.allow_flow_plain = false;
        a.allow_block_plain = false;
    }
    if break_space {
        a.allow_flow_plain = false;
        a.allow_block_plain = false;
        a.allow_single_quoted = false;
    }
    if space_break || special_characters {
        a.allow_flow_plain = false;
        a.allow_block_plain = false;
        a.allow_single_quoted = false;
    }
    if line_breaks {
        a.allow_flow_plain = false;
        a.allow_block_plain = false;
    }
    if flow_indicators {
        a.allow_flow_plain = false;
    }
    if block_indicators {
        a.allow_block_plain = false;
    }
    a
}

/// PyYAML `Resolver` implicit resolvers: does plain `text` resolve to something other
/// than `str`?
fn resolves_to_non_str(text: &str) -> bool {
    static RES: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    let res = RES.get_or_init(|| {
        let r = |s: &str| Regex::new(s).expect("static regex");
        vec![
            (
                "yYnNtTfFoO",
                r(r"^(?:yes|Yes|YES|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF)\n?$"),
            ),
            (
                "-+0123456789.",
                r(r"^(?:[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+][0-9]+)?|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))\n?$"),
            ),
            (
                "-+0123456789",
                r(r"^(?:[-+]?0b[0-1_]+|[-+]?0[0-7_]+|[-+]?(?:0|[1-9][0-9_]*)|[-+]?0x[0-9a-fA-F_]+|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+)\n?$"),
            ),
            ("<", r(r"^(?:<<)\n?$")),
            ("~nN", r(r"^(?:~|null|Null|NULL|)\n?$")),
            (
                "0123456789",
                r(r"^(?:[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]|[0-9][0-9][0-9][0-9]-[0-9][0-9]?-[0-9][0-9]?(?:[Tt]|[ \t]+)[0-9][0-9]?:[0-9][0-9]:[0-9][0-9](?:\.[0-9]*)?(?:[ \t]*(?:Z|[-+][0-9][0-9]?(?::[0-9][0-9])?))?)\n?$"),
            ),
            ("=", r(r"^(?:=)\n?$")),
        ]
    });
    if text.is_empty() {
        // The null resolver is registered for the empty string.
        return true;
    }
    let first = text.chars().next().expect("non-empty");
    res.iter()
        .any(|(firsts, re)| firsts.contains(first) && re.is_match(text))
}

fn scalar_of(value: &Value) -> Scalar {
    let (text, implicit, single) = match value {
        Value::String(s) => (s.clone(), !resolves_to_non_str(s), s.starts_with('0')),
        Value::Bool(b) => (if *b { "true" } else { "false" }.to_string(), true, false),
        Value::Null => ("null".to_string(), true, false),
        Value::Number(n) => {
            if n.is_f64() {
                let f = n.as_f64().unwrap_or(0.0);
                let t = if f.is_nan() {
                    ".nan".to_string()
                } else if f == f64::INFINITY {
                    ".inf".to_string()
                } else if f == f64::NEG_INFINITY {
                    "-.inf".to_string()
                } else {
                    let v = pyjson::float_repr(f).to_lowercase();
                    if !v.contains('.') && v.contains('e') {
                        v.replacen('e', ".0e", 1)
                    } else {
                        v
                    }
                };
                (t, true, false)
            } else {
                (n.to_string(), true, false)
            }
        }
        _ => unreachable!("collections are not scalars"),
    };
    Scalar {
        text: text.chars().collect(),
        plain_implicit: implicit,
        single_quote_style: single,
    }
}

impl Emitter {
    fn increase_indent(&mut self, flow: bool, indentless: bool) {
        self.indents.push(self.indent);
        match self.indent {
            None => self.indent = Some(if flow { BEST_INDENT } else { 0 }),
            Some(i) if !indentless => self.indent = Some(i + BEST_INDENT),
            Some(_) => {}
        }
    }

    fn pop_indent(&mut self) {
        self.indent = self.indents.pop().flatten();
    }

    fn write(&mut self, s: &str) {
        self.out.push_str(s);
    }

    fn write_indicator(
        &mut self,
        indicator: &str,
        need_whitespace: bool,
        whitespace: bool,
        indention: bool,
    ) {
        let data = if self.whitespace || !need_whitespace {
            indicator.to_string()
        } else {
            format!(" {indicator}")
        };
        self.whitespace = whitespace;
        self.indention = self.indention && indention;
        self.column += data.chars().count();
        self.write(&data);
    }

    fn write_indent(&mut self) {
        let indent = self.indent.unwrap_or(0);
        if !self.indention || self.column > indent || (self.column == indent && !self.whitespace) {
            self.write_line_break(None);
        }
        if self.column < indent {
            self.whitespace = true;
            let pad = " ".repeat(indent - self.column);
            self.column = indent;
            self.write(&pad);
        }
    }

    fn write_line_break(&mut self, data: Option<char>) {
        self.whitespace = true;
        self.indention = true;
        self.column = 0;
        self.out.push(data.unwrap_or('\n'));
    }

    fn write_chars(&mut self, chars: &[char]) {
        self.column += chars.len();
        self.out.extend(chars.iter());
    }

    fn node(&mut self, value: &Value, ctx: Ctx) {
        match value {
            Value::Array(items) => {
                if self.flow_level > 0 || items.is_empty() {
                    self.empty_flow("[", "]");
                } else {
                    self.block_sequence(items, ctx);
                }
            }
            Value::Object(map) => {
                if self.flow_level > 0 || map.is_empty() {
                    self.empty_flow("{", "}");
                } else {
                    self.block_mapping(map);
                }
            }
            scalar => {
                let s = scalar_of(scalar);
                self.increase_indent(true, false);
                self.process_scalar(&s, ctx);
                self.pop_indent();
            }
        }
    }

    fn empty_flow(&mut self, open: &str, close: &str) {
        self.write_indicator(open, true, true, false);
        self.flow_level += 1;
        self.increase_indent(true, false);
        self.pop_indent();
        self.flow_level -= 1;
        self.write_indicator(close, false, false, false);
    }

    fn block_sequence(&mut self, items: &[Value], ctx: Ctx) {
        let indentless = ctx.mapping && !self.indention;
        self.increase_indent(false, indentless);
        for item in items {
            self.write_indent();
            self.write_indicator("-", true, false, true);
            self.node(item, Ctx::default());
        }
        self.pop_indent();
    }

    fn block_mapping(&mut self, map: &Map<String, Value>) {
        self.increase_indent(false, false);
        for (k, v) in map {
            self.write_indent();
            let key = Value::String(k.clone());
            let chars: Vec<char> = k.chars().collect();
            let a = analyze(&chars);
            // check_simple_key counts the prepared tag too: the serializer always sets
            // `tag:yaml.org,2002:str` on the key event, prepared as `!!str` (5 chars).
            let simple = 5 + chars.len() < 128 && !a.empty && !a.multiline;
            let mapping = Ctx {
                mapping: true,
                ..Ctx::default()
            };
            if simple {
                self.node(
                    &key,
                    Ctx {
                        mapping: true,
                        simple_key: true,
                        ..Ctx::default()
                    },
                );
                self.write_indicator(":", false, false, false);
                self.node(v, mapping);
            } else {
                self.write_indicator("?", true, false, true);
                self.node(&key, mapping);
                self.write_indent();
                self.write_indicator(":", true, false, true);
                self.node(v, mapping);
            }
        }
        self.pop_indent();
    }

    fn choose_style(&self, s: &Scalar, a: &Analysis, ctx: Ctx) -> char {
        if !s.single_quote_style
            && s.plain_implicit
            && !(ctx.simple_key && (a.empty || a.multiline))
            && ((self.flow_level > 0 && a.allow_flow_plain)
                || (self.flow_level == 0 && a.allow_block_plain))
        {
            return ' ';
        }
        if a.allow_single_quoted && !(ctx.simple_key && a.multiline) {
            return '\'';
        }
        '"'
    }

    fn process_scalar(&mut self, s: &Scalar, ctx: Ctx) {
        let a = analyze(&s.text);
        let style = self.choose_style(s, &a, ctx);
        let split = !ctx.simple_key;
        match style {
            '"' => self.write_double_quoted(&s.text, split),
            '\'' => self.write_single_quoted(&s.text, split),
            _ => self.write_plain(&s.text, split),
        }
        let _ = ctx.root;
    }

    fn write_plain(&mut self, text: &[char], split: bool) {
        if text.is_empty() {
            return;
        }
        if !self.whitespace {
            self.column += 1;
            self.write(" ");
        }
        self.whitespace = false;
        self.indention = false;
        let mut spaces = false;
        let mut breaks = false;
        let (mut start, mut end) = (0usize, 0usize);
        while end <= text.len() {
            let ch = text.get(end).copied();
            if spaces {
                if ch != Some(' ') {
                    if start + 1 == end && self.column > BEST_WIDTH && split {
                        self.write_indent();
                        self.whitespace = false;
                        self.indention = false;
                    } else {
                        self.write_chars(&text[start..end]);
                    }
                    start = end;
                }
            } else if breaks {
                if !ch.is_some_and(is_break) {
                    if text[start] == '\n' {
                        self.write_line_break(None);
                    }
                    for &br in &text[start..end] {
                        self.write_line_break(Some(br));
                    }
                    self.write_indent();
                    self.whitespace = false;
                    self.indention = false;
                    start = end;
                }
            } else if ch.is_none_or(|c| c == ' ' || is_break(c)) {
                self.write_chars(&text[start..end]);
                start = end;
            }
            if let Some(c) = ch {
                spaces = c == ' ';
                breaks = is_break(c);
            }
            end += 1;
        }
    }

    fn write_single_quoted(&mut self, text: &[char], split: bool) {
        self.write_indicator("'", true, false, false);
        let mut spaces = false;
        let mut breaks = false;
        let (mut start, mut end) = (0usize, 0usize);
        while end <= text.len() {
            let ch = text.get(end).copied();
            if spaces {
                if ch != Some(' ') {
                    if start + 1 == end
                        && self.column > BEST_WIDTH
                        && split
                        && start != 0
                        && end != text.len()
                    {
                        self.write_indent();
                    } else {
                        self.write_chars(&text[start..end]);
                    }
                    start = end;
                }
            } else if breaks {
                if !ch.is_some_and(is_break) {
                    if text[start] == '\n' {
                        self.write_line_break(None);
                    }
                    for &br in &text[start..end] {
                        self.write_line_break(Some(br));
                    }
                    self.write_indent();
                    start = end;
                }
            } else if ch.is_none_or(|c| c == ' ' || is_break(c) || c == '\'') && start < end {
                self.write_chars(&text[start..end]);
                start = end;
            }
            if ch == Some('\'') {
                self.column += 2;
                self.write("''");
                start = end + 1;
            }
            if let Some(c) = ch {
                spaces = c == ' ';
                breaks = is_break(c);
            }
            end += 1;
        }
        self.write_indicator("'", false, false, false);
    }

    fn write_double_quoted(&mut self, text: &[char], split: bool) {
        self.write_indicator("\"", true, false, false);
        let (mut start, mut end) = (0usize, 0usize);
        while end <= text.len() {
            let ch = text.get(end).copied();
            let needs_escape = match ch {
                None => true,
                Some(c) => {
                    matches!(
                        c,
                        '"' | '\\' | '\u{85}' | '\u{2028}' | '\u{2029}' | '\u{FEFF}'
                    ) || !('\x20'..='\x7E').contains(&c)
                }
            };
            if needs_escape {
                if start < end {
                    self.write_chars(&text[start..end]);
                    start = end;
                }
                if let Some(c) = ch {
                    let data = match c {
                        '\0' => "\\0".to_string(),
                        '\x07' => "\\a".to_string(),
                        '\x08' => "\\b".to_string(),
                        '\x09' => "\\t".to_string(),
                        '\x0A' => "\\n".to_string(),
                        '\x0B' => "\\v".to_string(),
                        '\x0C' => "\\f".to_string(),
                        '\x0D' => "\\r".to_string(),
                        '\x1B' => "\\e".to_string(),
                        '"' => "\\\"".to_string(),
                        '\\' => "\\\\".to_string(),
                        '\u{85}' => "\\N".to_string(),
                        '\u{A0}' => "\\_".to_string(),
                        '\u{2028}' => "\\L".to_string(),
                        '\u{2029}' => "\\P".to_string(),
                        c if (c as u32) <= 0xFF => format!("\\x{:02X}", c as u32),
                        c if (c as u32) <= 0xFFFF => format!("\\u{:04X}", c as u32),
                        c => format!("\\U{:08X}", c as u32),
                    };
                    self.column += data.len();
                    self.write(&data);
                    start = end + 1;
                }
            }
            if 0 < end
                && end + 1 < text.len()
                && (ch == Some(' ') || start >= end)
                && self.column as i64 + end as i64 - start as i64 > BEST_WIDTH as i64
                && split
            {
                let mut data: String = text[start.min(end)..end].iter().collect();
                data.push('\\');
                if start < end {
                    start = end;
                }
                self.column += data.chars().count();
                self.write(&data);
                self.write_indent();
                self.whitespace = false;
                self.indention = false;
                if text[start] == ' ' {
                    self.column += 1;
                    self.write("\\");
                }
            }
            end += 1;
        }
        self.write_indicator("\"", false, false, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn basic_block_layout() {
        let v = json!({
            "A": {"B": [1, "x", {"C": true, "D": null}], "E": []},
            "F": {},
            "G": "0123",
            "H": "123",
            "I": "yes",
            "J": 1.5,
            "K": 1e20,
        });
        assert_eq!(
            dump(&v),
            "A:\n  B:\n  - 1\n  - x\n  - C: true\n    D: null\n  E: []\nF: {}\nG: '0123'\nH: '123'\nI: 'yes'\nJ: 1.5\nK: 1.0e+20\n"
        );
    }

    #[test]
    fn quoting_and_unicode() {
        assert_eq!(dump(&json!({"a": "x: y"})), "a: 'x: y'\n");
        assert_eq!(dump(&json!({"a": "it's"})), "a: it's\n");
        assert_eq!(dump(&json!({"a": "'q'"})), "a: '''q'''\n");
        assert_eq!(dump(&json!({"a": "é"})), "a: \"\\xE9\"\n");
        assert_eq!(
            dump(&json!({"a": "line1\nline2"})),
            "a: 'line1\n\n  line2'\n"
        );
        assert_eq!(dump(&json!({"a": ""})), "a: ''\n");
        assert_eq!(dump(&json!({"a": [[1, 2]]})), "a:\n- - 1\n  - 2\n");
        assert_eq!(dump(&json!({})), "{}\n");
    }

    #[test]
    fn long_plain_folds_at_80() {
        let long = "word ".repeat(30).trim_end().to_string();
        let out = dump(&json!({ "k": long }));
        assert!(out.lines().count() > 1, "{out}");
        assert!(out.lines().next().unwrap().len() <= 85);
    }
}
