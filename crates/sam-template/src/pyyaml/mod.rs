//! PyYAML 6.0.3's syntax checks and error text: a port of `yaml/reader.py`,
//! `yaml/scanner.py`, `yaml/parser.py` and the alias/anchor/single-document checks of
//! `yaml/composer.py` (MIT, see `NOTICE`), as `yaml.safe_load(<str>)` runs them.
//!
//! [`check`] runs the stream through the same state machines and returns the first error
//! exactly as `str(exc)` reads (`MarkedYAMLError.__str__`: context, context mark, problem,
//! problem mark, each mark with its source snippet; `ReaderError`'s position line). It only
//! decides *whether and where* PyYAML fails: token values are not built (the parser never
//! looks at them) and nothing is constructed. The loader in [`crate::yaml`] calls it first,
//! so a syntax error reads as upstream's whatever `saphyr-parser` would have said.
//!
//! The input is the decoded text with universal newlines (`open(path)` in text mode turns
//! `\r\n` and `\r` into `\n`), named `<unicode string>` as for any `str` stream.
//!
//! The other direction, [`dump`] (`samcli.yamlhelper.yaml_dump`, PyYAML's emitter), is in
//! the `emitter` submodule.

mod emitter;

pub use emitter::dump;

use std::collections::BTreeMap;

const NAME: &str = "<unicode string>";

/// The text PyYAML's `str(exc)` gives for `text`, or `Ok(())` when it parses.
pub fn check(text: &str) -> Result<(), String> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    if let Some((pos, ch)) = text.chars().enumerate().find(|(_, c)| !printable(*c)) {
        return Err(format!(
            "unacceptable character #x{:04x}: special characters are not allowed\n  in \"{NAME}\", position {pos}",
            ch as u32
        ));
    }
    let mut buf: Vec<char> = text.chars().collect();
    buf.push('\0');
    let mut p = Parser::new(Scanner::new(&buf));
    compose(&mut p).map_err(|e| e.render(&buf))
}

/// `Reader.NON_PRINTABLE`'s complement.
fn printable(c: char) -> bool {
    matches!(c, '\x09' | '\x0A' | '\x0D' | '\x20'..='\x7E' | '\u{85}' | '\u{A0}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..)
}

// ---------------------------------------------------------------------------------------
// error.py

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mark {
    /// Character index, which is also the buffer pointer for a `str` stream.
    index: usize,
    line: usize,
    column: usize,
}

impl Mark {
    fn snippet(&self, buf: &[char]) -> String {
        const BREAKS: &[char] = &['\0', '\r', '\n', '\u{85}', '\u{2028}', '\u{2029}'];
        let (indent, max_half) = (4usize, 75.0 / 2.0 - 1.0);
        let mut head = "";
        let mut start = self.index;
        while start > 0 && !BREAKS.contains(&buf[start - 1]) {
            start -= 1;
            if (self.index - start) as f64 > max_half {
                head = " ... ";
                start += 5;
                break;
            }
        }
        let mut tail = "";
        let mut end = self.index;
        while end < buf.len() && !BREAKS.contains(&buf[end]) {
            end += 1;
            if (end - self.index) as f64 > max_half {
                tail = " ... ";
                end -= 5;
                break;
            }
        }
        let snippet: String = buf[start..end].iter().collect();
        format!(
            "{}{head}{snippet}{tail}\n{}^",
            " ".repeat(indent),
            " ".repeat(indent + self.index - start + head.len())
        )
    }

    fn render(&self, buf: &[char]) -> String {
        format!(
            "  in \"{NAME}\", line {}, column {}:\n{}",
            self.line + 1,
            self.column + 1,
            self.snippet(buf)
        )
    }
}

/// `MarkedYAMLError`.
#[derive(Debug)]
struct Error {
    context: Option<String>,
    context_mark: Option<Mark>,
    problem: String,
    problem_mark: Mark,
    /// A Python exception other than a `MarkedYAMLError` (its `str()` is `problem`).
    bare: bool,
}

impl Error {
    fn render(&self, buf: &[char]) -> String {
        if self.bare {
            return self.problem.clone();
        }
        let mut lines = Vec::new();
        if let Some(c) = &self.context {
            lines.push(c.clone());
        }
        if let Some(m) = self.context_mark {
            if (m.line, m.column) != (self.problem_mark.line, self.problem_mark.column) {
                lines.push(m.render(buf));
            }
        }
        lines.push(self.problem.clone());
        lines.push(self.problem_mark.render(buf));
        lines.join("\n")
    }
}

fn err(context: Option<&str>, context_mark: Option<Mark>, problem: String, mark: Mark) -> Error {
    Error {
        context: context.map(str::to_owned),
        context_mark,
        problem,
        problem_mark: mark,
        bare: false,
    }
}

type R<T> = Result<T, Error>;

/// Python `repr()` of a one-character string.
fn repr(c: char) -> String {
    match c {
        '\'' => "\"'\"".into(),
        '\\' => "'\\\\'".into(),
        '\n' => "'\\n'".into(),
        '\r' => "'\\r'".into(),
        '\t' => "'\\t'".into(),
        c if (c as u32) < 0x20 || c as u32 == 0x7f => format!("'\\x{:02x}'", c as u32),
        c if (c as u32) < 0x7f => format!("'{c}'"),
        c if !py_printable(c) => {
            let n = c as u32;
            if n < 0x100 {
                format!("'\\x{n:02x}'")
            } else if n < 0x10000 {
                format!("'\\u{n:04x}'")
            } else {
                format!("'\\U{n:08x}'")
            }
        }
        c => format!("'{c}'"),
    }
}

/// `str.isprintable` for the non-ASCII characters a stream may hold (no Unicode tables:
/// the C1 controls, the separators and the common format characters).
// shortcut: unassigned and private-use code points count as printable here (Python prints
// them escaped); upgrade with a Unicode category table if a case needs it.
fn py_printable(c: char) -> bool {
    !matches!(c,
        '\u{80}'..='\u{a0}' | '\u{ad}' | '\u{1680}' | '\u{2000}'..='\u{200f}'
        | '\u{2028}'..='\u{202f}' | '\u{205f}'..='\u{2064}' | '\u{2066}'..='\u{206f}'
        | '\u{3000}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{e000}'..='\u{f8ff}')
}

// ---------------------------------------------------------------------------------------
// tokens.py / scanner.py

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    StreamStart,
    StreamEnd,
    /// `%YAML` (Some((major, minor))) / `%TAG` (handle, prefix) / other.
    Directive {
        yaml: Option<(u64, u64)>,
        tag: Option<(String, String)>,
    },
    DocumentStart,
    DocumentEnd,
    BlockSequenceStart,
    BlockMappingStart,
    BlockEnd,
    FlowSequenceStart,
    FlowMappingStart,
    FlowSequenceEnd,
    FlowMappingEnd,
    Key,
    Value,
    BlockEntry,
    FlowEntry,
    Alias(String),
    Anchor(String),
    Tag(Option<String>),
    Scalar {
        plain: bool,
    },
}

impl Tok {
    fn id(&self) -> &'static str {
        match self {
            Tok::StreamStart => "<stream start>",
            Tok::StreamEnd => "<stream end>",
            Tok::Directive { .. } => "<directive>",
            Tok::DocumentStart => "<document start>",
            Tok::DocumentEnd => "<document end>",
            Tok::BlockSequenceStart => "<block sequence start>",
            Tok::BlockMappingStart => "<block mapping start>",
            Tok::BlockEnd => "<block end>",
            Tok::FlowSequenceStart => "[",
            Tok::FlowMappingStart => "{",
            Tok::FlowSequenceEnd => "]",
            Tok::FlowMappingEnd => "}",
            Tok::Key => "?",
            Tok::Value => ":",
            Tok::BlockEntry => "-",
            Tok::FlowEntry => ",",
            Tok::Alias(_) => "<alias>",
            Tok::Anchor(_) => "<anchor>",
            Tok::Tag(_) => "<tag>",
            Tok::Scalar { .. } => "<scalar>",
        }
    }
}

