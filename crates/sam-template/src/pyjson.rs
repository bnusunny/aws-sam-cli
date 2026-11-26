//! Byte-for-byte Python `json.dumps` over a [`serde_json::Value`].
//!
//! Every hash-derived logical ID upstream (`LogicalIdGenerator`, API deployment IDs,
//! Lambda version IDs, connector and state-machine IDs) is a SHA-1 of `json.dumps`
//! output, and `deep_sort_lists` in the translator test harness orders dicts by it, so
//! the exact bytes matter:
//!
//! * `ensure_ascii=True` (default) writes every character outside `' '..='~'` as a
//!   lowercase `\uXXXX` escape (surrogate pairs above the BMP), `\b \f \n \r \t` short
//!   forms; with `ensure_ascii=False` only `"`, `\` and C0 controls are escaped;
//! * floats are written as Python `repr(float)` (`1.0`, `1e-05`, `1e+16`), ints as ints;
//! * separators default to `", "` / `": "`, or `","` / `": "` when `indent` is set;
//! * `sort_keys` orders keys by code point (Rust `str` order is the same).

use serde_json::{Map, Number, Value};

/// Arguments of `json.dumps` that change its output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpOptions {
    pub sort_keys: bool,
    pub ensure_ascii: bool,
    /// `indent=`: `None` is a single line; `Some("  ")` is `indent=2`.
    pub indent: Option<String>,
    /// `separators=(item, key)`; `None` takes Python's default for the `indent` setting.
    pub separators: Option<(String, String)>,
}

impl Default for DumpOptions {
    /// `json.dumps(v)` with no keyword arguments.
    fn default() -> Self {
        DumpOptions {
            sort_keys: false,
            ensure_ascii: true,
            indent: None,
            separators: None,
        }
    }
}

impl DumpOptions {
    /// `json.dumps(v, separators=(",", ":"), sort_keys=True)`: the logical-ID hash input.
    pub fn compact_sorted() -> Self {
        DumpOptions {
            sort_keys: true,
            separators: Some((",".into(), ":".into())),
            ..Default::default()
        }
    }

    /// `json.dumps(v, sort_keys=True)`: what `deep_sort_lists` compares dicts by.
    pub fn sorted() -> Self {
        DumpOptions {
            sort_keys: true,
            ..Default::default()
        }
    }

    /// `json.dumps(v, indent=n)`.
    pub fn indented(n: usize) -> Self {
        DumpOptions {
            indent: Some(" ".repeat(n)),
            ..Default::default()
        }
    }
}

/// Python `json.dumps(value, **opts)`.
pub fn dumps(value: &Value, opts: &DumpOptions) -> String {
    let (item, key) = match &opts.separators {
        Some((i, k)) => (i.as_str(), k.as_str()),
        None if opts.indent.is_some() => (",", ": "),
        None => (", ", ": "),
    };
    let mut w = Writer {
        opts,
        item,
        key,
        out: String::new(),
    };
    w.value(value, 0);
    w.out
}

/// `json.dumps(value, separators=(",", ":"), sort_keys=True)`.
pub fn dumps_compact_sorted(value: &Value) -> String {
    dumps(value, &DumpOptions::compact_sorted())
}

struct Writer<'a> {
    opts: &'a DumpOptions,
    item: &'a str,
    key: &'a str,
    out: String,
}

impl Writer<'_> {
    fn newline(&mut self, level: usize) {
        if let Some(ind) = &self.opts.indent {
            self.out.push('\n');
            for _ in 0..level {
                self.out.push_str(ind);
            }
        }
    }

    fn value(&mut self, v: &Value, level: usize) {
        match v {
            Value::Null => self.out.push_str("null"),
            Value::Bool(true) => self.out.push_str("true"),
            Value::Bool(false) => self.out.push_str("false"),
            Value::Number(n) => self.out.push_str(&number_repr(n)),
            Value::String(s) => self.string(s),
            Value::Array(a) => {
                if a.is_empty() {
                    self.out.push_str("[]");
                    return;
                }
                self.out.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(self.item);
                    }
                    self.newline(level + 1);
                    self.value(x, level + 1);
                }
                self.newline(level);
                self.out.push(']');
            }
            Value::Object(m) => self.object(m, level),
        }
    }

    fn object(&mut self, m: &Map<String, Value>, level: usize) {
        if m.is_empty() {
            self.out.push_str("{}");
            return;
        }
        let mut entries: Vec<(&String, &Value)> = m.iter().collect();
        if self.opts.sort_keys {
            entries.sort_by(|a, b| a.0.cmp(b.0));
        }
        self.out.push('{');
        for (i, (k, v)) in entries.into_iter().enumerate() {
            if i > 0 {
                self.out.push_str(self.item);
            }
            self.newline(level + 1);
            self.string(k);
            self.out.push_str(self.key);
            self.value(v, level + 1);
        }
        self.newline(level);
        self.out.push('}');
    }

    fn string(&mut self, s: &str) {
        write_string(&mut self.out, s, self.opts.ensure_ascii);
    }
}

