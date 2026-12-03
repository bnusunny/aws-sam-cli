//! Path and URL helpers with upstream's exact semantics: `os.path.normpath`, `os.walk`,
//! `samcli.lib.utils.s3.parse_s3_url`, `samcli.lib.package.utils.is_s3_url`,
//! `samcli.lib.package.ecr_utils.is_ecr_url`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};

/// POSIX `os.path.normpath`.
pub fn normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let mut initial = usize::from(path.starts_with('/'));
    if path.starts_with("//") && !path.starts_with("///") {
        initial = 2;
    }
    let mut comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".." || (initial == 0 && comps.is_empty()) || comps.last() == Some(&"..") {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let joined = format!("{}{}", "/".repeat(initial), comps.join("/"));
    if joined.is_empty() {
        ".".into()
    } else {
        joined
    }
}

/// `os.path.join(a, b)` for two components.
pub fn join(a: &str, b: &str) -> String {
    if b.starts_with('/') || a.is_empty() {
        b.to_string()
    } else if a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// `os.path.dirname`.
pub fn dirname(p: &str) -> String {
    match p.rfind('/') {
        Some(i) => {
            let head = &p[..=i];
            let trimmed = head.trim_end_matches('/');
            if trimmed.is_empty() {
                head.to_string()
            } else {
                trimmed.to_string()
            }
        }
        None => String::new(),
    }
}

/// `os.path.basename`.
pub fn basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

/// `make_abs_path(directory, path)`: relative paths are joined to `directory` and
/// normalized; absolute paths are returned unchanged.
pub fn make_abs_path(directory: &str, path: &str) -> String {
    if path.starts_with('/') {
        path.to_string()
    } else {
        normpath(&join(directory, path))
    }
}

/// `os.path.abspath` against an explicit working directory.
pub fn abspath(cwd: &str, path: &str) -> String {
    normpath(&join(cwd, path))
}

pub fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Resolve a possibly relative path against `cwd` for a file-system check
/// (Python's `os.path.isfile(rel)` looks in the process working directory).
pub fn in_cwd(cwd: &str, p: &str) -> PathBuf {
    PathBuf::from(join(cwd, p))
}

/// One `os.walk` step: `(dirpath, dirnames, filenames)` in `scandir` order.
pub type WalkEntry = (String, Vec<String>, Vec<String>);

/// `os.walk(top, followlinks=True)`, top-down, entries in directory-read order (Python's
/// `scandir` order is `readdir` order, the same order `std::fs::read_dir` yields).
/// Unreadable directories are skipped like `os.walk`'s default `onerror=None`.
///
/// One guard os.walk lacks (r24 F17): a directory that is one of its own ancestors (reached
/// through a symlink such as `l -> .` or `l -> ..`) is not walked again. os.walk loops on
/// it until paths grow too long, and two such links make that 2^depth directory visits. A
/// loop-free tree, including several links to the same directory, walks exactly as before.
pub fn walk(top: &str) -> Vec<WalkEntry> {
    let mut out = Vec::new();
    walk_into(top, &mut out, 0, &mut Vec::new());
    out
}

/// `(st_dev, st_ino)` of a directory, following symlinks.
fn dir_id(path: &str) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

fn walk_into(top: &str, out: &mut Vec<WalkEntry>, depth: usize, ancestors: &mut Vec<(u64, u64)>) {
    // shortcut: a depth cap as well, for a tree deeper than 64 levels without loops.
    if depth > 64 {
        return;
    }
    let id = dir_id(top);
    if id.is_some_and(|id| ancestors.contains(&id)) {
        return;
    }
    let Ok(rd) = std::fs::read_dir(top) else {
        return;
    };
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // DirEntry.is_dir() follows symlinks (os.walk's is_dir()).
        let is_dir = std::fs::metadata(entry.path())
            .map(|m| m.is_dir())
            .unwrap_or(false);
        if is_dir {
            dirs.push(name);
        } else {
            files.push(name);
        }
    }
    out.push((top.to_string(), dirs.clone(), files));
    ancestors.extend(id);
    for d in dirs {
        walk_into(&join(top, &d), out, depth + 1, ancestors);
    }
    if id.is_some() {
        ancestors.pop();
    }
}

// ---------------------------------------------------------------------------------------
// S3 / ECR URLs.

/// `parse_s3_url` result: bucket, key and (when asked for and present) version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3Location {
    pub bucket: String,
    pub key: String,
    pub version: Option<String>,
}

impl S3Location {
    /// The dict `parse_s3_url(url, bucket_name_property, object_key_property,
    /// version_property)` builds. Keys are inserted in sorted order because PyYAML sorts
    /// plain dicts and every property-name triple upstream uses is already sorted.
    pub fn to_map(
        &self,
        bucket_prop: &str,
        key_prop: &str,
        version_prop: Option<&str>,
    ) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert(bucket_prop.into(), Value::String(self.bucket.clone()));
        m.insert(key_prop.into(), Value::String(self.key.clone()));
        if let (Some(p), Some(v)) = (version_prop, &self.version) {
            m.insert(p.into(), Value::String(v.clone()));
        }
        m
    }
}

