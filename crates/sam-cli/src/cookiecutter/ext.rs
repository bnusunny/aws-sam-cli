//! cookiecutter 2.7.1's default Jinja2 extensions (`cookiecutter/extensions.py`), which every
//! template gets: the `jsonify` and `slugify` filters, the `random_ascii_string` and `uuid4`
//! globals, and the `{% now %}` tag (`TimeExtension`, arrow-based). Plus the checks on a
//! template's `_extensions` list and `_jinja2_env_vars`.
//!
//! `{% now %}` is not a minijinja tag: [`rewrite_now_tags`] turns each one into a
//! `{{ __cc_now(...) }}` / `{{ __cc_shift(...) }}` call before parsing.

use std::path::Path;

use minijinja::value::{Kwargs, Rest};
use minijinja::{Environment, Error, ErrorKind, Value};

use super::slug_tables;
use super::CcError;

/// The default extension classes, by import path (always loaded upstream).
const DEFAULTS: &[&str] = &[
    "cookiecutter.extensions.JsonifyExtension",
    "cookiecutter.extensions.RandomStringExtension",
    "cookiecutter.extensions.SlugifyExtension",
    "cookiecutter.extensions.TimeExtension",
    "cookiecutter.extensions.UUIDExtension",
];

/// Jinja2's own extensions whose syntax minijinja always accepts (`do`, `break`/`continue`).
const JINJA_BUILTIN: &[&str] = &[
    "jinja2.ext.do",
    "jinja2.ext.loopcontrols",
    "jinja2.ext.DoExtension",
    "jinja2.ext.LoopControlExtension",
];

/// `ExtensionLoaderMixin`: checks a template's `_extensions` as `import_string` would.
/// `Ok` when every entry is one the port provides; an entry naming a module that Python
/// could not import fails with cookiecutter's `UnknownExtension` text; an entry that is a
/// Python module shipped in the template (`repo_dir` is on `sys.path` upstream) is
/// [`CcError::PythonExtension`]: sam-rs has no Python runtime by design.
pub fn check_extensions(exts: &[String], repo_dir: &Path) -> Result<(), CcError> {
    for ext in exts {
        if DEFAULTS.contains(&ext.as_str()) || JINJA_BUILTIN.contains(&ext.as_str()) {
            continue;
        }
        // jinja2.utils.import_string: `module:obj`, else `module.obj`, else `module`.
        let module = match ext.split_once(':') {
            Some((m, _)) => m,
            None => ext.rsplit_once('.').map_or(ext.as_str(), |(m, _)| m),
        };
        let top = module.split('.').next().unwrap_or(module);
        let local = repo_dir.join(format!("{top}.py"));
        let local_pkg = repo_dir.join(top);
        if !top.is_empty() && (local.is_file() || local_pkg.join("__init__.py").is_file()) {
            return Err(CcError::PythonExtension(format!(
                "Cannot load the template's Jinja2 extension {ext} (Python module {top} in the template): sam-rs has no Python runtime, so it cannot load Python Jinja extensions"
            )));
        }
        let msg = match top {
            "cookiecutter" | "jinja2" => {
                if [
                    "cookiecutter.extensions",
                    "jinja2.ext",
                    "cookiecutter",
                    "jinja2",
                ]
                .contains(&module)
                {
                    let attr = ext.rsplit(['.', ':']).next().unwrap_or("");
                    format!("module '{module}' has no attribute '{attr}'")
                } else {
                    format!("No module named '{module}'")
                }
            }
            _ => format!("No module named '{top}'"),
        };
        return Err(CcError::Other(format!("Unable to load extension: {msg}")));
    }
    Ok(())
}

/// Registers the default extensions on `env`.
pub fn install(env: &mut Environment<'static>) {
    env.add_filter("jsonify", jsonify);
    env.add_filter("slugify", slugify_filter);
    env.add_function("random_ascii_string", random_ascii_string);
    env.add_function("uuid4", uuid4);
    env.add_function("__cc_now", now_fn);
    env.add_function("__cc_shift", shift_fn);
}

fn jsonify(v: Value, indent: Option<usize>, kwargs: Kwargs) -> Result<String, Error> {
    let indent = match kwargs.get::<Option<usize>>("indent")? {
        Some(i) => Some(i),
        None => indent,
    };
    kwargs.assert_all_used()?;
    let json = serde_json::to_value(&v)
        .map_err(|e| Error::new(ErrorKind::InvalidOperation, e.to_string()))?;
    let opts = sam_template::pyjson::DumpOptions {
        sort_keys: true,
        indent: Some(" ".repeat(indent.unwrap_or(4))),
        ..Default::default()
    };
    Ok(sam_template::pyjson::dumps(&json, &opts))
}