#[derive(Debug, Clone)]
struct Token {
    tok: Tok,
    start: Mark,
    end: Mark,
}

struct SimpleKey {
    token_number: usize,
    required: bool,
    index: usize,
    line: usize,
    column: usize,
    mark: Mark,
}

const Z: &str = "\0 \t\r\n\u{85}\u{2028}\u{2029}";
const BRK: &str = "\r\n\u{85}\u{2028}\u{2029}";
const ZBRK: &str = "\0\r\n\u{85}\u{2028}\u{2029}";

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

struct Scanner<'a> {
    buf: &'a [char],
    pointer: usize,
    line: usize,
    column: usize,
    done: bool,
    flow_level: i64,
    tokens: Vec<Token>,
    tokens_taken: usize,
    indent: i64,
    indents: Vec<i64>,
    allow_simple_key: bool,
    possible_simple_keys: BTreeMap<i64, SimpleKey>,
}

impl<'a> Scanner<'a> {
    fn new(buf: &'a [char]) -> Self {
        let mut s = Scanner {
            buf,
            pointer: 0,
            line: 0,
            column: 0,
            done: false,
            flow_level: 0,
            tokens: Vec::new(),
            tokens_taken: 0,
            indent: -1,
            indents: Vec::new(),
            allow_simple_key: true,
            possible_simple_keys: BTreeMap::new(),
        };
        let m = s.mark();
        s.tokens.push(Token {
            tok: Tok::StreamStart,
            start: m,
            end: m,
        });
        s
    }

    // reader.py
    fn peek(&self, i: usize) -> char {
        self.buf.get(self.pointer + i).copied().unwrap_or('\0')
    }
    fn prefix(&self, n: usize) -> String {
        let end = (self.pointer + n).min(self.buf.len());
        self.buf[self.pointer..end].iter().collect()
    }
    fn forward(&mut self, mut n: usize) {
        while n > 0 && self.pointer < self.buf.len() {
            let ch = self.buf[self.pointer];
            self.pointer += 1;
            if "\n\u{85}\u{2028}\u{2029}".contains(ch) || (ch == '\r' && self.peek(0) != '\n') {
                self.line += 1;
                self.column = 0;
            } else if ch != '\u{feff}' {
                self.column += 1;
            }
            n -= 1;
        }
    }
    fn mark(&self) -> Mark {
        Mark {
            index: self.pointer,
            line: self.line,
            column: self.column,
        }
    }
    fn at(&self, i: usize, set: &str) -> bool {
        set.contains(self.peek(i))
    }

    // Public scanner interface.
    fn check_token(&mut self) -> R<Option<&Token>> {
        while self.need_more_tokens()? {
            self.fetch_more_tokens()?;
        }
        Ok(self.tokens.first())
    }
    fn peek_tok(&mut self) -> R<Token> {
        Ok(self
            .check_token()?
            .cloned()
            .expect("a token before the stream end"))
    }
    fn is(&mut self, pred: impl Fn(&Tok) -> bool) -> R<bool> {
        Ok(self.check_token()?.is_some_and(|t| pred(&t.tok)))
    }
    fn get_token(&mut self) -> R<Token> {
        let t = self.peek_tok()?;
        self.tokens_taken += 1;
        self.tokens.remove(0);
        Ok(t)
    }

    fn need_more_tokens(&mut self) -> R<bool> {
        if self.done {
            return Ok(false);
        }
        if self.tokens.is_empty() {
            return Ok(true);
        }
        self.stale_possible_simple_keys()?;
        Ok(self.next_possible_simple_key() == Some(self.tokens_taken))
    }

    fn push(&mut self, tok: Tok, start: Mark, end: Mark) {
        self.tokens.push(Token { tok, start, end });
    }

    fn fetch_more_tokens(&mut self) -> R<()> {
        self.scan_to_next_token();
        self.stale_possible_simple_keys()?;
        self.unwind_indent(self.column as i64);
        let ch = self.peek(0);
        match ch {
            '\0' => return self.fetch_stream_end(),
            '%' if self.column == 0 => return self.fetch_directive(),
            '-' if self.check_document_indicator("---") => {
                return self.fetch_document_indicator(Tok::DocumentStart)
            }
            '.' if self.check_document_indicator("...") => {
                return self.fetch_document_indicator(Tok::DocumentEnd)
            }
            '[' => return self.fetch_flow_collection_start(Tok::FlowSequenceStart),
            '{' => return self.fetch_flow_collection_start(Tok::FlowMappingStart),
            ']' => return self.fetch_flow_collection_end(Tok::FlowSequenceEnd),
            '}' => return self.fetch_flow_collection_end(Tok::FlowMappingEnd),
            ',' => return self.fetch_flow_entry(),
            '-' if self.at(1, Z) => return self.fetch_block_entry(),
            '?' if self.flow_level != 0 || self.at(1, Z) => return self.fetch_key(),
            ':' if self.flow_level != 0 || self.at(1, Z) => return self.fetch_value(),
            '*' => {
                self.save_possible_simple_key()?;
                self.allow_simple_key = false;
                return self.scan_anchor(true);
            }
            '&' => {
                self.save_possible_simple_key()?;
                self.allow_simple_key = false;
                return self.scan_anchor(false);
            }
            '!' => {
                self.save_possible_simple_key()?;
                self.allow_simple_key = false;
                return self.scan_tag();
            }
            '|' | '>' if self.flow_level == 0 => {
                self.allow_simple_key = true;
                self.remove_possible_simple_key()?;
                return self.scan_block_scalar();
            }
            '\'' | '"' => {
                self.save_possible_simple_key()?;
                self.allow_simple_key = false;
                return self.scan_flow_scalar(ch == '"');
            }
            _ => {}
        }
        if self.check_plain() {
            self.save_possible_simple_key()?;
            self.allow_simple_key = false;
            return self.scan_plain();
        }
        Err(err(
            Some("while scanning for the next token"),
            None,
            format!("found character {} that cannot start any token", repr(ch)),
            self.mark(),
        ))
    }

    fn next_possible_simple_key(&self) -> Option<usize> {
        self.possible_simple_keys
            .values()
            .map(|k| k.token_number)
            .min()
    }

    fn stale_possible_simple_keys(&mut self) -> R<()> {
        let levels: Vec<i64> = self.possible_simple_keys.keys().copied().collect();
        for level in levels {
            let key = &self.possible_simple_keys[&level];
            if key.line != self.line || self.pointer - key.index > 1024 {
                if key.required {
                    return Err(err(
                        Some("while scanning a simple key"),
                        Some(key.mark),
                        "could not find expected ':'".into(),
                        self.mark(),
                    ));
                }
                self.possible_simple_keys.remove(&level);
            }
        }
        Ok(())
    }

    fn save_possible_simple_key(&mut self) -> R<()> {
        let required = self.flow_level == 0 && self.indent == self.column as i64;
        if self.allow_simple_key {
            self.remove_possible_simple_key()?;
            let key = SimpleKey {
                token_number: self.tokens_taken + self.tokens.len(),
                required,
                index: self.pointer,
                line: self.line,
                column: self.column,
                mark: self.mark(),
            };
            self.possible_simple_keys.insert(self.flow_level, key);
        }
        Ok(())
    }

    fn remove_possible_simple_key(&mut self) -> R<()> {
        if let Some(key) = self.possible_simple_keys.remove(&self.flow_level) {
            if key.required {
                return Err(err(
                    Some("while scanning a simple key"),
                    Some(key.mark),
                    "could not find expected ':'".into(),
                    self.mark(),
                ));
            }
        }
        Ok(())
    }

    fn unwind_indent(&mut self, column: i64) {
        if self.flow_level != 0 {
            return;
        }
        while self.indent > column {
            let m = self.mark();
            self.indent = self.indents.pop().unwrap_or(-1);
            self.push(Tok::BlockEnd, m, m);
        }
    }