/// A JSON string literal as Python's encoder writes it.
pub fn write_string(out: &mut String, s: &str, ensure_ascii: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => push_u(out, c as u32),
            c if ensure_ascii && !(' '..='~').contains(&c) => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    push_u(out, u32::from(*unit));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_u(out: &mut String, unit: u32) {
    out.push_str(&format!("\\u{unit:04x}"));
}

/// `repr()` of the Python object a JSON number loads as (`int` or `float`).
pub fn number_repr(n: &Number) -> String {
    if let Some(i) = n.as_i64() {
        i.to_string()
    } else if let Some(u) = n.as_u64() {
        u.to_string()
    } else {
        float_repr(n.as_f64().unwrap_or(f64::NAN))
    }
}

/// Python `repr(float)` (the shortest round-tripping digits, `format_float_short` with
/// `'r'`): fixed notation when the decimal exponent is in `-4 < e <= 16`, else
/// `d.ddde±XX` with at least two exponent digits. Non-finite values give Python's
/// `json.dumps` spellings `Infinity`, `-Infinity`, `NaN`.
pub fn float_repr(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    let mut sci = format!("{:e}", f.abs()); // shortest digits, e.g. "1.5e-5"
                                            // When several shortest strings round-trip (an exact decimal tie such as
                                            // 1326886527249370.25), Rust may pick either; Python picks the correctly rounded
                                            // (half-even) one. Re-round to the same digit count and keep it if it round-trips.
    let ndigits = sci
        .split_once('e')
        .map_or(0, |(m, _)| m.chars().filter(char::is_ascii_digit).count());
    if ndigits > 1 {
        let exact = format!("{:.*e}", ndigits - 1, f.abs());
        if exact.parse::<f64>() == Ok(f.abs()) {
            sci = exact;
        }
    }
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let mant = mant.trim_end_matches('0').trim_end_matches('.');
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let exp: i32 = exp.parse().unwrap_or(0);
    let decpt = exp + 1;
    let mut out = String::new();
    if f.is_sign_negative() {
        out.push('-');
    }
    let nd = digits.len() as i32;
    if decpt <= -4 || decpt > 16 {
        out.push_str(&digits[..1]);
        if nd > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let e = decpt - 1;
        out.push_str(&format!("e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs()));
    } else if decpt <= 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', (-decpt) as usize));
        out.push_str(&digits);
    } else if decpt >= nd {
        out.push_str(&digits);
        out.extend(std::iter::repeat_n('0', (decpt - nd) as usize));
        out.push_str(".0");
    } else {
        out.push_str(&digits[..decpt as usize]);
        out.push('.');
        out.push_str(&digits[decpt as usize..]);
    }
    out
}

/// Python `json.loads` (sam-cli's `yaml_parse` first try, `object_pairs_hook=OrderedDict`).
/// Beyond strict JSON, Python accepts the bare tokens `NaN`, `Infinity` and `-Infinity`,
/// and reads a float literal past the `f64` range (`1e400`) as `inf`; serde_json refuses
/// all of these. A duplicate key keeps its first position and its last value in both.
// shortcut: the JSON value model cannot hold a non-finite float, so `NaN`, `Infinity`
// and `-Infinity` load as those strings (what the YAML path gave this text before the
// PyYAML check); validate matches, but build/package write the string (`NaN`) where
// Python writes the float (`.nan`). Upgrade if the value model gains non-finite floats.
pub fn loads(text: &str) -> serde_json::Result<Value> {
    match serde_json::from_str(text) {
        Ok(v) => Ok(v),
        Err(e) => match quote_non_finite(text) {
            Some(fixed) => serde_json::from_str(&fixed),
            None => Err(e),
        },
    }
}

/// `text` with every non-finite number in a value position written as a JSON string, or
/// `None` when there is none. Only value positions are touched (Python refuses the
/// tokens as object keys); anything else malformed is left for serde_json to refuse.
fn quote_non_finite(text: &str) -> Option<String> {
    let b = text.as_bytes();
    let mut out = String::new();
    let mut last = 0;
    let mut stack: Vec<u8> = Vec::new();
    let mut want_value = true;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b' ' | b'\t' | b'\n' | b'\r' => i += 1,
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
                want_value = false;
            }
            c @ (b'{' | b'[') => {
                stack.push(c);
                want_value = c == b'[';
                i += 1;
            }
            b'}' | b']' => {
                stack.pop();
                want_value = false;
                i += 1;
            }
            b':' => {
                want_value = true;
                i += 1;
            }
            b',' => {
                want_value = stack.last() == Some(&b'[');
                i += 1;
            }
            _ if want_value => {
                let rest = &text[i..];
                let tok = ["NaN", "Infinity", "-Infinity"]
                    .into_iter()
                    .find(|t| rest.starts_with(t))
                    .map(|t| (t.len(), t))
                    .or_else(|| {
                        let n = json_number_len(rest.as_bytes());
                        let lit = &rest[..n];
                        let f = (n > 0 && lit.contains(['.', 'e', 'E']))
                            .then(|| lit.parse::<f64>().ok())
                            .flatten()
                            .filter(|f| f.is_infinite())?;
                        Some((n, if f > 0.0 { "Infinity" } else { "-Infinity" }))
                    });
                match tok {
                    Some((n, s)) => {
                        out.push_str(&text[last..i]);
                        out.push('"');
                        out.push_str(s);
                        out.push('"');
                        i += n;
                        last = i;
                    }
                    None => {
                        // Another literal (`true`, a number): step over it.
                        i += 1;
                        while i < b.len()
                            && (b[i].is_ascii_alphanumeric() || b"+-.".contains(&b[i]))
                        {
                            i += 1;
                        }
                    }
                }
                want_value = false;
            }
            _ => i += 1,
        }
    }
    if last == 0 {
        return None;
    }
    out.push_str(&text[last..]);
    Some(out)
}

