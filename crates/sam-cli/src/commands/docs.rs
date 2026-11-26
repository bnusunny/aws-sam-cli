//! `sam docs` (upstream samcli/commands/docs, samcli/lib/docs).
//!
//! Upstream builds the command dynamically from `sys.argv[2:]`: every word after `docs` that
//! does not start with `-` is a sub-command (`sam docs local invoke`), resolved against
//! `documentation_links.json`. It opens the page with Python's `webbrowser` and prints
//! `Documentation page opened in a browser.`; when no browser can be found it prints the
//! URL to stderr instead. Exit 0 either way; an unknown sub-command is a `UserException`.
//!
//! The click parsing is dynamic too, so `sam docs` is handled here before the clap tree.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::CmdResult;
use crate::params::Invocation;

const LINKS: &str = include_str!("docs_links.json");
const LANDING_PAGE: &str =
    "https://docs.aws.amazon.com/serverless-application-model/latest/developerguide/what-is-sam.html";
const SUCCESS_MESSAGE: &str = "Documentation page opened in a browser.";

fn links() -> Map<String, Value> {
    serde_json::from_str(LINKS).expect("documentation_links.json is a JSON object")
}

/// Reached only through the clap tree, which `run_argv` pre-empts.
pub async fn run(_inv: &Invocation) -> CmdResult {
    std::process::exit(run_argv(&std::env::args_os().collect::<Vec<_>>()));
}

/// `sam docs ...` from the raw argv (`argv[0]` = program, `argv[1]` = `docs`); the exit code.
pub fn run_argv(argv: &[OsString]) -> i32 {
    let rest: Vec<String> = argv
        .iter()
        .skip(2)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    // click resolves the words before an option; the first option decides the frame.
    let mut words: Vec<&str> = Vec::new();
    for (i, a) in rest.iter().enumerate() {
        // `--` ends the options: every later token is a (sub-)command word, as in click.
        if a == "--" {
            words.extend(rest[i + 1..].iter().map(String::as_str));
            break;
        }
        if a == "--help" || a == "-h" {
            print_help(&words);
            return 0;
        }
        if a.starts_with('-') && a.len() > 1 {
            let name = if a.starts_with("--") {
                a.split('=').next().unwrap_or(a).to_owned()
            } else {
                a.chars().take(2).collect()
            };
            // A group when more words follow the option (click parses group options first).
            let group = rest[i + 1..].iter().any(|w| !w.starts_with('-'));
            let path = std::iter::once("sam docs")
                .chain(words.iter().copied())
                .collect::<Vec<_>>()
                .join(" ");
            let usage = if group {
                format!("{path} [OPTIONS] COMMAND [ARGS]...")
            } else {
                format!("{path} [OPTIONS]")
            };
            eprint!(
                "\nUsage: {usage}\nTry '{path} -h' for help.\n\nError: No such option: {name}\n"
            );
            return 2;
        }
        words.push(a);
    }
    // `DocsCommandContext.sub_commands`: `sys.argv[2:]` without the flags.
    let command = words.join(" ");
    let links = links();
    if !words.is_empty() && !links.contains_key(&command) {
        let all: Vec<String> = links.keys().map(|k| format!("sam docs {k}")).collect();
        eprintln!(
            "Error: Command not found. Try using one of the following available commands:\n{}",
            all.join("\n")
        );
        return 1;
    }
    let url = links
        .get(&command)
        .and_then(Value::as_str)
        .unwrap_or(LANDING_PAGE);
    tracing::debug!("Launching {url} in a browser.");
    match browser() {
        Some(b) => {
            b.open(url);
            println!("{SUCCESS_MESSAGE}");
        }
        None => eprintln!(
            "Failed to open a web browser. Use the following link to navigate to the documentation page: {url}"
        ),
    }
    0
}

fn print_help(words: &[&str]) {
    let path = std::iter::once("sam docs")
        .chain(words.iter().copied())
        .collect::<Vec<_>>()
        .join(" ");
    println!("Usage: {path} [OPTIONS]\n\n  Open the documentation in a browser.\n\nCommands:");
    for k in links().keys() {
        println!("  sam docs {k}");
    }
}

