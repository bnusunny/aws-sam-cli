//! `json.dumps(json.loads(body), ensure_ascii=False)` for RIE responses, written straight from
//! the input text so numbers keep Python's semantics: integers are unbounded (no `f64`
//! detour), floats are `repr(float(text))`. A value tree is not needed: each value is emitted
//! as soon as it is parsed.
//!
//! Python behaviours kept: `-0` loads as int `0`; `NaN`/`Infinity`/`-Infinity` are accepted;
//! a UTF-8 BOM is skipped (`json.detect_encoding` -> `utf-8-sig`); a duplicate key keeps its
//! first position and its last value (dict insertion); control characters inside strings are
//! errors (`strict=True`).
//!
//! shortcut: bodies Python can load but Rust strings cannot hold (lone surrogates such as
//! `"\ud800"`), UTF-16/32 bodies, nesting deeper than [`MAX_DEPTH`] return `None` (the caller
//! prints the raw body); upgrade if a runtime is ever seen sending them.

use std::collections::HashMap;

use sam_template::pyjson::{float_repr, write_string};

const MAX_DEPTH: usize = 512;

/// The Python re-dump of `body`, or `None` when Python's `json.loads` would reject it.
pub fn redump(body: &[u8]) -> Option<String> {
    let body = body.strip_prefix("\u{feff}".as_bytes()).unwrap_or(body);
    let text = std::str::from_utf8(body).ok()?;
    run(text, false, ", ")
}

/// `json.dumps(json.loads(text), separators=(",", ":"))` (ensure_ascii on) for a `str`
/// (no BOM skipping: `json.loads` rejects a BOM in a `str`), or `None` when it does not load.
pub fn redump_str_compact(text: &str) -> Option<String> {
    run(text, true, ",")
}

fn run(text: &str, ensure_ascii: bool, item: &'static str) -> Option<String> {
    let mut p = Parser {
        s: text.as_bytes(),
        i: 0,
        depth: 0,
        ensure_ascii,
        item,
        key: if item == "," { ":" } else { ": " },
    };
    p.ws();
    let out = p.value()?;
    p.ws();
    (p.i == p.s.len()).then_some(out)
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    depth: usize,
    ensure_ascii: bool,
    item: &'static str,
    key: &'static str,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn eat(&mut self, lit: &str) -> bool {
        let hit = self.s[self.i..].starts_with(lit.as_bytes());
        if hit {
            self.i += lit.len();
        }
        hit
    }

    fn value(&mut self) -> Option<String> {
        for lit in ["null", "true", "false", "NaN", "Infinity", "-Infinity"] {
            if self.eat(lit) {
                return Some(lit.into());
            }
        }
        match self.peek()? {
            b'{' | b'[' => {
                self.depth += 1;
                if self.depth > MAX_DEPTH {
                    return None;
                }
                let r = if self.peek() == Some(b'{') {
                    self.object()
                } else {
                    self.array()
                };
                self.depth -= 1;
                r
            }
            b'"' => {
                let s = self.string()?;
                let mut out = String::new();
                write_string(&mut out, &s, self.ensure_ascii);
                Some(out)
            }
            _ => self.number(),
        }
    }

    fn object(&mut self) -> Option<String> {
        self.i += 1;
        let mut items: Vec<(String, String)> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        self.ws();
        if self.eat("}") {
            return Some("{}".into());
        }
        loop {
            if self.peek() != Some(b'"') {
                return None;
            }
            let key = self.string()?;
            self.ws();
            if !self.eat(":") {
                return None;
            }
            self.ws();
            let v = self.value()?;
            match index.get(&key) {
                Some(&at) => items[at].1 = v,
                None => {
                    index.insert(key.clone(), items.len());
                    items.push((key, v));
                }
            }
            self.ws();
            if self.eat("}") {
                break;
            }
            if !self.eat(",") {
                return None;
            }
            self.ws();
        }
        let mut out = String::from("{");
        for (n, (k, v)) in items.iter().enumerate() {
            if n > 0 {
                out.push_str(self.item);
            }
            write_string(&mut out, k, self.ensure_ascii);
            out.push_str(self.key);
            out.push_str(v);
        }
        out.push('}');
        Some(out)
    }

    fn array(&mut self) -> Option<String> {
        self.i += 1;
        let mut out = String::from("[");
        self.ws();
        if self.eat("]") {
            return Some("[]".into());
        }
        loop {
            self.ws();
            out.push_str(&self.value()?);
            self.ws();
            if self.eat("]") {
                break;
            }
            if !self.eat(",") {
                return None;
            }
            out.push_str(self.item);
        }
        out.push(']');
        Some(out)
    }

    /// `json.scanner.NUMBER_RE`: `(-?(?:0|[1-9]\d*))(\.\d+)?([eE][-+]?\d+)?`.
    fn number(&mut self) -> Option<String> {
        let start = self.i;
        let digits = |p: &mut Self| {
            let d = p.i;
            while p.peek().is_some_and(|c| c.is_ascii_digit()) {
                p.i += 1;
            }
            p.i > d
        };
        self.eat("-");
        if !self.eat("0") && !digits(self) {
            return None;
        }
        let int_end = self.i;
        if self.peek() == Some(b'.') {
            self.i += 1;
            if !digits(self) {
                return None;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if !digits(self) {
                return None;
            }
        }
        let text = std::str::from_utf8(&self.s[start..self.i]).ok()?;
        if self.i == int_end {
            // `str(int(text))`: JSON ints have no leading zeros, so only `-0` changes.
            return Some(if text == "-0" {
                "0".into()
            } else {
                text.into()
            });
        }
        Some(float_repr(text.parse::<f64>().ok()?))
    }

    fn string(&mut self) -> Option<String> {
        self.i += 1;
        let mut out = String::new();
        loop {
            let start = self.i;
            while self
                .peek()
                .is_some_and(|c| c != b'"' && c != b'\\' && c >= 0x20)
            {
                self.i += 1;
            }
            out.push_str(std::str::from_utf8(&self.s[start..self.i]).ok()?);
            match self.peek()? {
                b'"' => {
                    self.i += 1;
                    return Some(out);
                }
                b'\\' => {
                    self.i += 1;
                    let c = self.peek()?;
                    self.i += 1;
                    match c {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            let cp = if (0xD800..0xDC00).contains(&hi) && self.eat("\\u") {
                                let lo = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return None;
                                }
                                0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                            } else {
                                hi
                            };
                            out.push(char::from_u32(cp)?);
                        }
                        _ => return None,
                    }
                }
                _ => return None, // control character
            }
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        let h = self.s.get(self.i..self.i + 4)?;
        let v = u32::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()?;
        if !h.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        self.i += 4;
        Some(v)
    }
}