    fn add_indent(&mut self, column: i64) -> bool {
        if self.indent < column {
            self.indents.push(self.indent);
            self.indent = column;
            return true;
        }
        false
    }

    fn fetch_stream_end(&mut self) -> R<()> {
        self.unwind_indent(-1);
        self.remove_possible_simple_key()?;
        self.allow_simple_key = false;
        self.possible_simple_keys.clear();
        let m = self.mark();
        self.push(Tok::StreamEnd, m, m);
        self.done = true;
        Ok(())
    }

    fn fetch_directive(&mut self) -> R<()> {
        self.unwind_indent(-1);
        self.remove_possible_simple_key()?;
        self.allow_simple_key = false;
        self.scan_directive()
    }

    fn check_document_indicator(&self, s: &str) -> bool {
        self.column == 0 && self.prefix(3) == s && self.at(3, Z)
    }

    fn fetch_document_indicator(&mut self, tok: Tok) -> R<()> {
        self.unwind_indent(-1);
        self.remove_possible_simple_key()?;
        self.allow_simple_key = false;
        let start = self.mark();
        self.forward(3);
        let end = self.mark();
        self.push(tok, start, end);
        Ok(())
    }

    fn fetch_flow_collection_start(&mut self, tok: Tok) -> R<()> {
        self.save_possible_simple_key()?;
        self.flow_level += 1;
        self.allow_simple_key = true;
        self.one(tok);
        Ok(())
    }

    fn one(&mut self, tok: Tok) {
        let start = self.mark();
        self.forward(1);
        let end = self.mark();
        self.push(tok, start, end);
    }

    fn fetch_flow_collection_end(&mut self, tok: Tok) -> R<()> {
        self.remove_possible_simple_key()?;
        // As upstream, a stray `]` takes the level below 0 (still "in flow").
        self.flow_level -= 1;
        self.allow_simple_key = false;
        self.one(tok);
        Ok(())
    }

    fn fetch_flow_entry(&mut self) -> R<()> {
        self.allow_simple_key = true;
        self.remove_possible_simple_key()?;
        self.one(Tok::FlowEntry);
        Ok(())
    }

    fn block_start(&mut self, problem: &str, tok: Tok) -> R<()> {
        if self.flow_level == 0 {
            if !self.allow_simple_key {
                return Err(err(None, None, problem.into(), self.mark()));
            }
            if self.add_indent(self.column as i64) {
                let m = self.mark();
                self.push(tok, m, m);
            }
        }
        Ok(())
    }

    fn fetch_block_entry(&mut self) -> R<()> {
        self.block_start(
            "sequence entries are not allowed here",
            Tok::BlockSequenceStart,
        )?;
        self.allow_simple_key = true;
        self.remove_possible_simple_key()?;
        self.one(Tok::BlockEntry);
        Ok(())
    }

    fn fetch_key(&mut self) -> R<()> {
        self.block_start("mapping keys are not allowed here", Tok::BlockMappingStart)?;
        self.allow_simple_key = self.flow_level == 0;
        self.remove_possible_simple_key()?;
        self.one(Tok::Key);
        Ok(())
    }

    fn fetch_value(&mut self) -> R<()> {
        if let Some(key) = self.possible_simple_keys.remove(&self.flow_level) {
            let at = key.token_number - self.tokens_taken;
            self.tokens.insert(
                at,
                Token {
                    tok: Tok::Key,
                    start: key.mark,
                    end: key.mark,
                },
            );
            if self.flow_level == 0 && self.add_indent(key.column as i64) {
                self.tokens.insert(
                    at,
                    Token {
                        tok: Tok::BlockMappingStart,
                        start: key.mark,
                        end: key.mark,
                    },
                );
            }
            self.allow_simple_key = false;
        } else {
            self.block_start(
                "mapping values are not allowed here",
                Tok::BlockMappingStart,
            )?;
            self.allow_simple_key = self.flow_level == 0;
            self.remove_possible_simple_key()?;
        }
        self.one(Tok::Value);
        Ok(())
    }

    fn check_plain(&self) -> bool {
        let ch = self.peek(0);
        !"\0 \t\r\n\u{85}\u{2028}\u{2029}-?:,[]{}#&*!|>'\"%@`".contains(ch)
            || (!self.at(1, Z) && (ch == '-' || (self.flow_level == 0 && "?:".contains(ch))))
    }

    fn scan_line_break(&mut self) -> bool {
        let ch = self.peek(0);
        if "\r\n\u{85}".contains(ch) {
            if self.prefix(2) == "\r\n" {
                self.forward(2);
            } else {
                self.forward(1);
            }
            true
        } else if "\u{2028}\u{2029}".contains(ch) {
            self.forward(1);
            true
        } else {
            false
        }
    }

    fn scan_to_next_token(&mut self) {
        if self.pointer == 0 && self.peek(0) == '\u{feff}' {
            self.forward(1);
        }
        loop {
            while self.peek(0) == ' ' {
                self.forward(1);
            }
            if self.peek(0) == '#' {
                while !self.at(0, ZBRK) {
                    self.forward(1);
                }
            }
            if self.scan_line_break() {
                if self.flow_level == 0 {
                    self.allow_simple_key = true;
                }
            } else {
                break;
            }
        }
    }

    fn directive_err(&self, start: Mark, problem: String) -> Error {
        err(
            Some("while scanning a directive"),
            Some(start),
            problem,
            self.mark(),
        )
    }

    fn scan_directive(&mut self) -> R<()> {
        let start = self.mark();
        self.forward(1);
        let name = self.scan_directive_name(start)?;
        let mut tok = Tok::Directive {
            yaml: None,
            tag: None,
        };
        let end;
        if name == "YAML" {
            tok = Tok::Directive {
                yaml: Some(self.scan_yaml_directive_value(start)?),
                tag: None,
            };
            end = self.mark();
        } else if name == "TAG" {
            tok = Tok::Directive {
                yaml: None,
                tag: Some(self.scan_tag_directive_value(start)?),
            };
            end = self.mark();
        } else {
            end = self.mark();
            while !self.at(0, ZBRK) {
                self.forward(1);
            }
        }
        self.scan_directive_ignored_line(start)?;
        self.push(tok, start, end);
        Ok(())
    }

    fn scan_directive_name(&mut self, start: Mark) -> R<String> {
        let mut len = 0;
        while is_word(self.peek(len)) {
            len += 1;
        }
        if len == 0 {
            let ch = self.peek(len);
            return Err(self.directive_err(
                start,
                format!(
                    "expected alphabetic or numeric character, but found {}",
                    repr(ch)
                ),
            ));
        }
        let value = self.prefix(len);
        self.forward(len);
        let ch = self.peek(0);
        if !"\0 \r\n\u{85}\u{2028}\u{2029}".contains(ch) {
            return Err(self.directive_err(
                start,
                format!(
                    "expected alphabetic or numeric character, but found {}",
                    repr(ch)
                ),
            ));
        }
        Ok(value)
    }

    fn scan_yaml_directive_value(&mut self, start: Mark) -> R<(u64, u64)> {
        while self.peek(0) == ' ' {
            self.forward(1);
        }
        let major = self.scan_yaml_directive_number(start)?;
        if self.peek(0) != '.' {
            return Err(self.directive_err(
                start,
                format!("expected a digit or '.', but found {}", repr(self.peek(0))),
            ));
        }
        self.forward(1);
        let minor = self.scan_yaml_directive_number(start)?;
        if !"\0 \r\n\u{85}\u{2028}\u{2029}".contains(self.peek(0)) {
            return Err(self.directive_err(
                start,
                format!("expected a digit or ' ', but found {}", repr(self.peek(0))),
            ));
        }
        Ok((major, minor))
    }