/// Length of the JSON number (`-?(0|[1-9]\d*)(\.\d+)?([eE][-+]?\d+)?`) at the start of
/// `b`, or 0.
fn json_number_len(b: &[u8]) -> usize {
    let digits = |from: usize| b[from..].iter().take_while(|c| c.is_ascii_digit()).count();
    let mut i = usize::from(b.first() == Some(&b'-'));
    match b.get(i) {
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => i += digits(i),
        _ => return 0,
    }
    if b.get(i) == Some(&b'.') {
        let n = digits(i + 1);
        if n == 0 {
            return 0;
        }
        i += 1 + n;
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        if matches!(b.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        let n = digits(j);
        if n == 0 {
            return 0;
        }
        i = j + n;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn loads_accepts_what_python_json_accepts() {
        let v = loads("{\n\t\"a\": NaN, \"b\": [Infinity, -Infinity, 1e400, -1.5E+999, 1e-400],\n\t\"c\": \"NaN\"}").unwrap();
        assert_eq!(
            v,
            json!({"a": "NaN", "b": ["Infinity", "-Infinity", "Infinity", "-Infinity", 0.0], "c": "NaN"})
        );
        // Python refuses these too, so they go on to the YAML loader.
        for bad in [
            "{NaN: 1}",
            "{\"a\": nan}",
            "{\"a\": +Infinity}",
            "{\"a\": 1.e400}",
            "{\"a\": NaN,}",
            "[NaNx]",
            "{\"a\": 1} NaN",
        ] {
            assert!(loads(bad).is_err(), "{bad}");
        }
        // A duplicate key: first position, last value (OrderedDict from pairs).
        let v = loads("{\"a\": 1, \"b\": NaN, \"a\": 3}").unwrap();
        assert_eq!(serde_json::to_string(&v).unwrap(), r#"{"a":3,"b":"NaN"}"#);
    }

    #[test]
    fn float_repr_matches_python() {
        let cases = [
            (1.0, "1.0"),
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1e-5, "1e-05"),
            (0.0001, "0.0001"),
            (1e16, "1e+16"),
            (1e15, "1000000000000000.0"),
            (123456789012345678.0, "1.2345678901234568e+17"),
            (0.1, "0.1"),
            (1.5e-7, "1.5e-07"),
            (2.5, "2.5"),
            (-12.25, "-12.25"),
            (1e100, "1e+100"),
            (5e-324, "5e-324"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
            (0.30000000000000004, "0.30000000000000004"),
            (9999999999999998.0, "9999999999999998.0"),
            // Exact ties between two 17-digit candidates: Python rounds half to even.
            (1326886527249370.2, "1326886527249370.2"),
        ];
        for (f, want) in cases {
            assert_eq!(float_repr(f), want, "{f:?}");
        }
    }

    #[test]
    fn default_separators_and_ascii() {
        let v = json!({"b": [1, 2.0, "é😀\u{7f}"], "a": {"x": null, "y": true}});
        assert_eq!(
            dumps(&v, &DumpOptions::default()),
            r#"{"b": [1, 2.0, "\u00e9\ud83d\ude00\u007f"], "a": {"x": null, "y": true}}"#
        );
        assert_eq!(
            dumps(&v, &DumpOptions::compact_sorted()),
            r#"{"a":{"x":null,"y":true},"b":[1,2.0,"\u00e9\ud83d\ude00\u007f"]}"#
        );
        let raw = DumpOptions {
            ensure_ascii: false,
            ..Default::default()
        };
        assert_eq!(
            dumps(&json!("é\u{7f}\u{1}\"\\"), &raw),
            "\"é\u{7f}\\u0001\\\"\\\\\""
        );
    }

    #[test]
    fn indent() {
        let v = json!({"a": [1, {}], "b": []});
        assert_eq!(
            dumps(&v, &DumpOptions::indented(2)),
            "{\n  \"a\": [\n    1,\n    {}\n  ],\n  \"b\": []\n}"
        );
    }

    #[test]
    fn sort_keys_is_code_point_order() {
        let v = json!({"b": 1, "B": 2, "é": 3, "a": 4, "\u{ffff}": 5, "😀": 6});
        assert_eq!(
            dumps(&v, &DumpOptions::compact_sorted()),
            r#"{"B":2,"a":4,"b":1,"\u00e9":3,"\uffff":5,"\ud83d\ude00":6}"#
        );
    }
}