/// `n` random bytes from the OS (`secrets` upstream).
fn random_bytes(n: usize) -> Result<Vec<u8>, Error> {
    use std::io::Read;
    let mut buf = vec![0u8; n];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|e| Error::new(ErrorKind::InvalidOperation, e.to_string()))?;
    Ok(buf)
}

fn random_ascii_string(
    length: usize,
    punctuation: Option<bool>,
    kwargs: Kwargs,
) -> Result<String, Error> {
    let punctuation = match kwargs.get::<Option<bool>>("punctuation")? {
        Some(p) => Some(p),
        None => punctuation,
    };
    kwargs.assert_all_used()?;
    const LETTERS: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    const PUNCT: &str = "!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~";
    let corpus: Vec<char> = if punctuation.unwrap_or(false) {
        LETTERS.chars().chain(PUNCT.chars()).collect()
    } else {
        LETTERS.chars().collect()
    };
    // Rejection sampling keeps the choice uniform, like `secrets.choice`.
    let limit = 256 - 256 % corpus.len();
    let mut out = String::with_capacity(length);
    while out.chars().count() < length {
        for b in random_bytes(length * 2)? {
            if (b as usize) < limit && out.chars().count() < length {
                out.push(corpus[b as usize % corpus.len()]);
            }
        }
    }
    Ok(out)
}

fn uuid4() -> Result<String, Error> {
    let mut b = random_bytes(16)?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(b);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    ))
}

// ---- {% now %} ----------------------------------------------------------------------------

/// The default `datetime_format` (`environment.extend(datetime_format='%Y-%m-%d')`).
const DATETIME_FORMAT: &str = "%Y-%m-%d";

/// Splits `s` at its top-level occurrences of `sep` (outside quotes, parens and brackets).
fn split_top(s: &str, seps: &[char]) -> Vec<(usize, char)> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut esc = false;
    for (i, c) in s.char_indices() {
        if let Some(q) = quote {
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            c if depth == 0 && seps.contains(&c) => out.push((i, c)),
            _ => {}
        }
    }
    out
}

/// Rewrites every `{% now <expr>[, <format>] %}` tag (with optional `-` whitespace control)
/// into an expression the environment can render, mirroring `TimeExtension.parse`: an
/// `a + b` / `a - b` expression shifts the time by `b` (`'days=1, hours=2'`).
pub fn rewrite_now_tags(src: &str) -> std::borrow::Cow<'_, str> {
    if !src.contains("now") {
        return std::borrow::Cow::Borrowed(src);
    }
    let re = regex::Regex::new(r"\{%(-?)\s*now\s+((?s:.*?))\s*(-?)%\}").expect("static regex");
    re.replace_all(src, |c: &regex::Captures| {
        let (open, body, close) = (&c[1], &c[2], &c[3]);
        let commas = split_top(body, &[',']);
        let (expr, fmt) = match commas.first() {
            Some((i, _)) => (&body[..*i], body[i + 1..].trim()),
            None => (body, "none"),
        };
        let ops = split_top(expr, &['+', '-']);
        let call = match ops.last() {
            Some((i, op)) => format!(
                "__cc_shift({}, '{op}', {}, {fmt})",
                expr[..*i].trim(),
                expr[i + 1..].trim()
            ),
            None => format!("__cc_now({}, {fmt})", expr.trim()),
        };
        format!("{{{{{open} {call} {close}}}}}")
    })
}

fn tz_now(tz: &str) -> Result<chrono::DateTime<chrono::FixedOffset>, Error> {
    match tz.to_ascii_lowercase().as_str() {
        "utc" => Ok(chrono::Utc::now().fixed_offset()),
        "local" => Ok(chrono::Local::now().fixed_offset()),
        // shortcut: IANA zone names need a tz database (chrono-tz); upgrade when needed.
        _ => Err(Error::new(
            ErrorKind::InvalidOperation,
            format!(
                "timezone {tz:?} is not supported by sam-rs's {{% now %}} (only 'utc' and 'local')"
            ),
        )),
    }
}

/// Python `strftime` over chrono: `%f` is microseconds there.
fn strftime(d: &chrono::DateTime<chrono::FixedOffset>, fmt: Option<&str>) -> String {
    let fmt = fmt.unwrap_or(DATETIME_FORMAT).replace("%f", "%6f");
    d.format(&fmt).to_string()
}

fn now_fn(tz: String, fmt: Option<String>) -> Result<String, Error> {
    Ok(strftime(&tz_now(&tz)?, fmt.as_deref()))
}

