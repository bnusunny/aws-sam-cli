//! M2 parity harness: describe the sam-rs command surface and upstream's click dump
//! (`tools/dump_click.py`) in one JSON shape, and diff them.
//!
//! The Rust description is read from the built clap tree and from probing the real parse +
//! samconfig-merge path (defaults, what a flag sets, that every long/short/negative name is
//! accepted), not from the generated table, so a wrong clap mapping shows up here.
//!
//! Shape of one option record (both sides):
//! `{name, long[], short[], secondary[], flag, sets, multiple, greedy, hidden, envvar, type,
//! choices, case_sensitive, default, required}` with `type` one of `string|integer|boolean|choice`
//! (click's text/path/directory/filename and samcli custom types are all `string`: sam-rs
//! does not validate paths at parse time).

use std::collections::BTreeMap;
use std::ffi::OsString;

use clap::{ArgAction, Command};
use serde_json::{json, Map, Value};

use crate::params::{self, ResolveOptions, Source};
use crate::{cli, commands, spec};

/// Normalised description of every command, keyed by its space-joined path.
pub type Tree = BTreeMap<String, Value>;

fn key(path: &[impl AsRef<str>]) -> String {
    path.iter()
        .map(|p| p.as_ref().to_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

fn sorted(mut v: Vec<String>) -> Value {
    v.sort();
    json!(v)
}

// ---------------------------------------------------------------- upstream (click) side

/// Normalises a `dump_click.py` document.
pub fn python_tree(dump: &Value) -> Tree {
    let mut tree = Tree::new();
    for c in dump["commands"].as_array().into_iter().flatten() {
        let path: Vec<String> = serde_json::from_value(c["path"].clone()).unwrap_or_default();
        let options: Vec<Value> = c["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|o| o["name"].is_string())
            .filter(|o| {
                !o["long"].as_array().is_none_or(Vec::is_empty)
                    || !o["short"].as_array().is_none_or(Vec::is_empty)
            })
            .map(python_option)
            .collect();
        let arguments: Vec<Value> = c["arguments"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|a| {
                json!({"name": a["name"], "many": a["nargs"] == json!(-1), "required": a["required"]})
            })
            .collect();
        // The dump's own defaults, before `python_default` resolves them, for `baked_defaults`.
        let raw_defaults: Map<String, Value> = c["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| Some((o["name"].as_str()?.to_owned(), o["default"].clone())))
            .collect();
        tree.insert(
            key(&path),
            json!({"group": c["group"], "options": options, "arguments": arguments,
                   "raw_defaults": raw_defaults}),
        );
    }
    tree
}

fn strings(v: &Value) -> Vec<String> {
    serde_json::from_value(v.clone()).unwrap_or_default()
}

fn python_option(o: &Value) -> Value {
    let flag = o["is_flag"].as_bool().unwrap_or(false);
    let secondary = strings(&o["secondary"]);
    let ty = if flag {
        "boolean"
    } else if o.get("choices").is_some() {
        "choice"
    } else if o["type"] == "integer" {
        "integer"
    } else {
        "string"
    };
    let sets = if !flag {
        Value::Null
    } else if !secondary.is_empty() {
        json!(true)
    } else {
        json!(o["flag_value"].as_bool().unwrap_or(true))
    };
    json!({
        "name": o["name"],
        "long": sorted(strings(&o["long"])),
        "short": sorted(strings(&o["short"])),
        "secondary": sorted(secondary),
        "flag": flag,
        "sets": sets,
        "multiple": o["multiple"],
        "greedy": o["nargs_greedy"].as_bool().unwrap_or(false),
        "hidden": o["hidden"],
        "envvar": o["envvar"].get(0).cloned().unwrap_or(Value::Null),
        "type": ty,
        "choices": if ty == "choice" { o["choices"].clone() } else { Value::Null },
        "case_sensitive": if ty == "choice" { o["case_sensitive"].clone() } else { Value::Null },
        "default": python_default(o),
        "required": o["required"],
    })
}

/// The value click ends up with for an unset option on this machine: `{"$home": rel}` is
/// `$HOME/rel`, and a `None` default of a `multiple` option is `()` (`type_cast_value`).
fn python_default(o: &Value) -> Value {
    let d = &o["default"];
    match d.get("$home").and_then(Value::as_str) {
        Some(rel) => json!(spec::Dflt::home_path(rel)),
        None if d.is_null() && o["multiple"] == json!(true) => json!([]),
        None => d.clone(),
    }
}

// ---------------------------------------------------------------- sam-rs (clap) side

/// Describes the sam-rs surface.
pub fn rust_tree() -> Tree {
    let root = cli::build();
    let mut tree = Tree::new();
    walk(&root, &mut Vec::new(), &mut tree);
    tree
}

fn walk(cmd: &Command, path: &mut Vec<String>, tree: &mut Tree) {
    let group = cmd.has_subcommands();
    let mut options = Vec::new();
    let probe = Probe::new(path);
    for arg in cmd.get_arguments() {
        let id = arg.get_id().as_str();
        if arg.is_positional() || id == "help" || id.ends_with("/no") {
            continue;
        }
        options.push(rust_option(cmd, path, arg, &probe));
    }
    let arguments: Vec<Value> = cmd
        .get_positionals()
        .map(|a| {
            let name = a.get_id().as_str();
            json!({
                "name": name,
                "many": matches!(a.get_action(), ArgAction::Append),
                "required": probe.missing_arguments.contains(&name.to_uppercase()),
            })
        })
        .collect();
    tree.insert(
        key(path),
        json!({"group": group, "options": options, "arguments": arguments}),
    );
    for sub in cmd.get_subcommands() {
        path.push(sub.get_name().to_owned());
        walk(sub, path, tree);
        path.pop();
    }
}

fn names(arg: &clap::Arg) -> Vec<String> {
    arg.get_long()
        .into_iter()
        .chain(arg.get_all_aliases().unwrap_or_default())
        .map(|l| format!("--{l}"))
        .collect()
}

fn rust_option(cmd: &Command, path: &[String], arg: &clap::Arg, probe: &Probe) -> Value {
    let id = arg.get_id().as_str();
    let flag = matches!(arg.get_action(), ArgAction::SetTrue);
    let mut short: Vec<String> = arg
        .get_short()
        .map(|c| format!("-{c}"))
        .into_iter()
        .collect();
    let path_refs: Vec<&str> = path.iter().map(String::as_str).collect();
    short.extend(
        cli::multi_char_short_aliases(&path_refs)
            .into_iter()
            .filter(|(_, name)| *name == id)
            .map(|(s, _)| s.to_owned()),
    );
    let secondary = cmd
        .get_arguments()
        .find(|a| a.get_id().as_str() == format!("{id}/no"))
        .map(names)
        .unwrap_or_default();
    let possible: Vec<String> = arg
        .get_possible_values()
        .iter()
        .map(|p| p.get_name().to_owned())
        .collect();
    let ty = if flag {
        "boolean"
    } else if !possible.is_empty() {
        "choice"
    } else if arg.get_value_parser().type_id() == std::any::TypeId::of::<i64>() {
        "integer"
    } else {
        "string"
    };
    let sets = if flag {
        probe.value_with(id, &[&names(arg)[0]])
    } else {
        Value::Null
    };
    // Probed, not read from the table: does `--x v w` give both tokens to `x`?
    let greedy = !flag && {
        let got = probe.value_with(id, &[&names(arg)[0], "v", "w"]);
        got == json!(["v", "w"])
    };
    json!({
        "name": id,
        "long": sorted(names(arg)),
        "short": sorted(short),
        "secondary": sorted(secondary),
        "flag": flag,
        "sets": sets,
        "multiple": matches!(arg.get_action(), ArgAction::Append),
        "greedy": greedy,
        "hidden": arg.is_hide_set(),
        "envvar": arg
            .get_env()
            .map(|e| e.to_string_lossy().into_owned())
            .or_else(|| self_read_envvar(&path_refs, id).map(str::to_owned)),
        "type": ty,
        "choices": if ty == "choice" { json!(possible) } else { Value::Null },
        "case_sensitive": if ty == "choice" { json!(!arg.is_ignore_case_set()) } else { Value::Null },
        "default": probe.default(id),
        "required": probe.required.contains(&id.to_owned()),
    })
}

/// The env var `params` reads itself (not through clap) for option `id` of `path`.
fn self_read_envvar(path: &[&str], id: &str) -> Option<&'static str> {
    let o = spec::find(path)?.option(id)?;
    cli::splits_envvar(o).then_some(o.envvar).flatten()
}

/// Runs the real parse + merge for one command.
struct Probe {
    path: Vec<String>,
    defaults: Map<String, Value>,
    required: Vec<String>,
    missing_arguments: Vec<String>,
}

impl Probe {
    fn new(path: &[String]) -> Self {
        let mut p = Self {
            path: path.to_vec(),
            defaults: Map::new(),
            required: Vec::new(),
            missing_arguments: Vec::new(),
        };
        if let Some(inv) = p.resolve(&[]) {
            for param in &inv.params {
                p.defaults
                    .insert(param.spec.name.to_owned(), param.value.clone());
            }
            p.required = inv
                .params
                .iter()
                .filter(|q| params::missing_required(std::slice::from_ref(q)).len() == 1)
                .map(|q| q.spec.name.to_owned())
                .collect();
            p.missing_arguments = params::missing_required_arguments(inv.spec, &inv.arguments);
        }
        p
    }

    fn resolve(&self, extra: &[&str]) -> Option<params::Invocation> {
        let refs: Vec<&str> = self.path.iter().map(String::as_str).collect();
        let node = spec::find(&refs)?;
        let mut argv: Vec<OsString> = vec!["sam".into()];
        argv.extend(self.path.iter().map(OsString::from));
        argv.extend(extra.iter().map(OsString::from));
        let (parsed, root_matches) = crate::parse(argv).ok()?;
        let opts = ResolveOptions {
            use_config: false,
            check_required: false,
            check_constraints: false,
            ..ResolveOptions::default()
        };
        if node.path.is_empty() {
            // Root options (`--debug`, `--version`, ...) resolve from the root matches.
            return params::resolve(&cli::build(), node, &root_matches, &opts).ok();
        }
        let crate::Parsed::Leaf {
            spec,
            command,
            matches,
        } = parsed
        else {
            return None;
        };
        params::resolve(&command, spec, &matches, &opts).ok()
    }

    fn default(&self, id: &str) -> Value {
        self.defaults.get(id).cloned().unwrap_or(Value::Null)
    }

    /// Value of `id` after passing `extra`, when it came from the command line.
    fn value_with(&self, id: &str, extra: &[&str]) -> Value {
        self.resolve(extra)
            .and_then(|inv| inv.param(id).cloned())
            .filter(|p| p.source == Source::CommandLine)
            .map(|p| p.value)
            .unwrap_or(json!("<rejected>"))
    }
}

/// Every spelling of `o` (long, short, negative) the Rust CLI rejects or mis-assigns.
fn sample(o: &Value) -> String {
    match o["type"].as_str() {
        Some("choice") => o["choices"][0].as_str().unwrap_or("x").to_owned(),
        Some("integer") => "7".to_owned(),
        _ => "v".to_owned(),
    }
}

/// Whether the Rust CLI parses `name` (with a valid value when the option takes one).
fn accepts(o: &Value, name: &str, probe: &Probe) -> bool {
    let sample = sample(o);
    let args: Vec<&str> = if o["flag"] == json!(true) {
        vec![name]
    } else {
        vec![name, &sample]
    };
    probe.resolve(&args).is_some()
}

fn acceptance_failures(path: &str, o: &Value, probe: &Probe) -> Vec<String> {
    let id = o["name"].as_str().unwrap_or_default();
    let flag = o["flag"].as_bool().unwrap_or(false);
    let sample = sample(o);
    let expected = |v: Value| {
        // click hands a greedy option its token tuple (`('v',)`).
        if o["multiple"] == json!(true) || o["greedy"] == json!(true) {
            json!([v])
        } else {
            v
        }
    };
    let mut failures = Vec::new();
    let mut check = |spelling: &str, args: Vec<&str>, want: Value| {
        let got = probe.value_with(id, &args);
        if got != want {
            failures.push(format!(
                "`sam {path}` `{spelling}` -> {got} (expected {want})"
            ));
        }
    };
    let positive: Vec<String> = strings(&o["long"])
        .into_iter()
        .chain(strings(&o["short"]))
        .collect();
    for name in &positive {
        if flag {
            check(name, vec![name], o["sets"].clone());
        } else {
            let want = if o["type"] == "integer" {
                json!(7)
            } else {
                json!(sample)
            };
            check(name, vec![name, &sample], expected(want));
        }
    }
    for name in strings(&o["secondary"]) {
        check(&name, vec![&name], json!(false));
    }
    failures
}

// ---------------------------------------------------------------- comparison

/// Result of comparing the two trees.
#[derive(Debug, Default)]
pub struct Report {
    pub leaves: usize,
    /// Upstream long names (leaf options) and how many sam-rs accepts.
    pub longs_total: usize,
    pub longs_present: usize,
    /// Leaves where every upstream long option is accepted.
    pub commands_all_flags: usize,
    /// ... and also implemented (the M2 milestone count).
    pub commands_done: usize,
    /// Long names whose whole option record matches, and leaves where everything matches.
    pub longs_exact: usize,
    pub commands_exact: usize,
    pub differences: Vec<String>,
}

pub fn compare(upstream: &Tree, ours: &Tree) -> Report {
    let mut r = Report::default();
    r.differences.extend(baked_defaults(upstream));
    for (path, up) in upstream {
        let Some(rs) = ours.get(path) else {
            r.differences.push(format!("`sam {path}`: missing command"));
            continue;
        };
        let leaf = up["group"] == json!(false);
        let path_refs: Vec<&str> = path.split(' ').filter(|s| !s.is_empty()).collect();
        let probe = Probe::new(&path_refs.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let mut all_present = true;
        let mut all_exact = up["arguments"] == rs["arguments"] && up["group"] == rs["group"];
        if up["arguments"] != rs["arguments"] {
            r.differences.push(format!(
                "`sam {path}` arguments: upstream {} vs sam-rs {}",
                up["arguments"], rs["arguments"]
            ));
        }
        let rs_opts: Vec<&Value> = rs["options"].as_array().into_iter().flatten().collect();
        for o in up["options"].as_array().into_iter().flatten() {
            let longs = strings(&o["long"]);
            let mine = rs_opts.iter().find(|m| m["name"] == o["name"]);
            let failures = acceptance_failures(path, o, &probe);
            let exact = mine.is_some_and(|m| *m == o) && failures.is_empty();
            if leaf {
                r.longs_total += longs.len();
                for l in &longs {
                    if accepts(o, l, &probe) {
                        r.longs_present += 1;
                    } else {
                        all_present = false;
                    }
                }
                if exact {
                    r.longs_exact += longs.len();
                }
            }
            all_exact &= exact;
            match mine {
                None => r
                    .differences
                    .push(format!("`sam {path}` {}: missing option", o["name"])),
                Some(m) => {
                    for (field, want) in o.as_object().into_iter().flatten() {
                        if &m[field] != want {
                            r.differences.push(format!(
                                "`sam {path}` {} .{field}: upstream {want} vs sam-rs {}",
                                o["name"], m[field]
                            ));
                        }
                    }
                }
            }
            r.differences.extend(failures);
        }
        for m in &rs_opts {
            if !up["options"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|o| o["name"] == m["name"])
            {
                all_exact = false;
                r.differences.push(format!(
                    "`sam {path}` {}: extra option in sam-rs",
                    m["name"]
                ));
            }
        }
        if leaf {
            r.leaves += 1;
            if all_present {
                r.commands_all_flags += 1;
                if commands::is_implemented(&path_refs) {
                    r.commands_done += 1;
                }
            }
            if all_exact {
                r.commands_exact += 1;
            }
        }
    }
    for path in ours.keys() {
        if !upstream.contains_key(path) {
            r.differences
                .push(format!("`sam {path}`: extra command in sam-rs"));
        }
    }
    r
}

impl Report {
    /// The harness output.
    pub fn render(&self, reference: &str) -> String {
        let mut out = format!("M2 CLI surface parity against {reference}\n");
        out += &format!(
            "COMMANDS WITH ALL FLAGS {} / {}   (M2 rule: counted only once also implemented; {} / {} have every flag)\n",
            self.commands_done, self.leaves, self.commands_all_flags, self.leaves
        );
        out += &format!("OPTIONS {} / {}\n", self.longs_present, self.longs_total);
        out += &format!(
            "FLAG PARITY commands {} / {}, options {} / {}   (names, aliases, shorts, negatives, type, choices, multiple, env var, hidden, default, required, value set)\n",
            self.commands_exact, self.leaves, self.longs_exact, self.longs_total
        );
        if self.differences.is_empty() {
            out += "DIFFERENCES none\n";
        } else {
            out += &format!("DIFFERENCES {}\n", self.differences.len());
            for d in &self.differences {
                out += &format!("  {d}\n");
            }
        }
        out
    }
}

/// Defaults that only make sense on the machine that ran the dump: an absolute home path,
/// a Python object repr (`<_io.TextIOWrapper ...>`), or a stringified container (`"{}"`).
/// Both sides come from the same dump, so the record diff cannot see these; this scan of
/// the shipped table and of the reference dump can.
pub fn baked_defaults(upstream: &Tree) -> Vec<String> {
    let mut found = Vec::new();
    let mut check = |where_: String, s: &str| {
        if let Some(why) = baked_reason(s) {
            found.push(format!("{where_}: default {s:?} {why}"));
        }
    };
    for c in spec::COMMANDS {
        for o in c.options {
            let strs: Vec<&str> = match o.default {
                spec::Dflt::Str(s) => vec![s],
                spec::Dflt::List(l) => l.to_vec(),
                _ => Vec::new(),
            };
            for s in strs {
                check(
                    format!("`sam {}` {} (spec_data.rs)", key(c.path), o.name),
                    s,
                );
            }
        }
    }
    for (path, c) in upstream {
        for (name, default) in c["raw_defaults"].as_object().into_iter().flatten() {
            let mut stack = vec![default];
            while let Some(v) = stack.pop() {
                match v {
                    Value::String(s) => check(format!("`sam {path}` {name} (dump)"), s),
                    Value::Array(a) => stack.extend(a),
                    Value::Object(m) => stack.extend(m.values()),
                    _ => {}
                }
            }
        }
    }
    found
}

fn baked_reason(s: &str) -> Option<&'static str> {
    let home = std::env::var("HOME").unwrap_or_default();
    let abs_home = ["/home/", "/Users/", "/root/", "C:\\Users\\"]
        .iter()
        .any(|p| s.starts_with(p))
        || (home.len() > 1 && s.starts_with(&home));
    if abs_home {
        Some("is an absolute home path (use Dflt::Home)")
    } else if s.contains("<_io.")
        || (s.starts_with('<') && s.ends_with('>'))
        || s.contains(" object at 0x")
    {
        Some("is a Python object repr")
    } else if matches!(s, "{}" | "()" | "[]" | "None" | "True" | "False")
        || s.starts_with("{'")
        || s.starts_with("('")
    {
        Some("is a stringified Python value")
    } else {
        None
    }
}

/// Spec env vars set in this process (they change the probed defaults).
pub fn env_overrides() -> Vec<&'static str> {
    spec::COMMANDS
        .iter()
        .flat_map(|c| c.options)
        .filter_map(|o| o.envvar)
        .filter(|e| std::env::var_os(e).is_some())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}