    fn scan_yaml_directive_number(&mut self, start: Mark) -> R<u64> {
        let ch = self.peek(0);
        if !ch.is_ascii_digit() {
            return Err(
                self.directive_err(start, format!("expected a digit, but found {}", repr(ch)))
            );
        }
        let mut len = 0;
        while self.peek(len).is_ascii_digit() {
            len += 1;
        }
        let v = self.prefix(len).parse().unwrap_or(u64::MAX);
        self.forward(len);
        Ok(v)
    }

    fn scan_tag_directive_value(&mut self, start: Mark) -> R<(String, String)> {
        while self.peek(0) == ' ' {
            self.forward(1);
        }
        let handle = self.scan_tag_handle("directive", start)?;
        if self.peek(0) != ' ' {
            return Err(self.directive_err(
                start,
                format!("expected ' ', but found {}", repr(self.peek(0))),
            ));
        }
        while self.peek(0) == ' ' {
            self.forward(1);
        }
        let prefix = self.scan_tag_uri("directive", start)?;
        if !"\0 \r\n\u{85}\u{2028}\u{2029}".contains(self.peek(0)) {
            return Err(self.directive_err(
                start,
                format!("expected ' ', but found {}", repr(self.peek(0))),
            ));
        }
        Ok((handle, prefix))
    }

    fn scan_directive_ignored_line(&mut self, start: Mark) -> R<()> {
        while self.peek(0) == ' ' {
            self.forward(1);
        }
        if self.peek(0) == '#' {
            while !self.at(0, ZBRK) {
                self.forward(1);
            }
        }
        let ch = self.peek(0);
        if !ZBRK.contains(ch) {
            return Err(self.directive_err(
                start,
                format!("expected a comment or a line break, but found {}", repr(ch)),
            ));
        }
        self.scan_line_break();
        Ok(())
    }

    fn scan_anchor(&mut self, alias: bool) -> R<()> {
        let start = self.mark();
        let context = if alias {
            "while scanning an alias"
        } else {
            "while scanning an anchor"
        };
        self.forward(1);
        let mut len = 0;
        while is_word(self.peek(len)) {
            len += 1;
        }
        let bad = |s: &Self, ch: char| {
            err(
                Some(context),
                Some(start),
                format!(
                    "expected alphabetic or numeric character, but found {}",
                    repr(ch)
                ),
                s.mark(),
            )
        };
        if len == 0 {
            return Err(bad(self, self.peek(len)));
        }
        let value = self.prefix(len);
        self.forward(len);
        let ch = self.peek(0);
        if !"\0 \t\r\n\u{85}\u{2028}\u{2029}?:,]}%@`".contains(ch) {
            return Err(bad(self, ch));
        }
        let end = self.mark();
        let tok = if alias {
            Tok::Alias(value)
        } else {
            Tok::Anchor(value)
        };
        self.push(tok, start, end);
        Ok(())
    }

    fn scan_tag(&mut self) -> R<()> {
        let start = self.mark();
        let mut ch = self.peek(1);
        let handle;
        if ch == '<' {
            handle = None;
            self.forward(2);
            self.scan_tag_uri("tag", start)?;
            if self.peek(0) != '>' {
                return Err(err(
                    Some("while parsing a tag"),
                    Some(start),
                    format!("expected '>', but found {}", repr(self.peek(0))),
                    self.mark(),
                ));
            }
            self.forward(1);
        } else if Z.contains(ch) {
            handle = None;
            self.forward(1);
        } else {
            let mut len = 1;
            let mut use_handle = false;
            while !"\0 \r\n\u{85}\u{2028}\u{2029}".contains(ch) {
                if ch == '!' {
                    use_handle = true;
                    break;
                }
                len += 1;
                ch = self.peek(len);
            }
            if use_handle {
                handle = Some(self.scan_tag_handle("tag", start)?);
            } else {
                handle = Some("!".to_owned());
                self.forward(1);
            }
            self.scan_tag_uri("tag", start)?;
        }
        let ch = self.peek(0);
        if !"\0 \r\n\u{85}\u{2028}\u{2029}".contains(ch) {
            return Err(err(
                Some("while scanning a tag"),
                Some(start),
                format!("expected ' ', but found {}", repr(ch)),
                self.mark(),
            ));
        }
        let end = self.mark();
        self.push(Tok::Tag(handle), start, end);
        Ok(())
    }

    fn scan_block_scalar(&mut self) -> R<()> {
        let start = self.mark();
        self.forward(1);
        let increment = self.scan_block_scalar_indicators(start)?;
        self.scan_block_scalar_ignored_line(start)?;
        let min_indent = (self.indent + 1).max(1) as usize;
        let mut end;
        let indent = match increment {
            None => {
                let (max_indent, e) = self.scan_block_scalar_indentation();
                end = e;
                min_indent.max(max_indent)
            }
            Some(inc) => {
                let indent = min_indent + inc - 1;
                end = self.scan_block_scalar_breaks(indent);
                indent
            }
        };
        while self.column == indent && self.peek(0) != '\0' {
            while !self.at(0, ZBRK) {
                self.forward(1);
            }
            self.scan_line_break();
            end = self.scan_block_scalar_breaks(indent);
            if !(self.column == indent && self.peek(0) != '\0') {
                break;
            }
        }
        self.push(Tok::Scalar { plain: false }, start, end);
        Ok(())
    }

    fn scan_block_scalar_indicators(&mut self, start: Mark) -> R<Option<usize>> {
        let zero = |s: &Self| {
            err(
                Some("while scanning a block scalar"),
                Some(start),
                "expected indentation indicator in the range 1-9, but found 0".into(),
                s.mark(),
            )
        };
        let mut increment = None;
        let ch = self.peek(0);
        if ch == '+' || ch == '-' {
            self.forward(1);
            let ch = self.peek(0);
            if let Some(d) = ch.to_digit(10) {
                if d == 0 {
                    return Err(zero(self));
                }
                increment = Some(d as usize);
                self.forward(1);
            }
        } else if let Some(d) = ch.to_digit(10).filter(|_| ch.is_ascii_digit()) {
            if d == 0 {
                return Err(zero(self));
            }
            increment = Some(d as usize);
            self.forward(1);
            if "+-".contains(self.peek(0)) {
                self.forward(1);
            }
        }
        let ch = self.peek(0);
        if !"\0 \r\n\u{85}\u{2028}\u{2029}".contains(ch) {
            return Err(err(
                Some("while scanning a block scalar"),
                Some(start),
                format!(
                    "expected chomping or indentation indicators, but found {}",
                    repr(ch)
                ),
                self.mark(),
            ));
        }
        Ok(increment)
    }

    fn scan_block_scalar_ignored_line(&mut self, start: Mark) -> R<()> {
        while self.peek(0) == ' ' {
            self.forward(1);
        }
        if self.peek(0) == '#' {
            while !self.at(0, ZBRK) {
                self.forward(1);
            }
        }
        let ch = self.peek(0);
        if !ZBRK.contains(ch) {
            return Err(err(
                Some("while scanning a block scalar"),
                Some(start),
                format!("expected a comment or a line break, but found {}", repr(ch)),
                self.mark(),
            ));
        }
        self.scan_line_break();
        Ok(())
    }

    fn scan_block_scalar_indentation(&mut self) -> (usize, Mark) {
        let mut max_indent = 0;
        let mut end = self.mark();
        while " \r\n\u{85}\u{2028}\u{2029}".contains(self.peek(0)) {
            if self.peek(0) != ' ' {
                self.scan_line_break();
                end = self.mark();
            } else {
                self.forward(1);
                max_indent = max_indent.max(self.column);
            }
        }
        (max_indent, end)
    }

    fn scan_block_scalar_breaks(&mut self, indent: usize) -> Mark {
        let mut end = self.mark();
        while self.column < indent && self.peek(0) == ' ' {
            self.forward(1);
        }
        while self.at(0, BRK) {
            self.scan_line_break();
            end = self.mark();
            while self.column < indent && self.peek(0) == ' ' {
                self.forward(1);
            }
        }
        end
    }