fn shift_fn(tz: String, op: String, offset: String, fmt: Option<String>) -> Result<String, Error> {
    use chrono::{Datelike, Duration, Months};
    let bad = |m: String| Error::new(ErrorKind::InvalidOperation, m);
    let mut d = tz_now(&tz)?;
    for param in offset.split(',') {
        let (interval, value) = param.split_once('=').ok_or_else(|| {
            bad(format!(
                "not enough values to unpack (expected 2, got 1): {param:?}"
            ))
        })?;
        let v: f64 = format!("{op}{}", value.trim()).parse().map_err(|_| {
            bad(format!(
                "could not convert string to float: '{}'",
                value.trim()
            ))
        })?;
        let micros = |unit: f64| Duration::microseconds((v * unit).round() as i64);
        d = match interval.trim() {
            "weeks" => d + micros(7.0 * 86_400e6),
            "days" => d + micros(86_400e6),
            "hours" => d + micros(3_600e6),
            "minutes" => d + micros(60e6),
            "seconds" => d + micros(1e6),
            "microseconds" => d + micros(1.0),
            unit @ ("months" | "years" | "quarters") => {
                let n = v as i64
                    * match unit {
                        "years" => 12,
                        "quarters" => 3,
                        _ => 1,
                    };
                let m = Months::new(n.unsigned_abs() as u32);
                let shifted = if n >= 0 {
                    d.checked_add_months(m)
                } else {
                    d.checked_sub_months(m)
                };
                let _ = d.day();
                shifted.ok_or_else(|| bad("date out of range".into()))?
            }
            other => return Err(bad(format!("invalid shift parameter {other:?}"))),
        };
    }
    Ok(strftime(&d, fmt.as_deref()))
}

// ---- slugify (python-slugify 9, legacy algorithm) ----------------------------------------

/// `slugify(value, *args, **kwargs)` with python-slugify's positional order.
fn slugify_filter(value: String, args: Rest<Value>, kwargs: Kwargs) -> Result<String, Error> {
    const NAMES: &[&str] = &[
        "entities",
        "decimal",
        "hexadecimal",
        "max_length",
        "word_boundary",
        "separator",
        "save_order",
        "stopwords",
        "regex_pattern",
        "lowercase",
        "replacements",
        "allow_unicode",
    ];
    let mut o = SlugOpts::default();
    let mut set = |name: &str, v: &Value| -> Result<(), Error> {
        let b = v.is_true();
        match name {
            "entities" => o.entities = b,
            "decimal" => o.decimal = b,
            "hexadecimal" => o.hexadecimal = b,
            "max_length" => o.max_length = i64::try_from(v.clone()).unwrap_or(0),
            "word_boundary" => o.word_boundary = b,
            "separator" => o.separator = v.as_str().unwrap_or("-").to_owned(),
            "save_order" => o.save_order = b,
            "stopwords" => {
                o.stopwords = v
                    .try_iter()?
                    .map(|w| w.as_str().unwrap_or_default().to_owned())
                    .collect()
            }
            "regex_pattern" => o.regex_pattern = v.as_str().map(str::to_owned),
            "lowercase" => o.lowercase = b,
            "replacements" => {
                for pair in v.try_iter()? {
                    let p: Vec<Value> = pair.try_iter()?.collect();
                    if let [a, b] = p.as_slice() {
                        o.replacements.push((
                            a.as_str().unwrap_or_default().to_owned(),
                            b.as_str().unwrap_or_default().to_owned(),
                        ));
                    }
                }
            }
            "allow_unicode" => o.allow_unicode = b,
            _ => unreachable!(),
        }
        Ok(())
    };
    for (i, v) in args.iter().enumerate() {
        let name = NAMES.get(i).ok_or_else(|| {
            Error::new(
                ErrorKind::TooManyArguments,
                "slugify() takes at most 13 arguments",
            )
        })?;
        set(name, v)?;
    }
    for name in NAMES {
        if let Some(v) = kwargs.get::<Option<Value>>(name)? {
            set(name, &v)?;
        }
    }
    kwargs.assert_all_used()?;
    slugify(&value, &o)
}

#[derive(Debug, Clone)]
pub struct SlugOpts {
    pub entities: bool,
    pub decimal: bool,
    pub hexadecimal: bool,
    pub max_length: i64,
    pub word_boundary: bool,
    pub separator: String,
    pub save_order: bool,
    pub stopwords: Vec<String>,
    pub regex_pattern: Option<String>,
    pub lowercase: bool,
    pub replacements: Vec<(String, String)>,
    pub allow_unicode: bool,
}