/// A `webbrowser.GenericBrowser`: the program and its arguments, `%s` being the URL.
struct Browser {
    program: String,
    args: Vec<String>,
}

impl Browser {
    /// `GenericBrowser.open`: runs the browser with inherited stdio and waits. Its result
    /// (and a browser that cannot be started) is ignored, as `sam docs` ignores `open`'s.
    fn open(&self, url: &str) {
        let args: Vec<String> = self.args.iter().map(|a| a.replace("%s", url)).collect();
        if let Ok(mut child) = std::process::Command::new(&self.program).args(args).spawn() {
            let _ = child.wait();
        }
    }
}

/// `webbrowser.get(None)` on a POSIX system: each `BROWSER` entry (`:`-separated, in
/// order; one with `%s` is split shell-style, else the whole entry is the program), then
/// the X / Wayland openers when a display is set, then the console browsers on PATH.
///
/// shortcut: a `BROWSER` entry naming a browser Python knows by basename (firefox, lynx ...)
/// is run as a generic browser, not through Python's browser-specific class (remote actions
/// such as `firefox -new-tab`); upgrade if a case needs it.
fn browser() -> Option<Browser> {
    if let Some(v) = std::env::var_os("BROWSER") {
        for entry in v.to_string_lossy().split(':').filter(|e| !e.is_empty()) {
            if entry.contains("%s") {
                let mut parts = shell_split(entry);
                if parts.last().map(String::as_str) == Some("&") {
                    parts.pop();
                }
                if parts.is_empty() {
                    continue;
                }
                let program = parts.remove(0);
                return Some(Browser {
                    program,
                    args: parts,
                });
            }
            return Some(Browser {
                program: entry.to_owned(),
                args: vec!["%s".into()],
            });
        }
    }
    let display = std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty())
        || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|d| !d.is_empty());
    let mut candidates: Vec<(&str, Vec<&str>)> = Vec::new();
    if display {
        candidates.extend([
            ("xdg-open", vec!["%s"]),
            ("gio", vec!["open", "--", "%s"]),
            ("gnome-open", vec!["%s"]),
            ("x-www-browser", vec!["%s"]),
            ("firefox", vec!["%s"]),
            ("google-chrome", vec!["%s"]),
            ("chromium", vec!["%s"]),
            ("chromium-browser", vec!["%s"]),
        ]);
    }
    candidates.extend([
        ("www-browser", vec!["%s"]),
        ("links", vec!["%s"]),
        ("elinks", vec!["%s"]),
        ("lynx", vec!["%s"]),
        ("w3m", vec!["%s"]),
    ]);
    candidates.into_iter().find_map(|(name, args)| {
        which(name).map(|p| Browser {
            program: p.display().to_string(),
            args: args.into_iter().map(str::to_owned).collect(),
        })
    })
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p)
            .map(|d| d.join(name))
            .find(|f| is_executable(f))
    })
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `shlex.split` for the plain cases a `BROWSER` entry uses: whitespace, single and double
/// quotes, backslash escapes.
fn shell_split(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    cur.push(q);
                }
            }
            '"' => {
                in_word = true;
                while let Some(q) = chars.next() {
                    match q {
                        '"' => break,
                        '\\' => {
                            if let Some(n) = chars.next() {
                                cur.push(n);
                            }
                        }
                        q => cur.push(q),
                    }
                }
            }
            '\\' => {
                in_word = true;
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            c if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_split_handles_quotes() {
        assert_eq!(
            shell_split(r#"a 'b c' "d\"e" f\ g"#),
            vec!["a", "b c", "d\"e", "f g"]
        );
    }

    #[test]
    fn links_keep_upstream_order() {
        let keys: Vec<String> = links().keys().cloned().collect();
        assert_eq!(keys.first().map(String::as_str), Some("config"));
        assert_eq!(keys.last().map(String::as_str), Some("traces"));
    }
}