    fn scan_flow_scalar(&mut self, double: bool) -> R<()> {
        let start = self.mark();
        let quote = self.peek(0);
        self.forward(1);
        self.scan_flow_scalar_non_spaces(double, start)?;
        while self.peek(0) != quote {
            self.scan_flow_scalar_spaces(start)?;
            self.scan_flow_scalar_non_spaces(double, start)?;
        }
        self.forward(1);
        let end = self.mark();
        self.push(Tok::Scalar { plain: false }, start, end);
        Ok(())
    }

    fn scan_flow_scalar_non_spaces(&mut self, double: bool, start: Mark) -> R<()> {
        const REPLACEMENTS: &str = "0abt\tnvfre \"\\/N_LP";
        loop {
            while !"'\"\\\0 \t\r\n\u{85}\u{2028}\u{2029}".contains(self.peek(0)) {
                self.forward(1);
            }
            let ch = self.peek(0);
            if !double && ch == '\'' && self.peek(1) == '\'' {
                self.forward(2);
            } else if (double && ch == '\'') || (!double && (ch == '"' || ch == '\\')) {
                self.forward(1);
            } else if double && ch == '\\' {
                self.forward(1);
                let ch = self.peek(0);
                if REPLACEMENTS.contains(ch) {
                    self.forward(1);
                } else if let Some(len) = match ch {
                    'x' => Some(2),
                    'u' => Some(4),
                    'U' => Some(8),
                    _ => None,
                } {
                    self.forward(1);
                    for k in 0..len {
                        if !self.peek(k).is_ascii_hexdigit() {
                            return Err(err(
                                Some("while scanning a double-quoted scalar"),
                                Some(start),
                                format!(
                                    "expected escape sequence of {len} hexadecimal numbers, but found {}",
                                    repr(self.peek(k))
                                ),
                                self.mark(),
                            ));
                        }
                    }
                    let code: String = (0..len).map(|k| self.peek(k)).collect();
                    if u32::from_str_radix(&code, 16).is_ok_and(|c| c > 0x10FFFF) {
                        // `chr(code)` raises ValueError (not a YAML error).
                        return Err(Error {
                            bare: true,
                            ..err(
                                None,
                                None,
                                "chr() arg not in range(0x110000)".into(),
                                self.mark(),
                            )
                        });
                    }
                    self.forward(len);
                } else if BRK.contains(ch) {
                    self.scan_line_break();
                    self.scan_flow_scalar_breaks(start)?;
                } else {
                    return Err(err(
                        Some("while scanning a double-quoted scalar"),
                        Some(start),
                        format!("found unknown escape character {}", repr(ch)),
                        self.mark(),
                    ));
                }
            } else {
                return Ok(());
            }
        }
    }

    fn scan_flow_scalar_spaces(&mut self, start: Mark) -> R<()> {
        while " \t".contains(self.peek(0)) {
            self.forward(1);
        }
        let ch = self.peek(0);
        if ch == '\0' {
            return Err(err(
                Some("while scanning a quoted scalar"),
                Some(start),
                "found unexpected end of stream".into(),
                self.mark(),
            ));
        } else if BRK.contains(ch) {
            self.scan_line_break();
            self.scan_flow_scalar_breaks(start)?;
        }
        Ok(())
    }

    fn scan_flow_scalar_breaks(&mut self, start: Mark) -> R<()> {
        loop {
            let prefix = self.prefix(3);
            if (prefix == "---" || prefix == "...") && self.at(3, Z) {
                return Err(err(
                    Some("while scanning a quoted scalar"),
                    Some(start),
                    "found unexpected document separator".into(),
                    self.mark(),
                ));
            }
            while " \t".contains(self.peek(0)) {
                self.forward(1);
            }
            if self.at(0, BRK) {
                self.scan_line_break();
            } else {
                return Ok(());
            }
        }
    }

    fn scan_plain(&mut self) -> R<()> {
        let start = self.mark();
        let mut end = start;
        let indent = self.indent + 1;
        loop {
            let mut len = 0;
            if self.peek(0) == '#' {
                break;
            }
            loop {
                let ch = self.peek(len);
                let stop_after_colon = if self.flow_level != 0 { ",[]{}" } else { "" };
                if Z.contains(ch)
                    || (ch == ':'
                        && (Z.contains(self.peek(len + 1))
                            || stop_after_colon.contains(self.peek(len + 1))))
                    || (self.flow_level != 0 && ",?[]{}".contains(ch))
                {
                    break;
                }
                len += 1;
            }
            if len == 0 {
                break;
            }
            self.allow_simple_key = false;
            self.forward(len);
            end = self.mark();
            let spaces = self.scan_plain_spaces();
            if !spaces
                || self.peek(0) == '#'
                || (self.flow_level == 0 && (self.column as i64) < indent)
            {
                break;
            }
        }
        self.push(Tok::Scalar { plain: true }, start, end);
        Ok(())
    }

    /// Whether `scan_plain_spaces` returned a non-empty list.
    fn scan_plain_spaces(&mut self) -> bool {
        let mut len = 0;
        while self.peek(len) == ' ' {
            len += 1;
        }
        self.forward(len);
        let ch = self.peek(0);
        if BRK.contains(ch) {
            self.scan_line_break();
            self.allow_simple_key = true;
            let sep = |s: &Self| {
                let p = s.prefix(3);
                (p == "---" || p == "...") && s.at(3, Z)
            };
            if sep(self) {
                return false;
            }
            while " \r\n\u{85}\u{2028}\u{2029}".contains(self.peek(0)) {
                if self.peek(0) == ' ' {
                    self.forward(1);
                } else {
                    self.scan_line_break();
                    if sep(self) {
                        return false;
                    }
                }
            }
            true
        } else {
            len > 0
        }
    }

    fn scan_tag_handle(&mut self, name: &str, start: Mark) -> R<String> {
        let bad = |s: &Self, ch: char| {
            err(
                Some(&format!("while scanning a {name}")),
                Some(start),
                format!("expected '!', but found {}", repr(ch)),
                s.mark(),
            )
        };
        let ch = self.peek(0);
        if ch != '!' {
            return Err(bad(self, ch));
        }
        let mut len = 1;
        let mut ch = self.peek(len);
        if ch != ' ' {
            while is_word(ch) {
                len += 1;
                ch = self.peek(len);
            }
            if ch != '!' {
                self.forward(len);
                return Err(bad(self, ch));
            }
            len += 1;
        }
        let value = self.prefix(len);
        self.forward(len);
        Ok(value)
    }

    fn scan_tag_uri(&mut self, name: &str, start: Mark) -> R<String> {
        let mut out = String::new();
        let mut len = 0;
        let mut ch = self.peek(len);
        while ch.is_ascii_alphanumeric() || "-;/?:@&=+$,_.!~*'()[]%".contains(ch) {
            if ch == '%' {
                out.push_str(&self.prefix(len));
                self.forward(len);
                len = 0;
                out.push_str(&self.scan_uri_escapes(name, start)?);
            } else {
                len += 1;
            }
            ch = self.peek(len);
        }
        if len > 0 {
            out.push_str(&self.prefix(len));
            self.forward(len);
        }
        if out.is_empty() {
            return Err(err(
                Some(&format!("while parsing a {name}")),
                Some(start),
                format!("expected URI, but found {}", repr(ch)),
                self.mark(),
            ));
        }
        Ok(out)
    }

    fn scan_uri_escapes(&mut self, name: &str, start: Mark) -> R<String> {
        let mut codes = Vec::new();
        let mark = self.mark();
        while self.peek(0) == '%' {
            self.forward(1);
            for k in 0..2 {
                if !self.peek(k).is_ascii_hexdigit() {
                    return Err(err(
                        Some(&format!("while scanning a {name}")),
                        Some(start),
                        format!(
                            "expected URI escape sequence of 2 hexadecimal numbers, but found {}",
                            repr(self.peek(k))
                        ),
                        self.mark(),
                    ));
                }
            }
            codes.push(u8::from_str_radix(&self.prefix(2), 16).unwrap_or(0));
            self.forward(2);
        }
        String::from_utf8(codes.clone()).map_err(|e| {
            err(
                Some(&format!("while scanning a {name}")),
                Some(start),
                utf8_error_text(&codes, &e.utf8_error()),
                mark,
            )
        })
    }
}