/// `urllib.parse.urlparse` pieces of an `s3://` URL.
fn split_url(rest: &str) -> (&str, &str, &str) {
    let (before_frag, _) = rest.split_once('#').unwrap_or((rest, ""));
    let (before_query, query) = before_frag.split_once('?').unwrap_or((before_frag, ""));
    let (netloc, path) = match before_query.find('/') {
        Some(i) => (&before_query[..i], &before_query[i..]),
        None => (before_query, ""),
    };
    (netloc, path, query)
}

/// `parse_s3_url`. `with_version` is `version_property is not None`.
pub fn parse_s3_url(url: &str, with_version: bool) -> Option<S3Location> {
    if let Some(rest) = url.strip_prefix("s3://") {
        let (netloc, path, query) = split_url(rest);
        if netloc.is_empty() || path.is_empty() {
            return None;
        }
        let mut version = None;
        if with_version {
            // parse_qs drops blank values; exactly one versionId is used.
            let ids: Vec<&str> = query
                .split(['&', ';'])
                .filter_map(|kv| kv.split_once('='))
                .filter(|(k, v)| *k == "versionId" && !v.is_empty())
                .map(|(_, v)| v)
                .collect();
            if ids.len() == 1 {
                version = Some(ids[0].to_string());
            }
        }
        return Some(S3Location {
            bucket: netloc.to_string(),
            key: path.trim_start_matches('/').to_string(),
            version,
        });
    }
    if let Some(rest) = url.strip_prefix("https://") {
        if !url.starts_with("https://s3") {
            return None;
        }
        let (_, path, _) = split_url(rest);
        if path.is_empty() {
            return None;
        }
        let mut parts = path.splitn(3, '/').skip(1);
        let bucket = parts.next()?.to_string();
        let key = parts.next()?.to_string();
        return Some(S3Location {
            bucket,
            key,
            version: None,
        });
    }
    None
}

/// `is_s3_protocol_url`: `parse_s3_url` succeeds.
pub fn is_s3_protocol_url(v: &Value) -> bool {
    v.as_str().and_then(|s| parse_s3_url(s, false)).is_some()
}

/// `is_s3_url`: any of upstream's S3 URL regexes matches at the start.
pub fn is_s3_url(url: &str) -> bool {
    static RES: OnceLock<Vec<Regex>> = OnceLock::new();
    let res = RES.get_or_init(|| {
        let region = r"[a-zA-Z0-9-]+";
        let dot = r"\.amazonaws\.com(\.cn)?";
        [
            format!(r"^http(s)?://s3(.dualstack)?(\.{region})?{dot}/.+/.+"),
            format!(r"^http(s)?://.+\.s3((.|-){region})?{dot}/.+"),
            format!(r"^http(s)?://.+-\d+\.s3-accesspoint\.{region}{dot}/.+/.+"),
            r"^s3://.+/.+".to_string(),
        ]
        .iter()
        .map(|r| Regex::new(r).expect("static regex"))
        .collect()
    });
    res.iter().any(|r| r.is_match(url))
}

