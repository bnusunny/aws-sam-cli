//! The text of the error CPython 3.12's `json.loads` (C scanner, `strict=True`) raises for a
//! document, so `cookiecutter.json` decode failures read like upstream's
//! `ContextDecodingException`. Only the error is computed here; a valid document is parsed by
//! serde_json.
//!
//! `str(JSONDecodeError)` is `"<msg>: line L column C (char P)"`, with `P` a code point index.
//! A file that is not UTF-8 fails earlier, with `str(UnicodeDecodeError)` ([`utf8_error`]).
//!
//! shortcut: `NaN`, `Infinity` and `-Infinity`, which Python accepts, are reported as valid
//! here but serde_json then rejects them; upgrade if a template uses them.

/// `str(JSONDecodeError)` for `text`, or `None` when Python would decode it.
pub fn decode_error(text: &str) -> Option<String> {
    let s: Vec<char> = text.chars().collect();
    let fail = |msg: &str, pos: usize| Some(format_error(&s, msg, pos));
    if s.first() == Some(&'\u{feff}') {
        return fail("Unexpected UTF-8 BOM (decode using utf-8-sig)", 0);
    }
    let p = Scanner { s: &s };
    let start = p.ws(0);
    match p.value(start) {
        Err((msg, pos)) => fail(msg, pos),
        Ok(end) => {
            let end = p.ws(end);
            if end != s.len() {
                return fail("Extra data", end);
            }
            None
        }
    }
}

fn format_error(s: &[char], msg: &str, pos: usize) -> String {
    let before = &s[..pos.min(s.len())];
    let line = before.iter().filter(|c| **c == '\n').count() + 1;
    let col = match before.iter().rposition(|c| *c == '\n') {
        Some(nl) => pos - nl,
        None => pos + 1,
    };
    format!("{msg}: line {line} column {col} (char {pos})")
}

type Res = Result<usize, (&'static str, usize)>;

struct Scanner<'a> {
    s: &'a [char],
}

impl Scanner<'_> {
    fn at(&self, i: usize) -> Option<char> {
        self.s.get(i).copied()
    }

    fn ws(&self, mut i: usize) -> usize {
        while matches!(self.at(i), Some(' ' | '\t' | '\n' | '\r')) {
            i += 1;
        }
        i
    }

    fn lit(&self, i: usize, word: &str) -> bool {
        word.chars()
            .enumerate()
            .all(|(k, c)| self.at(i + k) == Some(c))
    }

    /// `scan_once`: a value at `i`; `Ok` is the index after it.
    fn value(&self, i: usize) -> Res {
        let expecting = Err(("Expecting value", i));
        match self.at(i) {
            None => expecting,
            Some('"') => self.string(i + 1),
            Some('{') => self.object(i + 1),
            Some('[') => self.array(i + 1),
            Some('n') if self.lit(i, "null") => Ok(i + 4),
            Some('t') if self.lit(i, "true") => Ok(i + 4),
            Some('f') if self.lit(i, "false") => Ok(i + 5),
            Some('N') if self.lit(i, "NaN") => Ok(i + 3),
            Some('I') if self.lit(i, "Infinity") => Ok(i + 8),
            Some('-') if self.lit(i + 1, "Infinity") => Ok(i + 9),
            Some(_) => self.number(i).map_or(expecting, Ok),
        }
    }

    /// `-?(0|[1-9]\d*)(\.\d+)?([eE][-+]?\d+)?`, matched as far as it goes.
    fn number(&self, i: usize) -> Option<usize> {
        let digit = |j: usize| self.at(j).is_some_and(|c| c.is_ascii_digit());
        let mut j = i;
        if self.at(j) == Some('-') {
            j += 1;
        }
        match self.at(j) {
            Some('0') => j += 1,
            Some('1'..='9') => {
                while digit(j) {
                    j += 1;
                }
            }
            _ => return None,
        }
        if self.at(j) == Some('.') && digit(j + 1) {
            j += 1;
            while digit(j) {
                j += 1;
            }
        }
        if matches!(self.at(j), Some('e' | 'E')) {
            let mut k = j + 1;
            if matches!(self.at(k), Some('+' | '-')) {
                k += 1;
            }
            if digit(k) {
                while digit(k) {
                    k += 1;
                }
                j = k;
            }
        }
        Some(j)
    }

    /// `scanstring` from just after the opening quote at `i - 1`.
    fn string(&self, i: usize) -> Res {
        let begin = i - 1;
        let mut j = i;
        loop {
            let Some(c) = self.at(j) else {
                return Err(("Unterminated string starting at", begin));
            };
            match c {
                '"' => return Ok(j + 1),
                '\\' => {
                    let Some(e) = self.at(j + 1) else {
                        return Err(("Unterminated string starting at", begin));
                    };
                    if e == 'u' {
                        let hex_start = j + 2;
                        if hex_start + 4 >= self.s.len() {
                            return Err(("Invalid \\uXXXX escape", hex_start - 1));
                        }
                        if !(hex_start..hex_start + 4).all(|k| self.s[k].is_ascii_hexdigit()) {
                            return Err(("Invalid \\uXXXX escape", hex_start - 1));
                        }
                        j = hex_start + 4;
                        // A high surrogate followed by `\u`: its low half must be hex too.
                        let v = u32::from_str_radix(
                            &self.s[hex_start..hex_start + 4].iter().collect::<String>(),
                            16,
                        )
                        .unwrap_or(0);
                        if (0xD800..0xDC00).contains(&v)
                            && j + 6 < self.s.len()
                            && self.at(j) == Some('\\')
                            && self.at(j + 1) == Some('u')
                        {
                            if !(j + 2..j + 6).all(|k| self.s[k].is_ascii_hexdigit()) {
                                return Err(("Invalid \\uXXXX escape", j + 1));
                            }
                            j += 6;
                        }
                        continue;
                    }
                    if !matches!(e, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') {
                        return Err(("Invalid \\escape", j));
                    }
                    j += 2;
                }
                c if (c as u32) < 0x20 => return Err(("Invalid control character at", j)),
                _ => j += 1,
            }
        }
    }

    fn object(&self, i: usize) -> Res {
        let mut i = self.ws(i);
        if self.at(i) == Some('}') {
            return Ok(i + 1);
        }
        loop {
            if self.at(i) != Some('"') {
                return Err(("Expecting property name enclosed in double quotes", i));
            }
            i = self.ws(self.string(i + 1)?);
            if self.at(i) != Some(':') {
                return Err(("Expecting ':' delimiter", i));
            }
            i = self.ws(self.value(self.ws(i + 1))?);
            match self.at(i) {
                Some('}') => return Ok(i + 1),
                Some(',') => i = self.ws(i + 1),
                _ => return Err(("Expecting ',' delimiter", i)),
            }
        }
    }

    fn array(&self, i: usize) -> Res {
        let mut i = self.ws(i);
        if self.at(i) == Some(']') {
            return Ok(i + 1);
        }
        loop {
            i = self.ws(self.value(i)?);
            match self.at(i) {
                Some(']') => return Ok(i + 1),
                Some(',') => i = self.ws(i + 1),
                _ => return Err(("Expecting ',' delimiter", i)),
            }
        }
    }
}

