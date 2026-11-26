//! tomlkit 0.15.1's syntax errors (`tomlkit/parser.py`, `source.py`, `exceptions.py`;
//! MIT, see `NOTICE`), so a malformed `samconfig.toml` reads as upstream's
//! `str(ParseError)` (`"<message> at line <l> col <c>"`, with tomlkit's own line/column
//! arithmetic).
//!
//! [`check`] walks the text through the same recursive-descent parser and returns the
//! first error. Values are not built, only the table structure [`container`] needs for
//! tomlkit's container errors (`Key "x" already exists.`, `Redefinition of an existing
//! table`): positioned like a `ParseError` where `parse()` wraps the append, bare where
//! upstream raises them unwrapped (inside a table or an inline table).
//
// The input is the decoded text with universal newlines (`Path.read_text()`).

use std::sync::LazyLock;

use regex::Regex;

mod container;
use container::{Item, Tbl, C, K};

const EOF: char = '\0';
const MAX_NESTING_DEPTH: usize = 100;

/// tomlkit's error text for `text`, or `Ok(())` when its parser accepts the syntax.
pub fn check(text: &str) -> Result<(), String> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut p = P::new(&text);
    p.parse()
}

type R<T> = Result<T, String>;

#[derive(Clone, Copy)]
struct Saved {
    idx: usize,
    current: char,
    marker: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Str {
    Basic,
    Literal,
    MultiBasic,
    MultiLiteral,
}

impl Str {
    fn unit(self) -> char {
        match self {
            Str::Basic | Str::MultiBasic => '"',
            Str::Literal | Str::MultiLiteral => '\'',
        }
    }
    fn multiline(self) -> bool {
        matches!(self, Str::MultiBasic | Str::MultiLiteral)
    }
    fn basic(self) -> bool {
        matches!(self, Str::Basic | Str::MultiBasic)
    }
    fn toggle(self) -> Str {
        match self {
            Str::Basic => Str::MultiBasic,
            Str::Literal => Str::MultiLiteral,
            Str::MultiBasic => Str::Basic,
            Str::MultiLiteral => Str::Literal,
        }
    }
}

struct P {
    s: Vec<char>,
    idx: usize,
    current: char,
    marker: usize,
    aot_stack: Vec<Vec<String>>,
    depth: usize,
}

/// Python `repr()` of a string (the characters tomlkit reports).
fn repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (0x7f..=0xa0).contains(&(c as u32)) || c == '\u{ad}' => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            c if matches!(
                c,
                '\u{2028}' | '\u{2029}' | '\u{feff}' | '\u{200b}'..='\u{200f}'
            ) =>
            {
                out.push_str(&format!("\\u{:04x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn ctrl_message(code: u32, kind: &str) -> String {
    format!(
        "Control characters (codes less than 0x1f and 0x7f) are not allowed in {kind}, use \\u00{}{:x} instead",
        if code < 16 { "0" } else { "" },
        code
    )
}

impl P {
    fn new(text: &str) -> Self {
        let s: Vec<char> = text.chars().collect();
        let current = s.first().copied().unwrap_or(EOF);
        P {
            s,
            idx: 0,
            current,
            marker: 0,
            aot_stack: Vec::new(),
            depth: 0,
        }
    }

    // source.py
    fn save(&self) -> Saved {
        Saved {
            idx: self.idx,
            current: self.current,
            marker: self.marker,
        }
    }
    fn restore(&mut self, st: Saved, marker: bool) {
        self.idx = st.idx;
        self.current = st.current;
        if marker {
            self.marker = st.marker;
        }
    }
    fn inc(&mut self) -> bool {
        if self.idx + 1 < self.s.len() {
            self.idx += 1;
            self.current = self.s[self.idx];
            return true;
        }
        self.idx = self.s.len();
        self.current = EOF;
        false
    }
    /// `inc(exception=UnexpectedEofError)`.
    fn inc_eof(&mut self) -> R<()> {
        if self.inc() {
            Ok(())
        } else {
            Err(self.error("Unexpected end of file"))
        }
    }
    fn inc_n(&mut self, n: usize) -> bool {
        (0..n).all(|_| self.inc())
    }
    fn advance(&mut self, stop: impl Fn(char) -> bool) -> bool {
        let mut i = self.idx;
        while i < self.s.len() && !stop(self.s[i]) {
            i += 1;
        }
        if i < self.s.len() {
            self.idx = i;
            self.current = self.s[i];
            true
        } else {
            self.idx = self.s.len();
            self.current = EOF;
            false
        }
    }
    fn advance_while(&mut self, set: &str) -> bool {
        self.advance(|c| !set.contains(c))
    }
    fn consume(&mut self, chars: &str, mut min: i64, mut max: i64) -> R<()> {
        while chars.contains(self.current) && max != 0 {
            min -= 1;
            max -= 1;
            if !self.inc() {
                break;
            }
        }
        if min > 0 {
            return Err(self.unexpected(self.current));
        }
        Ok(())
    }
    fn end(&self) -> bool {
        self.idx >= self.s.len()
    }
    fn mark(&mut self) {
        self.marker = self.idx;
    }
    fn extract(&self) -> String {
        let end = self.idx.min(self.s.len());
        self.s[self.marker.min(end)..end].iter().collect()
    }
    fn slice(&self, from: usize) -> String {
        let end = self.idx.min(self.s.len());
        self.s[from.min(end)..end].iter().collect()
    }

    /// `Source._to_linecol` (over `str.splitlines()`).
    fn linecol(&self) -> (usize, usize) {
        let mut lines = Vec::new();
        let mut start = 0;
        let mut i = 0;
        let n = self.s.len();
        while i < n {
            let c = self.s[i];
            if matches!(
                c,
                '\n' | '\r'
                    | '\x0b'
                    | '\x0c'
                    | '\x1c'
                    | '\x1d'
                    | '\x1e'
                    | '\u{85}'
                    | '\u{2028}'
                    | '\u{2029}'
            ) {
                lines.push(i - start);
                i += if c == '\r' && i + 1 < n && self.s[i + 1] == '\n' {
                    2
                } else {
                    1
                };
                start = i;
            } else {
                i += 1;
            }
        }
        if start < n {
            lines.push(n - start);
        }
        let mut cur = 0;
        for (i, len) in lines.iter().enumerate() {
            if cur + len + 1 > self.idx {
                return (i + 1, self.idx - cur);
            }
            cur += len + 1;
        }
        (lines.len(), 0)
    }

    fn error(&self, message: impl std::fmt::Display) -> String {
        let (line, col) = self.linecol();
        format!("{message} at line {line} col {col}")
    }
    fn unexpected(&self, c: char) -> String {
        self.error(format!("Unexpected character: {}", repr(&c.to_string())))
    }
    fn ctrl(&self, code: u32, kind: &str) -> String {
        self.error(ctrl_message(code, kind))
    }

    // parser.py
    fn parse(&mut self) -> R<()> {
        let mut body = C::default();
        while !self.end() {
            if self.current == '[' {
                break;
            }
            match self.parse_item()? {
                None => break,
                Some(Some(key)) => body
                    .append_kv(&key, Item::Value, true)
                    .map_err(|e| self.error(e))?,
                Some(None) => {}
            }
            self.mark();
        }
        while !self.end() {
            let (key, value) = self.parse_table(None)?;
            body.append(K::new(&key), value, true)
                .map_err(|e| self.error(e))?;
        }
        Ok(())
    }

    /// `_parse_item`: `None` where upstream returns `None` (a table header),
    /// `Some(None)` for whitespace or a comment, else the key-value pair's key.
    fn parse_item(&mut self) -> R<Option<Option<Vec<String>>>> {
        self.mark();
        let st = self.save();
        loop {
            let c = self.current;
            if c == '\n' {
                self.inc();
                return Ok(Some(None));
            } else if " \t\r".contains(c) && c != EOF {
                if c == '\r' {
                    let s2 = self.save();
                    if !self.inc() || self.current != '\n' {
                        return Err(self.ctrl(0x0d, "documents"));
                    }
                    self.restore(s2, false);
                }
                if !self.inc() {
                    return Ok(Some(None));
                }
            } else if c == '#' {
                self.parse_comment_trail(true)?;
                return Ok(Some(None));
            } else if c == '[' {
                return Ok(None);
            } else {
                self.restore(st, false);
                break;
            }
        }
        self.parse_key_value(true).map(|k| Some(Some(k)))
    }

    fn parse_comment_trail(&mut self, parse_trail: bool) -> R<()> {
        if self.end() {
            return Ok(());
        }
        self.mark();
        loop {
            let c = self.current;
            if c == '\n' {
                break;
            } else if c == '#' {
                self.mark();
                self.inc();
                while !self.end() && !"\n\r".contains(self.current) {
                    let code = self.current as u32;
                    if code == 0x7f || (code <= 0x1f && code != 0x09) {
                        return Err(self.ctrl(code, "comments"));
                    }
                    if !self.inc() {
                        break;
                    }
                }
                self.mark();
                break;
            } else if " \t\r".contains(c) && c != EOF {
                if c == '\r' {
                    let s2 = self.save();
                    if !self.inc() || self.current != '\n' {
                        return Err(self.ctrl(0x0d, "comments"));
                    }
                    self.restore(s2, false);
                }
                self.inc();
            } else {
                return Err(self.unexpected(c));
            }
            if self.end() {
                break;
            }
        }
        if parse_trail {
            self.advance_while(" \t");
            if self.current == '\r' {
                let s2 = self.save();
                if !self.inc() || self.current != '\n' {
                    return Err(self.ctrl(0x0d, "documents"));
                }
                self.restore(s2, false);
                self.inc();
            }
            if self.current == '\n' {
                self.inc();
            }
        }
        Ok(())
    }

    /// `_parse_key_value`: the key's parts (the value is never a `Table`).
    fn parse_key_value(&mut self, parse_comment: bool) -> R<Vec<String>> {
        self.mark();
        self.advance_while(" \t");
        let key = self.parse_key()?;
        self.mark();
        let mut found_equals = self.current == '=';
        while "= \t".contains(self.current) && self.current != EOF && self.inc() {
            if self.current == '=' {
                if found_equals {
                    return Err(self.unexpected('='));
                }
                found_equals = true;
            }
        }
        if !found_equals {
            return Err(self.unexpected(self.current));
        }
        self.parse_value()?;
        if parse_comment {
            self.parse_comment_trail(true)?;
        }
        Ok(key)
    }

    /// `_parse_key`: the key's parts.
    fn parse_key(&mut self) -> R<Vec<String>> {
        let mut parts = vec![self.parse_simple_key()?];
        let mut fragments = 1;
        while self.current == '.' {
            fragments += 1;
            if fragments > MAX_NESTING_DEPTH {
                return Err(self.error(format!(
                    "TOML key nested more than {MAX_NESTING_DEPTH} levels deep"
                )));
            }
            self.inc();
            parts.push(self.parse_simple_key()?);
        }
        Ok(parts)
    }

    fn parse_simple_key(&mut self) -> R<String> {
        self.mark();
        self.advance_while(" \t");
        if self.current == '"' || self.current == '\'' {
            let delim = if self.current == '"' {
                Str::Basic
            } else {
                Str::Literal
            };
            let (t, value) = self.parse_string(delim)?;
            if t.multiline() {
                let unit = t.unit().to_string().repeat(3);
                return Err(self.error(format!("Unexpected character: {}", repr(&unit))));
            }
            self.mark();
            self.advance_while(" \t");
            Ok(value)
        } else {
            self.advance(|c| !(c.is_ascii_alphanumeric() || "-_ \t".contains(c)));
            let original = self.extract();
            let key = original
                .trim_matches(|c: char| c.is_whitespace())
                .to_owned();
            if key.is_empty() {
                return Err(self.error("Empty key"));
            }
            if key.contains(' ') || key.contains('\t') {
                return Err(self.error(format!("Invalid key \"{key}\"")));
            }
            Ok(key)
        }
    }

    fn peek(&mut self, n: usize) -> String {
        let st = self.save();
        let mut buf = String::new();
        for _ in 0..n {
            if !" \t\n\r#,]}\0".contains(self.current) {
                buf.push(self.current);
                self.inc();
                continue;
            }
            break;
        }
        self.restore(st, false);
        buf
    }

    fn parse_value(&mut self) -> R<()> {
        self.mark();
        let c = self.current;
        const NUM_STOP: &str = " \t\n\r#,]}";
        if c == '"' {
            self.parse_string(Str::Basic).map(|_| ())
        } else if c == '\'' {
            self.parse_string(Str::Literal).map(|_| ())
        } else if c == 't' || c == 'f' {
            let word = if c == 't' { "true" } else { "false" };
            for ch in word.chars() {
                self.consume(&ch.to_string(), 1, 1)?;
            }
            Ok(())
        } else if c == '[' || c == '{' {
            self.depth += 1;
            let r = if self.depth > MAX_NESTING_DEPTH {
                Err(self.error(format!(
                    "TOML value nested more than {MAX_NESTING_DEPTH} levels deep"
                )))
            } else if c == '[' {
                self.parse_array()
            } else {
                self.parse_inline_table()
            };
            self.depth -= 1;
            r
        } else if c == '+'
            || c == '-'
            || ["+inf", "-inf", "inf", "+nan", "-nan", "nan"].contains(&self.peek(4).as_str())
        {
            self.advance(|c| NUM_STOP.contains(c));
            let raw = self.extract();
            if valid_number(&raw) {
                Ok(())
            } else {
                Err(self.error("Invalid number"))
            }
        } else if c.is_ascii_digit() {
            self.advance(|c| NUM_STOP.contains(c));
            let raw = self.extract();
            if let Some(m) = RFC_3339_LOOSE.captures(&raw) {
                let (date, time) = (m.name("date").is_some(), m.name("time").is_some());
                if date && time {
                    return match parse_rfc3339(&raw) {
                        Some(Rfc::DateTime) => Ok(()),
                        _ => Err(self.error("Invalid datetime")),
                    };
                }
                if date {
                    if parse_rfc3339(&raw) != Some(Rfc::Date) {
                        return Err(self.error("Invalid date"));
                    }
                    self.mark();
                    self.advance(|c| "\t\n\r#,]}".contains(c));
                    let time_raw = self.extract();
                    let time_part = time_raw.trim_end();
                    if time_part.is_empty() {
                        return Ok(());
                    }
                    return match parse_rfc3339(&format!("{raw}{time_part}")) {
                        Some(Rfc::DateTime) => Ok(()),
                        // shortcut: upstream's `assert isinstance(dt, datetime)` (an
                        // AssertionError) reads as "Invalid date" here.
                        _ => Err(self.error("Invalid date")),
                    };
                }
                if time {
                    return match parse_rfc3339(&raw) {
                        Some(Rfc::Time) => Ok(()),
                        _ => Err(self.error("Invalid time")),
                    };
                }
            }
            if valid_number(&raw) {
                Ok(())
            } else {
                Err(self.error("Invalid number"))
            }
        } else {
            Err(self.unexpected(c))
        }
    }

    fn parse_array(&mut self) -> R<()> {
        self.inc_eof()?;
        let mut prev_value = false;
        loop {
            let mark = self.idx;
            self.consume(" \t\n\r", 0, -1)?;
            let indent = self.slice(mark);
            if indent.contains('\n') || indent.contains('\r') {
                continue;
            }
            if self.current == '#' {
                self.parse_comment_trail(false)?;
                continue;
            }
            if !indent.is_empty() {
                continue;
            }
            if !prev_value && self.current != ']' {
                self.parse_value()?;
                prev_value = true;
                continue;
            }
            if prev_value && self.current == ',' {
                self.inc_eof()?;
                prev_value = false;
                continue;
            }
            if self.current == ']' {
                self.inc();
                break;
            }
            return Err(self.unexpected(self.current));
        }
        Ok(())
    }

    fn parse_inline_table(&mut self) -> R<()> {
        self.inc_eof()?;
        // `elems.add(key, val)`: its errors are not wrapped in a ParseError.
        let mut elems = C::default();
        let mut expect_key = true;
        loop {
            loop {
                self.consume(" \t\n\r", 0, -1)?;
                if self.current != '#' {
                    break;
                }
                self.parse_comment_trail(false)?;
            }
            if self.current == '}' {
                self.inc();
                break;
            }
            if expect_key {
                if self.current == ',' {
                    return Err(self.unexpected(','));
                }
                let key = self.parse_key_value(false)?;
                elems.append_kv(&key, Item::Value, true)?;
                expect_key = false;
                continue;
            }
            if self.current != ',' {
                return Err(self.unexpected(self.current));
            }
            self.inc_eof()?;
            expect_key = true;
        }
        Ok(())
    }

    fn parse_escaped_char(&mut self, multiline: bool) -> R<()> {
        const WS: &str = " \t\n\r";
        if multiline && WS.contains(self.current) && self.current != EOF {
            let mut tmp = String::new();
            while WS.contains(self.current) && self.current != EOF {
                tmp.push(self.current);
                self.inc_eof()?;
            }
            if !tmp.contains('\n') {
                return Err(self.invalid_char_in_string());
            }
            return Ok(());
        }
        if "btnfre\"\\".contains(self.current) && self.current != EOF {
            return self.inc_eof();
        }
        if self.current == 'u' || self.current == 'U' {
            let n = if self.current == 'U' { 8 } else { 4 };
            if let Some(len) = self.peek_code(n, true) {
                self.inc_n(len + 1);
                return Ok(());
            }
            return Err(self.error("Invalid unicode value"));
        }
        if self.current == 'x' {
            if let Some(len) = self.peek_code(2, false) {
                self.inc_n(len + 1);
                return Ok(());
            }
            return Err(self.error("Invalid unicode value"));
        }
        Err(self.invalid_char_in_string())
    }

    fn invalid_char_in_string(&self) -> String {
        self.error(format!(
            "Invalid character {} in string",
            repr(&self.current.to_string())
        ))
    }

    /// `_peek_unicode` / `_peek_hex`: the escape's digit count when it is a valid one.
    fn peek_code(&mut self, n: usize, unicode: bool) -> Option<usize> {
        let st = self.save();
        self.inc();
        self.mark();
        let out = if !self.inc_n(n) {
            None
        } else {
            let ext = self.extract();
            if !ext.chars().all(|c| c.is_ascii_hexdigit()) {
                None
            } else {
                let cp = u32::from_str_radix(&ext, 16).unwrap_or(u32::MAX);
                let ok = if unicode {
                    !(0xD800..=0xDFFF).contains(&cp) && cp <= 0x10FFFF
                } else {
                    true
                };
                ok.then_some(ext.chars().count())
            }
        };
        self.restore(st, true);
        out
    }

    /// `_parse_string`: the string type it ended up as and its (unescaped) key text.
    fn parse_string(&mut self, mut delim: Str) -> R<(Str, String)> {
        self.inc_eof()?;
        if self.current == delim.unit() {
            if !self.inc() || self.current != delim.unit() {
                return Ok((delim, String::new()));
            }
            self.inc_eof()?;
            delim = delim.toggle();
        }
        self.mark();
        let mut value = String::new();
        if delim.multiline() {
            if self.current == '\n' {
                self.inc_eof()?;
            } else {
                let mut cur = self.current.to_string();
                let st = self.save();
                if self.inc() {
                    cur.push(self.current);
                }
                self.restore(st, false);
                if cur == "\r\n" {
                    for _ in 0..2 {
                        self.inc_eof()?;
                    }
                }
            }
        }
        let ctrl_single = |c: char| (c as u32) < 0x20 && c != '\t' || c == '\x7f';
        let ctrl_multi = |c: char| (c as u32) < 0x20 && !"\t\n\r".contains(c) || c == '\x7f';
        let mut escaped = false;
        loop {
            let code = self.current as u32;
            let bad_ctrl = !escaped
                && (code == 0x7f
                    || (code <= 0x1f
                        && if delim.multiline() {
                            ![0x09, 0x0a, 0x0d].contains(&code)
                        } else {
                            code != 0x09
                        }));
            if bad_ctrl {
                return Err(self.ctrl(code, "strings"));
            } else if delim.multiline() && !escaped && self.current == '\r' {
                let st = self.save();
                if !self.inc() || self.current != '\n' {
                    return Err(self.ctrl(0x0d, "strings"));
                }
                self.restore(st, false);
                value.push(self.current);
                self.inc_eof()?;
            } else if !escaped && self.current == delim.unit() {
                if delim.multiline() {
                    let mut close = 0;
                    while self.current == delim.unit() {
                        close += 1;
                        self.inc();
                    }
                    if close < 3 {
                        continue;
                    }
                    if close >= 6 {
                        return Err(self.invalid_char_in_string());
                    }
                    return Ok((delim, value));
                }
                self.inc();
                return Ok((delim, value));
            } else if delim.basic() && escaped {
                // shortcut: escapes are validated, not decoded, so a quoted key's text keeps
                // them; keys only feed the AoT/child-table comparisons.
                self.parse_escaped_char(delim.multiline())?;
                escaped = false;
            } else if delim.basic() && self.current == '\\' {
                escaped = true;
                self.inc_eof()?;
            } else {
                let start = self.idx;
                let basic = delim.basic();
                let multi = delim.multiline();
                let unit = delim.unit();
                self.advance(|c| {
                    let ctrl = if multi { ctrl_multi(c) } else { ctrl_single(c) };
                    ctrl || c == unit || (basic && c == '\\') || (multi && c == '\r')
                });
                if self.end() {
                    return Err(self.error("Unexpected end of file"));
                }
                value.push_str(&self.slice(start));
            }
        }
    }

    /// `_parse_table`: the key to append the result under (the first name part below
    /// `parent`), and the table (or array of tables).
    fn parse_table(&mut self, parent: Option<&[String]>) -> R<(String, Item)> {
        self.inc();
        if self.end() {
            return Err(self.error("Unexpected end of file"));
        }
        let mut is_aot = false;
        if self.current == '[' {
            if !self.inc() {
                return Err(self.error("Unexpected end of file"));
            }
            is_aot = true;
        }
        let full_key = self.table_key()?;
        if self.end() {
            return Err(self.error("Unexpected end of file"));
        } else if self.current != ']' {
            return Err(self.unexpected(self.current));
        }
        let parent_len = parent.map_or(0, <[String]>::len);
        let name_len = full_key.len().saturating_sub(parent_len);
        self.inc();
        if is_aot {
            if self.end() {
                return Err(self.error("Unexpected end of file"));
            } else if self.current != ']' {
                return Err(self.unexpected(self.current));
            }
            self.inc();
        }
        self.parse_comment_trail(true)?;
        let name_parts = full_key[parent_len.min(full_key.len())..].to_vec();
        // The innermost table: the one the body below fills. Upstream raw-appends it to
        // its fresh parents first; here the parents are built once it is complete.
        let mut table = Tbl::new(is_aot, Some(false));
        while !self.end() {
            match self.parse_item()? {
                Some(Some(key)) => table.raw_append(&key, Item::Value)?,
                Some(None) => {}
                // `_parse_item` returns `None` only on a `[`.
                None => {
                    let (_, next) = self.peek_table()?;
                    if is_child(&full_key, &next) {
                        let (k, v) = self.parse_table(Some(&full_key))?;
                        table.raw_append(&[k], v)?;
                        while !self.end() {
                            let (_, next) = self.peek_table()?;
                            if !is_child(&full_key, &next) {
                                break;
                            }
                            let (k, v) = self.parse_table(Some(&full_key))?;
                            table.raw_append(&[k], v)?;
                        }
                    }
                    break;
                }
            }
        }
        table.c.finish()?;
        let key = name_parts.first().cloned().unwrap_or_default();
        if name_len > 1 {
            // `[a.b.c]` below `parent`: a super table per missing level.
            let n = name_parts.len();
            let mut inner = if is_aot {
                Item::Aot(vec![table])
            } else {
                Item::Table(table)
            };
            let mut child_key = name_parts[n - 1].clone();
            for j in (1..n - 1).rev() {
                let mut t = Tbl::new(false, Some(true));
                t.raw_append(&[child_key], inner)?;
                inner = Item::Table(t);
                child_key = name_parts[j].clone();
            }
            let first_in_aot = self
                .aot_stack
                .iter()
                .any(|k| k.len() == 1 && k[0] == name_parts[0]);
            let mut outer = Tbl::new(is_aot && first_in_aot, Some(true));
            outer.raw_append(&[child_key], inner)?;
            return Ok((key, Item::Table(outer)));
        }
        if is_aot && self.aot_stack.last().is_none_or(|top| *top != full_key) {
            return Ok((key, self.parse_aot(table, &full_key)?));
        }
        Ok((key, Item::Table(table)))
    }

    /// `_parse_key` in a table header (`EmptyKeyError` becomes `Empty table name`).
    fn table_key(&mut self) -> R<Vec<String>> {
        self.parse_key().map_err(|e| {
            if e.starts_with("Empty key at line ") {
                self.error("Empty table name")
            } else {
                e
            }
        })
    }

    fn peek_table(&mut self) -> R<(bool, Vec<String>)> {
        let st = self.save();
        self.inc();
        let mut is_aot = false;
        if self.current == '[' {
            self.inc();
            is_aot = true;
        }
        let key = self.table_key();
        self.restore(st, true);
        Ok((is_aot, key?))
    }

    fn parse_aot(&mut self, first: Tbl, name: &[String]) -> R<Item> {
        let mut payload = vec![first];
        self.aot_stack.push(name.to_vec());
        while !self.end() {
            let (is_aot, next) = self.peek_table()?;
            if is_aot && next == name {
                if let (_, Item::Table(t)) = self.parse_table(Some(name))? {
                    payload.push(t);
                }
            } else {
                break;
            }
        }
        self.aot_stack.pop();
        Ok(Item::Aot(payload))
    }
}

fn is_child(parent: &[String], child: &[String]) -> bool {
    parent != child && child.len() >= parent.len() && parent == &child[..parent.len()]
}

static RFC_3339_LOOSE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?P<date>[0-9]{4}-[0-9]{2}-[0-9]{2})?((?P<sep>[Tt ])?(?P<time>[0-9]{2}:[0-9]{2}(:[0-9]{2}(\.[0-9]+)?)?)(?P<tz>([Zz])|([\+\-]([01][0-9]|2[0-3]):([0-5][0-9])))?)?$").unwrap()
});
static RFC_3339_DATETIME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?P<year>[0-9]{4})-(?P<month>0[1-9]|1[012])-(?P<day>0[1-9]|[12][0-9]|3[01])[Tt ](?P<hour>[01][0-9]|2[0-3]):(?P<minute>[0-5][0-9])(:(?P<second>[0-5][0-9]|60)(\.[0-9]+)?)?(([Zz])|([\+\-]([01][0-9]|2[0-3]):([0-5][0-9])))?$").unwrap()
});
static RFC_3339_DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9]+)-(0[1-9]|1[012])-(0[1-9]|[12][0-9]|3[01])$").unwrap());
static RFC_3339_TIME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([01][0-9]|2[0-3]):([0-5][0-9])(:(?P<second>[0-5][0-9]|60)(\.[0-9]+)?)?$")
        .unwrap()
});