impl Default for SlugOpts {
    fn default() -> Self {
        SlugOpts {
            entities: true,
            decimal: true,
            hexadecimal: true,
            max_length: 0,
            word_boundary: false,
            separator: "-".into(),
            save_order: false,
            stopwords: Vec::new(),
            regex_pattern: None,
            lowercase: true,
            replacements: Vec::new(),
            allow_unicode: false,
        }
    }
}

/// NFKD over the Latin range the generated table covers; other characters pass unchanged.
fn nfkd(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match slug_tables::NFKD.binary_search_by_key(&c, |(k, _)| *k) {
            Ok(i) => out.push_str(slug_tables::NFKD[i].1),
            Err(_) => out.push(c),
        }
    }
    out
}

/// text_unidecode over NFKD text: ASCII stays, combining marks go, and a few Latin letters
/// without a decomposition are spelled out.
/// shortcut: other non-ASCII characters (Greek, Cyrillic, CJK, ...) are dropped instead of
/// transliterated through text_unidecode's table; upgrade with a transliteration table.
fn transliterate(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii() {
            out.push(c);
            continue;
        }
        let rep = match c {
            'ß' => "ss",
            'æ' => "ae",
            'Æ' => "AE",
            'ø' => "o",
            'Ø' => "O",
            'đ' | 'ð' => "d",
            'Đ' | 'Ð' => "D",
            'ł' => "l",
            'Ł' => "L",
            'œ' => "oe",
            'Œ' => "OE",
            'þ' => "th",
            'Þ' => "Th",
            'ı' => "i",
            _ => "",
        };
        out.push_str(rep);
    }
    out
}

fn decode_entities(text: &str, o: &SlugOpts) -> String {
    let mut text = text.to_owned();
    if o.entities {
        let re = regex::Regex::new(r"&([A-Za-z0-9]+);").expect("static regex");
        text = re
            .replace_all(&text, |c: &regex::Captures| {
                slug_tables::ENTITIES
                    .binary_search_by_key(&&c[1], |(k, _)| k)
                    .ok()
                    .and_then(|i| char::from_u32(slug_tables::ENTITIES[i].1))
                    .map_or_else(|| c[0].to_owned(), String::from)
            })
            .into_owned();
    }
    // Legacy numeric references: all-or-nothing per kind (an invalid one keeps them all).
    let numeric = |text: &str, re: &str, radix: u32| -> String {
        let re = regex::Regex::new(re).expect("static regex");
        let all_ok = re.captures_iter(text).all(|c| {
            u32::from_str_radix(&c[1], radix)
                .ok()
                .and_then(char::from_u32)
                .is_some()
        });
        if !all_ok {
            return text.to_owned();
        }
        re.replace_all(text, |c: &regex::Captures| {
            char::from_u32(u32::from_str_radix(&c[1], radix).unwrap_or(0))
                .map(String::from)
                .unwrap_or_default()
        })
        .into_owned()
    };
    if o.decimal {
        text = numeric(&text, r"&#(\d+);", 10);
    }
    if o.hexadecimal {
        text = numeric(&text, r"&#x([\da-fA-F]+);", 16);
    }
    text
}

/// `smart_truncate` (legacy).
fn smart_truncate(
    s: &str,
    max_length: i64,
    word_boundary: bool,
    sep: &str,
    save_order: bool,
) -> String {
    let s = s.trim_matches(|c| sep.contains(c)).to_owned();
    let len = s.chars().count() as i64;
    let cut = |n: i64| -> String {
        let n = if n < 0 { (len + n).max(0) } else { n };
        s.chars().take(n as usize).collect()
    };
    if max_length == 0 || len < max_length {
        return s;
    }
    if !word_boundary {
        return cut(max_length).trim_matches(|c| sep.contains(c)).to_owned();
    }
    if !s.contains(sep) {
        return cut(max_length);
    }
    let mut truncated = String::new();
    for word in s.split(sep) {
        if word.is_empty() {
            continue;
        }
        let next_len = (truncated.chars().count() + word.chars().count()) as i64;
        if next_len < max_length {
            truncated.push_str(word);
            truncated.push_str(sep);
        } else if next_len == max_length {
            truncated.push_str(word);
            break;
        } else if save_order {
            break;
        }
    }
    if truncated.is_empty() {
        truncated = cut(max_length);
    }
    truncated.trim_matches(|c| sep.contains(c)).to_owned()
}