/// `str(UnicodeDecodeError)` of `bytes.decode('utf-8')` for invalid UTF-8.
pub fn utf8_error(bytes: &[u8], e: &std::str::Utf8Error) -> String {
    let pos = e.valid_up_to();
    let b = bytes[pos];
    let reason = match e.error_len() {
        None => "unexpected end of data",
        Some(_) => {
            // A lead byte CPython accepts, followed by a byte it does not.
            if matches!(b, 0xC2..=0xF4) {
                "invalid continuation byte"
            } else {
                "invalid start byte"
            }
        }
    };
    let n = bytes.len() - pos;
    if e.error_len().is_none() && n > 1 {
        return format!(
            "'utf-8' codec can't decode bytes in position {pos}-{}: {reason}",
            bytes.len() - 1
        );
    }
    format!("'utf-8' codec can't decode byte 0x{b:02x} in position {pos}: {reason}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each message as CPython 3.12 prints it (checked with `python3 -I -c 'import json; ...'`).
    #[test]
    fn messages_match_cpython() {
        let cases: &[(&str, Option<&str>)] = &[
            (
                "{bad",
                Some("Expecting property name enclosed in double quotes: line 1 column 2 (char 1)"),
            ),
            ("", Some("Expecting value: line 1 column 1 (char 0)")),
            (
                "{\"a\": 1,}",
                Some("Expecting property name enclosed in double quotes: line 1 column 9 (char 8)"),
            ),
            ("[1,]", Some("Expecting value: line 1 column 4 (char 3)")),
            (
                "{\"a\" 1}",
                Some("Expecting ':' delimiter: line 1 column 6 (char 5)"),
            ),
            (
                "{\"a\": 1 \"b\": 2}",
                Some("Expecting ',' delimiter: line 1 column 9 (char 8)"),
            ),
            (
                "{\"a\": \"x",
                Some("Unterminated string starting at: line 1 column 7 (char 6)"),
            ),
            (
                "{\"a\": \"\t\"}",
                Some("Invalid control character at: line 1 column 8 (char 7)"),
            ),
            (
                "{\"a\": \"\\q\"}",
                Some("Invalid \\escape: line 1 column 8 (char 7)"),
            ),
            (
                "{\"a\": \"\\u12x4\"}",
                Some("Invalid \\uXXXX escape: line 1 column 9 (char 8)"),
            ),
            ("{}\n{}", Some("Extra data: line 2 column 1 (char 3)")),
            (
                "{\n  \"é\": 1,\n  x}",
                Some(
                    "Expecting property name enclosed in double quotes: line 3 column 3 (char 14)",
                ),
            ),
            (
                "\u{feff}{}",
                Some("Unexpected UTF-8 BOM (decode using utf-8-sig): line 1 column 1 (char 0)"),
            ),
            (
                "{\"a\": -}",
                Some("Expecting value: line 1 column 7 (char 6)"),
            ),
            (
                "{\"a\": 1.}",
                Some("Expecting ',' delimiter: line 1 column 8 (char 7)"),
            ),
            ("{\"a\": [1, 2], \"b\": {\"c\": null}}", None),
            (
                " {\"a\": 1e5, \"b\": -0.5E-3, \"c\": \"\\ud83d\\ude00\"} \n",
                None,
            ),
        ];
        for (text, want) in cases {
            assert_eq!(decode_error(text).as_deref(), *want, "{text:?}");
        }
    }

    #[test]
    fn utf8_errors_match_cpython() {
        let check = |b: &[u8], want: &str| {
            let e = std::str::from_utf8(b).unwrap_err();
            assert_eq!(utf8_error(b, &e), want, "{b:?}");
        };
        check(
            b"{\xff}",
            "'utf-8' codec can't decode byte 0xff in position 1: invalid start byte",
        );
        check(
            b"{\xe4x}",
            "'utf-8' codec can't decode byte 0xe4 in position 1: invalid continuation byte",
        );
        check(
            b"{\xe4\xb8",
            "'utf-8' codec can't decode bytes in position 1-2: unexpected end of data",
        );
        check(
            b"{\xe4",
            "'utf-8' codec can't decode byte 0xe4 in position 1: unexpected end of data",
        );
    }
}
