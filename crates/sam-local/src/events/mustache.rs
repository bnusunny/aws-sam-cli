//! The part of chevron's mustache renderer the event templates use: `{{{name}}}` and
//! `{{&name}}` substitute raw, `{{name}}` HTML-escapes (`&` first, then `"`, `<`, `>`, as
//! chevron's `_html_escape`), a missing key renders empty, `{{! ... }}` is dropped.
//! Substituted values are never re-rendered (chevron tokenizes the template only).
//!
//! shortcut: sections, inverted sections, partials and delimiter changes are not
//! implemented; no upstream template has one (`tests::templates_use_only_variable_tags`).
//! An unsupported tag renders as an escaped variable lookup.

use std::collections::HashMap;

pub(super) fn render(template: &str, values: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let (raw, close, body) = if let Some(b) = after.strip_prefix('{') {
            (true, "}}}", b)
        } else if let Some(b) = after.strip_prefix('&') {
            (true, "}}", b)
        } else {
            (false, "}}", after)
        };
        let Some(end) = body.find(close) else {
            // chevron raises on an unclosed tag; templates have none. Keep the text.
            out.push_str(&rest[start..]);
            return out;
        };
        let name = body[..end].trim();
        rest = &body[end + close.len()..];
        if !raw && name.starts_with('!') {
            continue;
        }
        let value = lookup(values, name);
        if raw {
            out.push_str(value);
        } else {
            out.push_str(&html_escape(value));
        }
    }
    out.push_str(rest);
    out
}

fn lookup<'a>(values: &'a HashMap<String, String>, name: &str) -> &'a str {
    values.get(name).map(String::as_str).unwrap_or("")
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Whether every tag in `template` is a plain variable (`name`, `{name}`, `&name`).
#[cfg(test)]
pub(super) fn only_variables(template: &str) -> bool {
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let after = rest[start + 2..].trim_start_matches(['{', '&']);
        if after.starts_with(['#', '^', '/', '>', '=', '!']) {
            return false;
        }
        rest = after;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_like_chevron() {
        let v = HashMap::from([("a".to_owned(), "x&\"<>".to_owned())]);
        assert_eq!(
            render("[{{{a}}}|{{&a}}|{{a}}|{{ a }}|{{missing}}|{{! c }}]", &v),
            "[x&\"<>|x&\"<>|x&amp;&quot;&lt;&gt;|x&amp;&quot;&lt;&gt;||]"
        );
    }
}