#[derive(Debug, PartialEq)]
enum Rfc {
    DateTime,
    Date,
    Time,
}

/// `tomlkit._utils.parse_rfc3339` and the `datetime`/`date`/`time` constructor checks
/// (`None` where either raises `ValueError`).
fn parse_rfc3339(s: &str) -> Option<Rfc> {
    let valid_date = |y: &str, m: &str, d: &str| {
        let (y, m, d): (u64, u32, u32) = (y.parse().ok()?, m.parse().ok()?, d.parse().ok()?);
        let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
        let days = match m {
            2 if leap => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        };
        ((1..=9999).contains(&y) && d <= days).then_some(())
    };
    let second_ok = |c: &regex::Captures| c.name("second").is_none_or(|s| s.as_str() != "60");
    if let Some(c) = RFC_3339_DATETIME.captures(s) {
        valid_date(&c["year"], &c["month"], &c["day"])?;
        return second_ok(&c).then_some(Rfc::DateTime);
    }
    if let Some(c) = RFC_3339_DATE.captures(s) {
        valid_date(&c[1], &c[2], &c[3])?;
        return Some(Rfc::Date);
    }
    if let Some(c) = RFC_3339_TIME.captures(s) {
        return second_ok(&c).then_some(Rfc::Time);
    }
    None
}

