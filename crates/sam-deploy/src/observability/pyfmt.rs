//! The Python formatting the observability output depends on: `json.dumps` (default
//! separators, `ensure_ascii`, `indent=2`), `repr(float)`, `datetime.isoformat()` /
//! `str(datetime)` of UTC times, and click's ANSI styling (`click.style`, `strip_ansi`).

use serde_json::Value;

/// `repr(float)`: the shortest round-tripping digits, positional for exponents in
/// `[-4, 16)`, else `d.ddde+XX`; whole numbers keep `.0`.
pub fn py_float(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0.0" } else { "0.0" }.into();
    }
    // `{:e}` is the shortest representation: `d[.ddd]e<exp>`.
    let s = format!("{f:e}");
    let (mant, exp) = s.split_once('e').unwrap_or((&s, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let neg = mant.starts_with('-');
    let digits: String = mant.chars().filter(char::is_ascii_digit).collect();
    let sign = if neg { "-" } else { "" };
    if (-4..16).contains(&exp) {
        let n = digits.len() as i32;
        let body = if exp >= 0 {
            if n > exp + 1 {
                format!(
                    "{}.{}",
                    &digits[..(exp + 1) as usize],
                    &digits[(exp + 1) as usize..]
                )
            } else {
                format!("{}{}.0", digits, "0".repeat((exp + 1 - n) as usize))
            }
        } else {
            format!("0.{}{}", "0".repeat((-exp - 1) as usize), digits)
        };
        format!("{sign}{body}")
    } else {
        let m = if digits.len() > 1 {
            format!("{}.{}", &digits[..1], &digits[1..])
        } else {
            digits
        };
        let es = if exp < 0 { "-" } else { "+" };
        format!("{sign}{m}e{es}{:02}", exp.abs())
    }
}

/// A JSON number as Python prints the value `json.loads` made of it.
pub fn py_number(n: &serde_json::Number) -> String {
    if n.is_f64() {
        py_float(n.as_f64().unwrap_or(0.0))
    } else {
        n.to_string()
    }
}

/// `json.dumps(s)` of a string (`ensure_ascii=True`).
pub fn py_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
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
            c if (c as u32) < 0x20 || (c as u32) > 0x7e && (c as u32) != 0x7f => {
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{u:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `json.dumps(v)`: `", "` / `": "` separators.
pub fn py_json(v: &Value) -> String {
    let mut out = String::new();
    write_json(v, None, 0, &mut out);
    out
}

/// `json.dumps(v, indent=2)`.
pub fn py_json_indent(v: &Value) -> String {
    let mut out = String::new();
    write_json(v, Some(2), 0, &mut out);
    out
}

fn write_json(v: &Value, indent: Option<usize>, level: usize, out: &mut String) {
    let (item_sep, nl) = match indent {
        Some(n) => (
            ",".to_string(),
            format!("\n{}", " ".repeat(n * (level + 1))),
        ),
        None => (", ".to_string(), String::new()),
    };
    let close_nl = match indent {
        Some(n) => format!("\n{}", " ".repeat(n * level)),
        None => String::new(),
    };
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&py_number(n)),
        Value::String(s) => out.push_str(&py_json_str(s)),
        Value::Array(a) => {
            if a.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(&item_sep);
                }
                out.push_str(&nl);
                write_json(x, indent, level + 1, out);
            }
            out.push_str(&close_nl);
            out.push(']');
        }
        Value::Object(m) => {
            if m.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (i, (k, x)) in m.iter().enumerate() {
                if i > 0 {
                    out.push_str(&item_sep);
                }
                out.push_str(&nl);
                out.push_str(&py_json_str(k));
                out.push_str(": ");
                write_json(x, indent, level + 1, out);
            }
            out.push_str(&close_nl);
            out.push('}');
        }
    }
}

