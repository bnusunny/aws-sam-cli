//! Route matching as upstream's Flask app does it (`LocalApigwService.create` with werkzeug's
//! URL map, `strict_slashes = False`, the catch-all `path` converter).
//!
//! Matching runs on the percent-decoded path. Rules are tried most specific first (static
//! segment < `{param}` < `{greedy+}`, then registration order). A path that matches a rule
//! whose methods exclude the request method is werkzeug's 405; no match at all is its 404.
//! upstream maps both to 403 `Missing Authentication Token`.

/// One path segment of a rule.
#[derive(Debug, Clone, PartialEq)]
enum Seg {
    Static(String),
    /// `pre{name}suf`.
    Param {
        pre: String,
        name: String,
        suf: String,
    },
    /// `{name+}` (Flask `<path:name>`): one or more characters, slashes included.
    Greedy(String),
}

impl Seg {
    fn rank(&self) -> u8 {
        match self {
            Seg::Static(_) => 0,
            Seg::Param { .. } => 1,
            Seg::Greedy(_) => 2,
        }
    }
}

/// A URL rule: an API Gateway path plus the methods it serves.
#[derive(Debug, Clone)]
pub struct Rule {
    /// The API Gateway form of the rule (`/id/{id}`, `/{proxy+}`): the `endpoint` upstream
    /// converts back with `PathConverter.convert_path_to_api_gateway`.
    pub endpoint: String,
    segs: Vec<Seg>,
    /// Methods (werkzeug adds `HEAD` whenever `GET` is present).
    pub methods: Vec<String>,
    order: usize,
}

/// What matching a request produced.
#[derive(Debug, Clone, PartialEq)]
pub enum Match {
    /// Rule index and the decoded path parameters (`view_args`), in rule order.
    Found(usize, Vec<(String, String)>),
    /// werkzeug `MethodNotAllowed` (405).
    MethodNotAllowed,
    /// werkzeug `NotFound` (404).
    NotFound,
}

fn parse_segment(s: &str, is_last: bool) -> Seg {
    if let (Some(open), Some(close)) = (s.find('{'), s.rfind('}')) {
        if open < close {
            let name = &s[open + 1..close];
            if let Some(g) = name.strip_suffix('+') {
                if is_last && open == 0 && close == s.len() - 1 {
                    return Seg::Greedy(g.to_string());
                }
            }
            return Seg::Param {
                pre: s[..open].to_string(),
                name: name.trim_end_matches('+').to_string(),
                suf: s[close + 1..].to_string(),
            };
        }
    }
    Seg::Static(s.to_string())
}

impl Rule {
    pub fn new(endpoint: &str, methods: &[String]) -> Self {
        let trimmed = endpoint.trim_start_matches('/');
        let parts: Vec<&str> = if trimmed.is_empty() {
            Vec::new()
        } else {
            trimmed.trim_end_matches('/').split('/').collect()
        };
        let n = parts.len();
        let segs = parts
            .iter()
            .enumerate()
            .map(|(i, p)| parse_segment(p, i + 1 == n))
            .collect();
        let mut methods: Vec<String> = methods.to_vec();
        if methods.iter().any(|m| m == "GET") && !methods.iter().any(|m| m == "HEAD") {
            methods.push("HEAD".into());
        }
        Rule {
            endpoint: endpoint.to_string(),
            segs,
            methods,
            order: 0,
        }
    }

    fn key(&self) -> Vec<u8> {
        self.segs.iter().map(Seg::rank).collect()
    }

    /// Match the decoded path (no query), returning the view args.
    fn matches(&self, path: &str) -> Option<Vec<(String, String)>> {
        let rest = path.strip_prefix('/')?;
        let greedy_last = matches!(self.segs.last(), Some(Seg::Greedy(_)));
        let mut args = Vec::new();
        if greedy_last {
            let fixed = &self.segs[..self.segs.len() - 1];
            let mut remaining = rest;
            for seg in fixed {
                let (head, tail) = remaining.split_once('/')?;
                match_one(seg, head, &mut args)?;
                remaining = tail;
            }
            if remaining.is_empty() {
                return None;
            }
            if let Some(Seg::Greedy(name)) = self.segs.last() {
                args.push((name.clone(), remaining.to_string()));
            }
            return Some(args);
        }
        let rest = if !rest.is_empty() && rest.ends_with('/') {
            &rest[..rest.len() - 1]
        } else {
            rest
        };
        let parts: Vec<&str> = if rest.is_empty() {
            Vec::new()
        } else {
            rest.split('/').collect()
        };
        if parts.len() != self.segs.len() {
            return None;
        }
        for (seg, part) in self.segs.iter().zip(parts) {
            match_one(seg, part, &mut args)?;
        }
        Some(args)
    }
}