/// `str(UnicodeDecodeError)` of `bytes(codes).decode('utf-8')`.
fn utf8_error_text(codes: &[u8], e: &std::str::Utf8Error) -> String {
    let pos = e.valid_up_to();
    let b = codes[pos];
    let reason = match e.error_len() {
        None => "unexpected end of data",
        Some(_) if (0x80..0xc2).contains(&b) || b > 0xf4 => "invalid start byte",
        Some(_) => "invalid continuation byte",
    };
    match e.error_len() {
        Some(n) if n > 1 => format!(
            "'utf-8' codec can't decode bytes in position {pos}-{}: {reason}",
            pos + n - 1
        ),
        None if codes.len() - pos > 1 => format!(
            "'utf-8' codec can't decode bytes in position {pos}-{}: {reason}",
            codes.len() - 1
        ),
        _ => format!("'utf-8' codec can't decode byte 0x{b:02x} in position {pos}: {reason}"),
    }
}

// ---------------------------------------------------------------------------------------
// parser.py

#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    StreamStart,
    ImplicitDocumentStart,
    DocumentStart,
    DocumentEnd,
    DocumentContent,
    BlockNode,
    BlockSequenceFirstEntry,
    BlockSequenceEntry,
    IndentlessSequenceEntry,
    BlockMappingFirstKey,
    BlockMappingKey,
    BlockMappingValue,
    FlowSequenceFirstEntry,
    FlowSequenceEntry,
    FlowSequenceEntryMappingKey,
    FlowSequenceEntryMappingValue,
    FlowSequenceEntryMappingEnd,
    FlowMappingFirstKey,
    FlowMappingKey,
    FlowMappingValue,
    FlowMappingEmptyValue,
    End,
}

#[derive(Debug, Clone, PartialEq)]
enum Ev {
    StreamStart,
    StreamEnd,
    DocumentStart,
    DocumentEnd,
    Alias(String),
    Scalar(Option<String>),
    SequenceStart(Option<String>),
    SequenceEnd,
    MappingStart(Option<String>),
    MappingEnd,
}

#[derive(Debug, Clone)]
struct Event {
    ev: Ev,
    start: Mark,
}

struct Parser<'a> {
    s: Scanner<'a>,
    state: State,
    states: Vec<State>,
    marks: Vec<Mark>,
    tag_handles: Vec<String>,
    current: Option<Event>,
}

const DEFAULT_TAGS: [&str; 2] = ["!", "!!"];

impl<'a> Parser<'a> {
    fn new(s: Scanner<'a>) -> Self {
        Parser {
            s,
            state: State::StreamStart,
            states: Vec::new(),
            marks: Vec::new(),
            tag_handles: Vec::new(),
            current: None,
        }
    }

    fn peek_event(&mut self) -> R<Event> {
        if self.current.is_none() {
            let e = self.next_state()?;
            self.current = Some(e);
        }
        Ok(self.current.clone().expect("an event"))
    }

    fn get_event(&mut self) -> R<Event> {
        let e = self.peek_event()?;
        self.current = None;
        Ok(e)
    }

    fn pop_state(&mut self) -> State {
        self.states.pop().unwrap_or(State::End)
    }

    fn ev(ev: Ev, start: Mark) -> Event {
        Event { ev, start }
    }

    fn next_state(&mut self) -> R<Event> {
        match self.state {
            State::StreamStart => {
                let t = self.s.get_token()?;
                self.state = State::ImplicitDocumentStart;
                Ok(Self::ev(Ev::StreamStart, t.start))
            }
            State::ImplicitDocumentStart => {
                if !self.s.is(|t| {
                    matches!(
                        t,
                        Tok::Directive { .. } | Tok::DocumentStart | Tok::StreamEnd
                    )
                })? {
                    self.tag_handles = DEFAULT_TAGS.iter().map(|s| s.to_string()).collect();
                    let t = self.s.peek_tok()?;
                    self.states.push(State::DocumentEnd);
                    self.state = State::BlockNode;
                    Ok(Self::ev(Ev::DocumentStart, t.start))
                } else {
                    self.parse_document_start()
                }
            }
            State::DocumentStart => self.parse_document_start(),
            State::DocumentEnd => {
                let t = self.s.peek_tok()?;
                if self.s.is(|t| *t == Tok::DocumentEnd)? {
                    self.s.get_token()?;
                }
                self.state = State::DocumentStart;
                Ok(Self::ev(Ev::DocumentEnd, t.start))
            }
            State::DocumentContent => {
                if self.s.is(|t| {
                    matches!(
                        t,
                        Tok::Directive { .. }
                            | Tok::DocumentStart
                            | Tok::DocumentEnd
                            | Tok::StreamEnd
                    )
                })? {
                    let t = self.s.peek_tok()?;
                    self.state = self.pop_state();
                    Ok(Self::ev(Ev::Scalar(None), t.start))
                } else {
                    self.parse_node(true, false)
                }
            }
            State::BlockNode => self.parse_node(true, false),
            State::BlockSequenceFirstEntry => {
                let t = self.s.get_token()?;
                self.marks.push(t.start);
                self.parse_block_sequence_entry()
            }
            State::BlockSequenceEntry => self.parse_block_sequence_entry(),
            State::IndentlessSequenceEntry => {
                if self.s.is(|t| *t == Tok::BlockEntry)? {
                    let t = self.s.get_token()?;
                    if !self.s.is(|t| {
                        matches!(t, Tok::BlockEntry | Tok::Key | Tok::Value | Tok::BlockEnd)
                    })? {
                        self.states.push(State::IndentlessSequenceEntry);
                        return self.parse_node(true, false);
                    }
                    self.state = State::IndentlessSequenceEntry;
                    return Ok(Self::ev(Ev::Scalar(None), t.end));
                }
                let t = self.s.peek_tok()?;
                self.state = self.pop_state();
                Ok(Self::ev(Ev::SequenceEnd, t.start))
            }
            State::BlockMappingFirstKey => {
                let t = self.s.get_token()?;
                self.marks.push(t.start);
                self.parse_block_mapping_key()
            }
            State::BlockMappingKey => self.parse_block_mapping_key(),
            State::BlockMappingValue => {
                if self.s.is(|t| *t == Tok::Value)? {
                    let t = self.s.get_token()?;
                    if !self
                        .s
                        .is(|t| matches!(t, Tok::Key | Tok::Value | Tok::BlockEnd))?
                    {
                        self.states.push(State::BlockMappingKey);
                        return self.parse_node(true, true);
                    }
                    self.state = State::BlockMappingKey;
                    return Ok(Self::ev(Ev::Scalar(None), t.end));
                }
                self.state = State::BlockMappingKey;
                let t = self.s.peek_tok()?;
                Ok(Self::ev(Ev::Scalar(None), t.start))
            }
            State::FlowSequenceFirstEntry => {
                let t = self.s.get_token()?;
                self.marks.push(t.start);
                self.parse_flow_sequence_entry(true)
            }
            State::FlowSequenceEntry => self.parse_flow_sequence_entry(false),
            State::FlowSequenceEntryMappingKey => {
                let t = self.s.get_token()?;
                if !self
                    .s
                    .is(|t| matches!(t, Tok::Value | Tok::FlowEntry | Tok::FlowSequenceEnd))?
                {
                    self.states.push(State::FlowSequenceEntryMappingValue);
                    return self.parse_node(false, false);
                }
                self.state = State::FlowSequenceEntryMappingValue;
                Ok(Self::ev(Ev::Scalar(None), t.end))
            }
            State::FlowSequenceEntryMappingValue => {
                if self.s.is(|t| *t == Tok::Value)? {
                    let t = self.s.get_token()?;
                    if !self
                        .s
                        .is(|t| matches!(t, Tok::FlowEntry | Tok::FlowSequenceEnd))?
                    {
                        self.states.push(State::FlowSequenceEntryMappingEnd);
                        return self.parse_node(false, false);
                    }
                    self.state = State::FlowSequenceEntryMappingEnd;
                    return Ok(Self::ev(Ev::Scalar(None), t.end));
                }
                self.state = State::FlowSequenceEntryMappingEnd;
                let t = self.s.peek_tok()?;
                Ok(Self::ev(Ev::Scalar(None), t.start))
            }
            State::FlowSequenceEntryMappingEnd => {
                self.state = State::FlowSequenceEntry;
                let t = self.s.peek_tok()?;
                Ok(Self::ev(Ev::MappingEnd, t.start))
            }
            State::FlowMappingFirstKey => {
                let t = self.s.get_token()?;
                self.marks.push(t.start);
                self.parse_flow_mapping_key(true)
            }
            State::FlowMappingKey => self.parse_flow_mapping_key(false),
            State::FlowMappingValue => {
                if self.s.is(|t| *t == Tok::Value)? {
                    let t = self.s.get_token()?;
                    if !self
                        .s
                        .is(|t| matches!(t, Tok::FlowEntry | Tok::FlowMappingEnd))?
                    {
                        self.states.push(State::FlowMappingKey);
                        return self.parse_node(false, false);
                    }
                    self.state = State::FlowMappingKey;
                    return Ok(Self::ev(Ev::Scalar(None), t.end));
                }
                self.state = State::FlowMappingKey;
                let t = self.s.peek_tok()?;
                Ok(Self::ev(Ev::Scalar(None), t.start))
            }
            State::FlowMappingEmptyValue => {
                self.state = State::FlowMappingKey;
                let t = self.s.peek_tok()?;
                Ok(Self::ev(Ev::Scalar(None), t.start))
            }
            State::End => unreachable!("no event after the stream end"),
        }
    }