/// `is_ecr_url`.
pub fn is_ecr_url(url: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        let ecr = r"(?:[a-zA-Z0-9][\w-]*)\.dkr\.ecr\.(?:[a-zA-Z0-9][\w-]*)\.amazonaws\.com(\.cn)?";
        let local = r"localhost(?::\d{1,5})?";
        let lo = r"127\.0\.0\.1(?::\d{1,5})?";
        Regex::new(&format!(
            r"^(?:{ecr}|{local}|{lo})/(?:[a-z0-9]+(?:[._-][a-z0-9]+)*/)*[a-z0-9]+(?:[._-][a-z0-9]+)*"
        ))
        .expect("static regex")
    });
    !url.is_empty() && re.is_match(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// r24 F17: two links to `.` (and one to `..`) no longer explode the walk; a loop-free tree
    /// with two links to one directory walks both, in read order, as os.walk does.
    #[test]
    fn walk_stops_at_self_referencing_links() {
        use std::os::unix::fs::symlink;
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("code");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("app.py"), "x").unwrap();
        std::fs::write(root.join("sub/m.py"), "y").unwrap();
        symlink(".", root.join("l1")).unwrap();
        symlink(".", root.join("l2")).unwrap();
        symlink("..", root.join("sub/up")).unwrap();
        let top = path_str(&root);
        let started = std::time::Instant::now();
        let w = walk(&top);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        let roots: Vec<&str> = w.iter().map(|e| e.0.as_str()).collect();
        assert_eq!(roots, [top.clone(), join(&top, "sub")]);
        let mut top_dirs = w[0].1.clone();
        top_dirs.sort();
        assert_eq!(top_dirs, ["l1", "l2", "sub"]);
        assert_eq!(w[1].1, ["up"]);

        // Loop-free: `a` and `b -> a` are both walked, with the same files.
        let t2 = tempfile::tempdir().unwrap();
        let r2 = t2.path().join("code");
        std::fs::create_dir_all(r2.join("a")).unwrap();
        std::fs::write(r2.join("a/f.txt"), "z").unwrap();
        symlink("a", r2.join("b")).unwrap();
        let top2 = path_str(&r2);
        let w2 = walk(&top2);
        let mut got: Vec<(String, Vec<String>)> =
            w2.iter().map(|e| (e.0.clone(), e.2.clone())).collect();
        got.sort();
        assert_eq!(
            got,
            [
                (top2.clone(), vec![]),
                (join(&top2, "a"), vec!["f.txt".to_owned()]),
                (join(&top2, "b"), vec!["f.txt".to_owned()]),
            ]
        );
    }

    #[test]
    fn normpath_matches_python() {
        assert_eq!(normpath("/a/./b/../c//d/"), "/a/c/d");
        assert_eq!(normpath("a/../../b"), "../b");
        assert_eq!(normpath("//x/y"), "//x/y");
        assert_eq!(normpath("///x"), "/x");
        assert_eq!(normpath(""), ".");
        assert_eq!(normpath("/.."), "/");
        assert_eq!(make_abs_path("/root/dir", "."), "/root/dir");
        assert_eq!(make_abs_path("/root/dir", "/abs"), "/abs");
        assert_eq!(dirname("/a/b/c.yaml"), "/a/b");
        assert_eq!(dirname("/c.yaml"), "/");
        assert_eq!(dirname("c.yaml"), "");
    }

    // tests/unit/lib/utils/test_s3.py
    #[test]
    fn parse_s3_urls() {
        let l = parse_s3_url("s3://foo/bar/baz?versionId=abc", true).unwrap();
        assert_eq!(
            (l.bucket.as_str(), l.key.as_str(), l.version.as_deref()),
            ("foo", "bar/baz", Some("abc"))
        );
        assert_eq!(
            parse_s3_url("s3://foo/bar?versionId=abc", false)
                .unwrap()
                .version,
            None
        );
        assert_eq!(
            parse_s3_url("s3://foo/bar?versionId=a&versionId=b", true)
                .unwrap()
                .version,
            None
        );
        assert!(parse_s3_url("s3://foo", false).is_none());
        assert!(parse_s3_url("s3:///bar", false).is_none());
        assert!(parse_s3_url("https://example.com/b/k", false).is_none());
        let p = parse_s3_url("https://s3.us-east-1.amazonaws.com/bucket/key/name", false).unwrap();
        assert_eq!((p.bucket.as_str(), p.key.as_str()), ("bucket", "key/name"));
        assert!(parse_s3_url("/local/path", false).is_none());
    }

    // tests/unit/lib/package/test_utils.py::TestPackageUtils::test_is_s3_url
    #[test]
    fn s3_url_regexes() {
        for good in [
            "s3://foo/bar",
            "s3://foo/bar/baz/cat/dog",
            "https://s3.amazonaws.com/bucket/key",
            "https://bucket.s3.us-west-2.amazonaws.com/key",
            "https://bucket.s3-us-west-2.amazonaws.com/key",
            "https://bucket.s3.amazonaws.com/key",
            "https://s3.cn-north-1.amazonaws.com.cn/bucket/key",
            "https://ap-12345.s3-accesspoint.us-west-2.amazonaws.com/b/k",
        ] {
            assert!(is_s3_url(good), "{good}");
        }
        for bad in [
            "s3://foo",
            "https://s3-eu-west-1.amazonaws.com/bucket/key",
            "https://www.amazon.com",
            "./foo",
            "local/path",
        ] {
            assert!(!is_s3_url(bad), "{bad}");
        }
    }

    // tests/unit/lib/package/test_ecr_utils.py
    #[test]
    fn ecr_urls() {
        assert!(is_ecr_url(
            "123456789012.dkr.ecr.us-east-1.amazonaws.com/repo"
        ));
        assert!(is_ecr_url(
            "123456789012.dkr.ecr.cn-north-1.amazonaws.com.cn/a/b:tag"
        ));
        assert!(is_ecr_url("localhost:5000/repo"));
        assert!(is_ecr_url("127.0.0.1/repo"));
        assert!(!is_ecr_url("helloworld:latest"));
        assert!(!is_ecr_url("public.ecr.aws/repo"));
        assert!(!is_ecr_url(""));
    }
}