/// python-slugify's `slugify` (legacy algorithm, text-unidecode backend).
pub fn slugify(value: &str, o: &SlugOpts) -> Result<String, Error> {
    let mut text = value.to_owned();
    for (a, b) in &o.replacements {
        text = text.replace(a, b);
    }
    let quotes = regex::Regex::new(r"'+").expect("static regex");
    text = quotes.replace_all(&text, "-").into_owned();
    // shortcut: NFKC (allow_unicode) is approximated by leaving the text as it is.
    if !o.allow_unicode {
        text = transliterate(&nfkd(&text));
    }
    text = decode_entities(&text, o);
    if !o.allow_unicode {
        text = nfkd(&text);
    }
    if o.lowercase {
        text = text.to_lowercase();
    }
    text = quotes.replace_all(&text, "").into_owned();
    // NUMBERS_PATTERN `(?<=\d),(?=\d)`.
    let chars: Vec<char> = text.chars().collect();
    text = chars
        .iter()
        .enumerate()
        .filter(|(i, c)| {
            !(**c == ','
                && *i > 0
                && chars[i - 1].is_ascii_digit()
                && chars.get(i + 1).is_some_and(|n| n.is_ascii_digit()))
        })
        .map(|(_, c)| *c)
        .collect();
    let pattern = match &o.regex_pattern {
        Some(p) => p.clone(),
        None if o.allow_unicode => r"[\W_]+".into(),
        None => r"[^-a-zA-Z0-9]+".into(),
    };
    let re = regex::Regex::new(&pattern)
        .map_err(|e| Error::new(ErrorKind::InvalidOperation, e.to_string()))?;
    text = re.replace_all(&text, "-").into_owned();
    let dashes = regex::Regex::new(r"-{2,}").expect("static regex");
    text = dashes.replace_all(&text, "-").trim_matches('-').to_owned();
    if !o.stopwords.is_empty() {
        let excluded: Vec<String> = if o.lowercase {
            o.stopwords.iter().map(|w| w.to_lowercase()).collect()
        } else {
            o.stopwords.clone()
        };
        text = text
            .split('-')
            .filter(|w| !excluded.iter().any(|x| x == w))
            .collect::<Vec<_>>()
            .join("-");
    }
    for (a, b) in &o.replacements {
        text = text.replace(a, b);
    }
    if o.max_length > 0 {
        text = smart_truncate(&text, o.max_length, o.word_boundary, "-", o.save_order);
    }
    if o.separator != "-" {
        text = text.replace('-', &o.separator);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_like_python_slugify() {
        // Expected values from python-slugify 9.0.0 (`slugify.slugify`), legacy defaults.
        let d = SlugOpts::default();
        for (input, want) in [
            ("Hello World!", "hello-world"),
            ("  My Project_Name  ", "my-project-name"),
            ("Café Ñandú", "cafe-nandu"),
            ("it's 1,000 apples", "it-s-1000-apples"),
            ("a&amp;b", "a-b"),
            ("caf&#233;", "cafe"),
            ("Straße & Æon", "strasse-aeon"),
            ("--x--", "x"),
        ] {
            assert_eq!(slugify(input, &d).unwrap(), want, "{input}");
        }
        let o = SlugOpts {
            max_length: 9,
            word_boundary: true,
            separator: "_".into(),
            ..SlugOpts::default()
        };
        assert_eq!(slugify("one two three four", &o).unwrap(), "one_two");
    }

    #[test]
    fn now_tags_are_rewritten() {
        assert_eq!(
            rewrite_now_tags("{% now 'utc', '%Y' %}"),
            "{{ __cc_now('utc', '%Y') }}"
        );
        assert_eq!(
            rewrite_now_tags("a {%- now 'local' + 'days=1, hours=2' -%} b"),
            "a {{- __cc_shift('local', '+', 'days=1, hours=2', none) -}} b"
        );
        assert_eq!(rewrite_now_tags("{{ nowhere }}"), "{{ nowhere }}");
    }

    #[test]
    fn extension_names_resolve_like_import_string() {
        let dir = Path::new("/nonexistent-sam-rs-test");
        assert!(
            check_extensions(&["cookiecutter.extensions.SlugifyExtension".into()], dir).is_ok()
        );
        let e = check_extensions(&["jinja2_time.TimeExtension".into()], dir).unwrap_err();
        assert_eq!(
            e.to_string(),
            "Unable to load extension: No module named 'jinja2_time'"
        );
        let e = check_extensions(&["jinja2.ext.nope".into()], dir).unwrap_err();
        assert_eq!(
            e.to_string(),
            "Unable to load extension: module 'jinja2.ext' has no attribute 'nope'"
        );
    }
}