/// `Parser._parse_number(raw) is not None`.
fn valid_number(raw: &str) -> bool {
    let (sign, raw) = match raw.strip_prefix(['+', '-']) {
        Some(r) => (true, r),
        None => (false, raw),
    };
    if raw.chars().count() > 1
        && ((raw.starts_with('0')
            && !["0.", "0o", "0x", "0b", "0e"]
                .iter()
                .any(|p| raw.starts_with(p)))
            || (sign && raw.starts_with('.')))
    {
        return false;
    }
    if sign && ["0o", "0x", "0b"].iter().any(|p| raw.starts_with(p)) {
        return false;
    }
    let (digit, base): (fn(char) -> bool, u32) = if raw.starts_with("0b") {
        (|c| c == '0' || c == '1', 2)
    } else if raw.starts_with("0o") {
        (|c| ('0'..='7').contains(&c), 8)
    } else if raw.starts_with("0x") {
        (|c| c.is_ascii_hexdigit(), 16)
    } else {
        (|c| c.is_ascii_digit(), 10)
    };
    // `re.sub("(?i)(?<=d)_(?=d)", "", raw).lower()`
    let chars: Vec<char> = raw.chars().collect();
    let mut clean = String::new();
    for (i, &c) in chars.iter().enumerate() {
        let between = i > 0
            && i + 1 < chars.len()
            && digit(chars[i - 1].to_ascii_lowercase())
            && digit(chars[i + 1].to_ascii_lowercase());
        if !(c == '_' && between) {
            clean.extend(c.to_lowercase());
        }
    }
    if clean.contains('_') {
        return false;
    }
    if clean.ends_with('.')
        || (!clean.starts_with("0x") && clean.split('e').next().unwrap_or("").ends_with('.'))
    {
        return false;
    }
    // `int(sign + clean, base)`
    let body = match base {
        2 => clean.strip_prefix("0b").unwrap_or(&clean),
        8 => clean.strip_prefix("0o").unwrap_or(&clean),
        16 => clean.strip_prefix("0x").unwrap_or(&clean),
        _ => clean.as_str(),
    };
    if !body.is_empty() && body.chars().all(|c| c.is_digit(base)) {
        return true;
    }
    // `float(sign + clean)`
    static FLOAT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(([0-9]+\.?[0-9]*|\.[0-9]+)(e[+-]?[0-9]+)?|inf|infinity|nan)$").unwrap()
    });
    base == 10
        && (clean.contains('.') || clean.contains('e') || clean == "inf" || clean == "nan")
        && FLOAT.is_match(&clean)
}