    fn parse_document_start(&mut self) -> R<Event> {
        while self.s.is(|t| *t == Tok::DocumentEnd)? {
            self.s.get_token()?;
        }
        if self.s.is(|t| *t == Tok::StreamEnd)? {
            let t = self.s.get_token()?;
            self.state = State::End;
            return Ok(Self::ev(Ev::StreamEnd, t.start));
        }
        let start = self.s.peek_tok()?.start;
        self.process_directives()?;
        if !self.s.is(|t| *t == Tok::DocumentStart)? {
            let t = self.s.peek_tok()?;
            return Err(err(
                None,
                None,
                format!("expected '<document start>', but found '{}'", t.tok.id()),
                t.start,
            ));
        }
        self.s.get_token()?;
        self.states.push(State::DocumentEnd);
        self.state = State::DocumentContent;
        Ok(Self::ev(Ev::DocumentStart, start))
    }

    fn process_directives(&mut self) -> R<()> {
        let mut yaml_version = false;
        self.tag_handles.clear();
        while self.s.is(|t| matches!(t, Tok::Directive { .. }))? {
            let t = self.s.get_token()?;
            let Tok::Directive { yaml, tag } = t.tok else {
                unreachable!()
            };
            if let Some((major, _)) = yaml {
                if yaml_version {
                    return Err(err(
                        None,
                        None,
                        "found duplicate YAML directive".into(),
                        t.start,
                    ));
                }
                if major != 1 {
                    return Err(err(
                        None,
                        None,
                        "found incompatible YAML document (version 1.* is required)".into(),
                        t.start,
                    ));
                }
                yaml_version = true;
            } else if let Some((handle, _)) = tag {
                if self.tag_handles.contains(&handle) {
                    return Err(err(
                        None,
                        None,
                        format!("duplicate tag handle {}", py_str_repr(&handle)),
                        t.start,
                    ));
                }
                self.tag_handles.push(handle);
            }
        }
        for k in DEFAULT_TAGS {
            if !self.tag_handles.iter().any(|h| h == k) {
                self.tag_handles.push(k.to_owned());
            }
        }
        Ok(())
    }

    fn parse_node(&mut self, block: bool, indentless_sequence: bool) -> R<Event> {
        if self.s.is(|t| matches!(t, Tok::Alias(_)))? {
            let t = self.s.get_token()?;
            let Tok::Alias(name) = t.tok else {
                unreachable!()
            };
            self.state = self.pop_state();
            return Ok(Self::ev(Ev::Alias(name), t.start));
        }
        let mut anchor = None;
        let mut tag: Option<(Option<String>, Mark)> = None;
        let mut start = None;
        if self.s.is(|t| matches!(t, Tok::Anchor(_)))? {
            let t = self.s.get_token()?;
            start = Some(t.start);
            if let Tok::Anchor(a) = t.tok {
                anchor = Some(a);
            }
            if self.s.is(|t| matches!(t, Tok::Tag(_)))? {
                let t = self.s.get_token()?;
                if let Tok::Tag(h) = t.tok {
                    tag = Some((h, t.start));
                }
            }
        } else if self.s.is(|t| matches!(t, Tok::Tag(_)))? {
            let t = self.s.get_token()?;
            start = Some(t.start);
            if let Tok::Tag(h) = t.tok {
                tag = Some((h, t.start));
            }
            if self.s.is(|t| matches!(t, Tok::Anchor(_)))? {
                let t = self.s.get_token()?;
                if let Tok::Anchor(a) = t.tok {
                    anchor = Some(a);
                }
            }
        }
        if let Some((Some(handle), tag_mark)) = &tag {
            if !self.tag_handles.contains(handle) {
                return Err(err(
                    Some("while parsing a node"),
                    start,
                    format!("found undefined tag handle {}", py_str_repr(handle)),
                    *tag_mark,
                ));
            }
        }
        let start = match start {
            Some(m) => m,
            None => self.s.peek_tok()?.start,
        };
        let next = self.s.peek_tok()?;
        if indentless_sequence && next.tok == Tok::BlockEntry {
            self.state = State::IndentlessSequenceEntry;
            return Ok(Self::ev(Ev::SequenceStart(anchor), start));
        }
        let (ev, state) = match next.tok {
            Tok::Scalar { .. } => {
                self.s.get_token()?;
                (Ev::Scalar(anchor), self.pop_state())
            }
            Tok::FlowSequenceStart => (Ev::SequenceStart(anchor), State::FlowSequenceFirstEntry),
            Tok::FlowMappingStart => (Ev::MappingStart(anchor), State::FlowMappingFirstKey),
            Tok::BlockSequenceStart if block => {
                (Ev::SequenceStart(anchor), State::BlockSequenceFirstEntry)
            }
            Tok::BlockMappingStart if block => {
                (Ev::MappingStart(anchor), State::BlockMappingFirstKey)
            }
            _ if anchor.is_some() || tag.is_some() => (Ev::Scalar(anchor), self.pop_state()),
            _ => {
                return Err(err(
                    Some(if block {
                        "while parsing a block node"
                    } else {
                        "while parsing a flow node"
                    }),
                    Some(start),
                    format!("expected the node content, but found '{}'", next.tok.id()),
                    next.start,
                ))
            }
        };
        self.state = state;
        Ok(Self::ev(ev, start))
    }

    fn parse_block_sequence_entry(&mut self) -> R<Event> {
        if self.s.is(|t| *t == Tok::BlockEntry)? {
            let t = self.s.get_token()?;
            if !self
                .s
                .is(|t| matches!(t, Tok::BlockEntry | Tok::BlockEnd))?
            {
                self.states.push(State::BlockSequenceEntry);
                return self.parse_node(true, false);
            }
            self.state = State::BlockSequenceEntry;
            return Ok(Self::ev(Ev::Scalar(None), t.end));
        }
        self.block_end("while parsing a block collection", Ev::SequenceEnd)
    }