/// Days since 1970-01-01 -> (year, month, day).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// (year, month, day) -> days since 1970-01-01.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `datetime.isoformat()` of a UTC time in microseconds since the epoch, with `sep`
/// between date and time (`T` for isoformat, ` ` for `str()`); microseconds only when
/// non-zero, as Python.
pub fn iso_micros(us: i64, sep: char) -> String {
    let secs = us.div_euclid(1_000_000);
    let frac = us.rem_euclid(1_000_000);
    let (y, mo, d) = civil_from_days(secs.div_euclid(86_400));
    let sod = secs.rem_euclid(86_400);
    let mut s = format!(
        "{y:04}-{mo:02}-{d:02}{sep}{:02}:{:02}:{:02}",
        sod / 3600,
        sod % 3600 / 60,
        sod % 60
    );
    if frac != 0 {
        s.push_str(&format!(".{frac:06}"));
    }
    s
}

/// `samcli.lib.utils.time.timestamp_to_iso(ms)`: an aware UTC `isoformat()`.
pub fn timestamp_to_iso(ms: i64) -> String {
    format!("{}+00:00", iso_micros(ms * 1000, 'T'))
}

/// Python's `datetime.fromtimestamp(secs)` (a float) to microseconds, rounded half-even
/// like CPython.
pub fn secs_to_micros(secs: f64) -> i64 {
    let us = secs * 1_000_000.0;
    let r = us.round();
    if (us - us.trunc()).abs() == 0.5 && (r as i64) % 2 != 0 {
        (r - us.signum()) as i64
    } else {
        r as i64
    }
}

/// `click.style(msg, fg=<color>)`.
pub fn fg(msg: &str, color: &str) -> String {
    let code = match color {
        "red" => 31,
        "green" => 32,
        "yellow" => 33,
        "cyan" => 36,
        "white" => 37,
        _ => 39,
    };
    format!("\x1b[{code}m{msg}\x1b[0m")
}

/// `click.style(msg, underline=True)`.
pub fn underline(msg: &str) -> String {
    format!("\x1b[4m{msg}\x1b[0m")
}

/// `click._compat.strip_ansi`: what `click.echo` does when stdout is not a terminal.
pub fn strip_ansi(s: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\x1b\[[;?0-9]*[a-zA-Z]").expect("static regex"))
        .replace_all(s, "")
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn floats_print_like_python_repr() {
        assert_eq!(py_float(2.5), "2.5");
        assert_eq!(py_float(1.0), "1.0");
        assert_eq!(py_float(100.0), "100.0");
        assert_eq!(py_float(1704067260.05), "1704067260.05");
        assert_eq!(py_float(0.0001), "0.0001");
        assert_eq!(py_float(0.00001), "1e-05");
        assert_eq!(py_float(1e16), "1e+16");
        assert_eq!(py_float(1.5e16), "1.5e+16");
        assert_eq!(py_float(-0.512), "-0.512");
    }

    #[test]
    fn json_dumps_matches_python() {
        let v = json!({"a": [1, 2.5, true, null], "é": "x\"\n", "e": {}, "f": []});
        assert_eq!(
            py_json(&v),
            r#"{"a": [1, 2.5, true, null], "\u00e9": "x\"\n", "e": {}, "f": []}"#
        );
        assert_eq!(
            py_json_indent(&json!({"a": [1, {"b": 2}]})),
            "{\n  \"a\": [\n    1,\n    {\n      \"b\": 2\n    }\n  ]\n}"
        );
        assert_eq!(py_json_str("😀"), r#""\ud83d\ude00""#);
    }

    #[test]
    fn iso_times() {
        assert_eq!(
            timestamp_to_iso(1704067201500),
            "2024-01-01T00:00:01.500000+00:00"
        );
        assert_eq!(timestamp_to_iso(1704067200000), "2024-01-01T00:00:00+00:00");
        assert_eq!(days_from_civil(2024, 1, 1), 19723);
        assert_eq!(strip_ansi(&fg("x\n", "red")), "x\n");
    }
}