#[cfg(test)]
mod tests {
    use super::check;

    #[test]
    fn tomlkit_error_text() {
        // Recorded from tomlkit 0.15.1 `str(ParseError)`.
        assert_eq!(
            check("version = [\n").unwrap_err(),
            "Unexpected character: '\\x00' at line 1 col 0"
        );
        assert_eq!(check("version = 0.1\n[default]\nx = 1\n"), Ok(()));
    }

    /// `tests/data/tomlkit_container.json`: random duplicate-key / table / AoT / dotted-key
    /// shapes with tomlkit's verdict (`tests/data/tomlkit_container_gen.py`). A
    /// `<semantic:...>` row is a container error tomlkit raises outside a `ParseError`
    /// (so without a position); `<lazy:...>` rows fail only once the document is read.
    #[test]
    fn container_errors_match_tomlkit() {
        let cases: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../../tests/data/tomlkit_container.json")).unwrap();
        let mut failures = Vec::new();
        for c in &cases {
            let want = c["tomlkit"].as_str();
            if want.is_some_and(|w| w.starts_with("<lazy:") || w.starts_with("<crash:")) {
                continue;
            }
            let want = want.map(|w| {
                w.strip_prefix("<semantic:")
                    .and_then(|w| w.strip_suffix('>'))
                    .unwrap_or(w)
            });
            let text = c["toml"].as_str().unwrap();
            let got = check(text).err();
            if got.as_deref() != want {
                failures.push(format!("{text:?}\n  rust:    {got:?}\n  tomlkit: {want:?}"));
            }
        }
        assert!(
            failures.is_empty(),
            "{} of {} differ:\n{}",
            failures.len(),
            cases.len(),
            failures
                .iter()
                .take(30)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    /// `tests/data/tomlkit_errors.json`: tomlkit's own result for hand-written and mutated
    /// samconfig files (`tests/data/tomlkit_errors_gen.py`).
    #[test]
    fn errors_match_tomlkit() {
        let cases: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../../tests/data/tomlkit_errors.json")).unwrap();
        let mut failures = Vec::new();
        for c in &cases {
            let want = c["tomlkit"].as_str();
            if want == Some("<semantic>") {
                continue;
            }
            let text = c["toml"].as_str().unwrap();
            let got = check(text).err();
            if got.as_deref() != want {
                failures.push(format!("{text:?}\n  rust:    {got:?}\n  tomlkit: {want:?}"));
            }
        }
        assert!(
            failures.is_empty(),
            "{} of {} differ:\n{}",
            failures.len(),
            cases.len(),
            failures.join("\n")
        );
    }
}