    fn block_end(&mut self, context: &str, ev: Ev) -> R<Event> {
        let t = self.s.peek_tok()?;
        if t.tok != Tok::BlockEnd {
            return Err(err(
                Some(context),
                self.marks.last().copied(),
                format!("expected <block end>, but found '{}'", t.tok.id()),
                t.start,
            ));
        }
        self.s.get_token()?;
        self.state = self.pop_state();
        self.marks.pop();
        Ok(Self::ev(ev, t.start))
    }

    fn parse_block_mapping_key(&mut self) -> R<Event> {
        if self.s.is(|t| *t == Tok::Key)? {
            let t = self.s.get_token()?;
            if !self
                .s
                .is(|t| matches!(t, Tok::Key | Tok::Value | Tok::BlockEnd))?
            {
                self.states.push(State::BlockMappingValue);
                return self.parse_node(true, true);
            }
            self.state = State::BlockMappingValue;
            return Ok(Self::ev(Ev::Scalar(None), t.end));
        }
        self.block_end("while parsing a block mapping", Ev::MappingEnd)
    }

    fn parse_flow_sequence_entry(&mut self, first: bool) -> R<Event> {
        if !self.s.is(|t| *t == Tok::FlowSequenceEnd)? {
            if !first {
                if self.s.is(|t| *t == Tok::FlowEntry)? {
                    self.s.get_token()?;
                } else {
                    let t = self.s.peek_tok()?;
                    return Err(err(
                        Some("while parsing a flow sequence"),
                        self.marks.last().copied(),
                        format!("expected ',' or ']', but got '{}'", t.tok.id()),
                        t.start,
                    ));
                }
            }
            if self.s.is(|t| *t == Tok::Key)? {
                let t = self.s.peek_tok()?;
                self.state = State::FlowSequenceEntryMappingKey;
                return Ok(Self::ev(Ev::MappingStart(None), t.start));
            } else if !self.s.is(|t| *t == Tok::FlowSequenceEnd)? {
                self.states.push(State::FlowSequenceEntry);
                return self.parse_node(false, false);
            }
        }
        let t = self.s.get_token()?;
        self.state = self.pop_state();
        self.marks.pop();
        Ok(Self::ev(Ev::SequenceEnd, t.start))
    }

    fn parse_flow_mapping_key(&mut self, first: bool) -> R<Event> {
        if !self.s.is(|t| *t == Tok::FlowMappingEnd)? {
            if !first {
                if self.s.is(|t| *t == Tok::FlowEntry)? {
                    self.s.get_token()?;
                } else {
                    let t = self.s.peek_tok()?;
                    return Err(err(
                        Some("while parsing a flow mapping"),
                        self.marks.last().copied(),
                        format!("expected ',' or '}}', but got '{}'", t.tok.id()),
                        t.start,
                    ));
                }
            }
            if self.s.is(|t| *t == Tok::Key)? {
                let t = self.s.get_token()?;
                if !self
                    .s
                    .is(|t| matches!(t, Tok::Value | Tok::FlowEntry | Tok::FlowMappingEnd))?
                {
                    self.states.push(State::FlowMappingValue);
                    return self.parse_node(false, false);
                }
                self.state = State::FlowMappingValue;
                return Ok(Self::ev(Ev::Scalar(None), t.end));
            } else if !self.s.is(|t| *t == Tok::FlowMappingEnd)? {
                self.states.push(State::FlowMappingEmptyValue);
                return self.parse_node(false, false);
            }
        }
        let t = self.s.get_token()?;
        self.state = self.pop_state();
        self.marks.pop();
        Ok(Self::ev(Ev::MappingEnd, t.start))
    }
}

/// Python `repr()` of a string (handles, anchors: word characters and `!`).
fn py_str_repr(s: &str) -> String {
    if s.contains('\'') && !s.contains('"') {
        format!("\"{s}\"")
    } else {
        format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

// ---------------------------------------------------------------------------------------
// composer.py (`get_single_node`): undefined aliases, duplicate anchors, one document.

fn compose(p: &mut Parser) -> R<()> {
    p.get_event()?; // StreamStart
    let mut document = None;
    if p.peek_event()?.ev != Ev::StreamEnd {
        document = Some(compose_document(p)?);
    }
    if p.peek_event()?.ev != Ev::StreamEnd {
        let e = p.get_event()?;
        return Err(err(
            Some("expected a single document in the stream"),
            document,
            "but found another document".into(),
            e.start,
        ));
    }
    Ok(())
}

/// The document's root node start mark. Iterative (upstream's composer recurses; a deep
/// document must not overflow the stack here).
fn compose_document(p: &mut Parser) -> R<Mark> {
    p.get_event()?; // DocumentStart
    let mut anchors: BTreeMap<String, Mark> = BTreeMap::new();
    let mut root = None;
    let mut depth = 0usize;
    loop {
        let e = p.peek_event()?;
        match &e.ev {
            Ev::SequenceEnd | Ev::MappingEnd => {
                p.get_event()?;
                depth -= 1;
            }
            Ev::Alias(a) => {
                if !anchors.contains_key(a) {
                    return Err(err(
                        None,
                        None,
                        format!("found undefined alias {}", py_str_repr(a)),
                        e.start,
                    ));
                }
                p.get_event()?;
            }
            Ev::Scalar(anchor) | Ev::SequenceStart(anchor) | Ev::MappingStart(anchor) => {
                if let Some(a) = anchor {
                    if let Some(first) = anchors.get(a) {
                        return Err(err(
                            Some(&format!(
                                "found duplicate anchor {}; first occurrence",
                                py_str_repr(a)
                            )),
                            Some(*first),
                            "second occurrence".into(),
                            e.start,
                        ));
                    }
                }
                p.get_event()?;
                if let Some(a) = anchor {
                    anchors.insert(a.clone(), e.start);
                }
                if !matches!(e.ev, Ev::Scalar(_)) {
                    depth += 1;
                }
            }
            _ => unreachable!("only node events inside a document"),
        }
        root.get_or_insert(e.start);
        if depth == 0 {
            break;
        }
    }
    p.get_event()?; // DocumentEnd
    Ok(root.expect("a root node"))
}

#[cfg(test)]
mod tests {
    use super::check;

    #[test]
    fn valid_streams_pass() {
        for ok in [
            "",
            "a: 1\nb: [1, 2, {c: d}]\n",
            "- !Ref x\n- !GetAtt a.b\n- &x 1\n- *x\n",
            "k: |\n  text\n  more\nz: >-\n  folded\n",
            "%YAML 1.1\n---\na: 'it''s'\nb: \"\\u00e9\\n\"\n",
            "? complex\n: value\n",
            "a:\n- 1\n- 2\n",
        ] {
            assert_eq!(check(ok), Ok(()), "{ok:?}");
        }
    }

    #[test]
    fn pyyaml_error_text() {
        // Recorded from PyYAML 6.0.3 `str(exc)`.
        assert_eq!(
            check("{bad\n").unwrap_err(),
            "while parsing a flow mapping\n  in \"<unicode string>\", line 1, column 1:\n    {bad\n    ^\nexpected ',' or '}', but got '<stream end>'\n  in \"<unicode string>\", line 2, column 1:\n    \n    ^"
        );
        assert_eq!(
            check("a: b: c\n").unwrap_err(),
            "mapping values are not allowed here\n  in \"<unicode string>\", line 1, column 5:\n    a: b: c\n        ^"
        );
        // `chr(0x110000)`'s ValueError; U+10FFFF itself is fine.
        assert_eq!(
            check("a: \"\\U00110000\"\n").unwrap_err(),
            "chr() arg not in range(0x110000)"
        );
        assert_eq!(check("a: \"\\U0010FFFF\"\n"), Ok(()));
        assert_eq!(
            check("a: \x01\n").unwrap_err(),
            "unacceptable character #x0001: special characters are not allowed\n  in \"<unicode string>\", position 3"
        );
        assert_eq!(
            check("a: *nope\n").unwrap_err(),
            "found undefined alias 'nope'\n  in \"<unicode string>\", line 1, column 4:\n    a: *nope\n       ^"
        );
    }
}