fn match_one(seg: &Seg, part: &str, args: &mut Vec<(String, String)>) -> Option<()> {
    match seg {
        Seg::Static(s) => (s == part).then_some(()),
        Seg::Param { pre, name, suf } => {
            let v = part
                .strip_prefix(pre.as_str())?
                .strip_suffix(suf.as_str())?;
            if v.is_empty() {
                return None;
            }
            args.push((name.clone(), v.to_string()));
            Some(())
        }
        Seg::Greedy(_) => None,
    }
}

/// The URL map.
#[derive(Debug, Clone, Default)]
pub struct Router {
    rules: Vec<Rule>,
    sorted: Vec<usize>,
}

impl Router {
    pub fn add(&mut self, mut rule: Rule) -> usize {
        rule.order = self.rules.len();
        self.rules.push(rule);
        let mut idx: Vec<usize> = (0..self.rules.len()).collect();
        idx.sort_by(|a, b| {
            let (ra, rb) = (&self.rules[*a], &self.rules[*b]);
            ra.key().cmp(&rb.key()).then(ra.order.cmp(&rb.order))
        });
        self.sorted = idx;
        self.rules.len() - 1
    }

    pub fn rule(&self, i: usize) -> &Rule {
        &self.rules[i]
    }

    /// Match a decoded path and method.
    pub fn find(&self, path: &str, method: &str) -> Match {
        if path.contains("//") {
            return Match::NotFound;
        }
        let mut path_matched = false;
        for &i in &self.sorted {
            let r = &self.rules[i];
            if let Some(args) = r.matches(path) {
                if r.methods.iter().any(|m| m == method) {
                    return Match::Found(i, args);
                }
                path_matched = true;
            }
        }
        if path_matched {
            Match::MethodNotAllowed
        } else {
            Match::NotFound
        }
    }
}

/// Percent-decode a URL path or query component as werkzeug does (invalid UTF-8 replaced).
pub fn percent_decode(s: &str, plus_as_space: bool) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(v) => {
                        out.push(v);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn router() -> Router {
        let mut r = Router::default();
        for (p, ms) in [
            ("/hello", &["GET"][..]),
            ("/id/{id}", &["GET"]),
            ("/id/me", &["GET"]),
            ("/{proxy+}", &["GET"]),
            ("/a/{proxy+}", &["POST"]),
            ("/x/{a}/y/{b}", &["GET"]),
        ] {
            r.add(Rule::new(p, &m(ms)));
        }
        r
    }

    fn found(r: &Router, path: &str, method: &str) -> Option<(String, Vec<(String, String)>)> {
        match r.find(path, method) {
            Match::Found(i, a) => Some((r.rule(i).endpoint.clone(), a)),
            _ => None,
        }
    }

    fn args(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    /// Same outcomes as Flask 3.1 / werkzeug 3.1 with upstream's URL map settings.
    #[test]
    fn matches_like_werkzeug() {
        let r = router();
        assert_eq!(found(&r, "/hello", "GET"), Some(("/hello".into(), vec![])));
        assert_eq!(found(&r, "/hello/", "GET"), Some(("/hello".into(), vec![])));
        assert_eq!(found(&r, "/hello", "HEAD"), Some(("/hello".into(), vec![])));
        assert_eq!(r.find("/hello", "POST"), Match::MethodNotAllowed);
        assert_eq!(
            found(&r, "/id/1", "GET"),
            Some(("/id/{id}".into(), args(&[("id", "1")])))
        );
        assert_eq!(found(&r, "/id/me", "GET"), Some(("/id/me".into(), vec![])));
        assert_eq!(
            found(&r, "/id/a/b", "GET"),
            Some(("/{proxy+}".into(), args(&[("proxy", "id/a/b")])))
        );
        assert_eq!(
            found(&r, "/a/b/c", "POST"),
            Some(("/a/{proxy+}".into(), args(&[("proxy", "b/c")])))
        );
        assert_eq!(
            found(&r, "/a/b/c", "GET"),
            Some(("/{proxy+}".into(), args(&[("proxy", "a/b/c")])))
        );
        assert_eq!(
            found(&r, "/x/1/y/2", "GET"),
            Some(("/x/{a}/y/{b}".into(), args(&[("a", "1"), ("b", "2")])))
        );
        assert_eq!(
            found(&r, "/id/", "GET"),
            Some(("/{proxy+}".into(), args(&[("proxy", "id/")])))
        );
        assert_eq!(r.find("/", "GET"), Match::NotFound);
        assert_eq!(r.find("//hello", "GET"), Match::NotFound);
    }

    #[test]
    fn decodes_paths() {
        assert_eq!(percent_decode("/a%20b%2Fc", false), "/a b/c");
        assert_eq!(percent_decode("a+b%zz%", true), "a b%zz%");
        assert_eq!(percent_decode("%C3%A9", false), "é");
    }
}
