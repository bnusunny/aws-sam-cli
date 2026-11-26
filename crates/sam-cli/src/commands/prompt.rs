//! click's `prompt` / `confirm` on a non-tty stdin (what the guided flows read): the prompt
//! goes to stdout without a newline, the answer is the line without its `\n`, and end of
//! input is click's `Abort` (`Aborted!` on stderr, exit 1).

use std::io::{BufRead, Write};

use super::{CmdError, CmdResult};

fn read_line() -> CmdResult<Option<String>> {
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line)? == 0 {
        return Ok(None);
    }
    if line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
    Ok(Some(line))
}

thread_local! {
    static ABORT_AS_USER_ERROR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While alive, end of input at a prompt is `UserException("")` (`Error: `) instead of
/// click's `Aborted!`: samcli's `Template.run_interactive_flows` wraps every exception.
pub struct AbortAsUserError(bool);

impl AbortAsUserError {
    pub fn set() -> Self {
        AbortAsUserError(ABORT_AS_USER_ERROR.with(|c| c.replace(true)))
    }
}

impl Drop for AbortAsUserError {
    fn drop(&mut self) {
        ABORT_AS_USER_ERROR.with(|c| c.set(self.0));
    }
}

fn abort() -> CmdError {
    let _ = std::io::stdout().flush();
    if ABORT_AS_USER_ERROR.with(|c| c.get()) {
        return super::user("");
    }
    eprintln!("Aborted!");
    CmdError::Exit(1)
}

/// `click.echo(text)`.
pub fn echo(text: &str) {
    println!("{text}");
}

/// Python's `repr()` of a str (quotes and escapes as CPython picks them).
pub fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// One `click.prompt` call.
pub struct Prompt<'a> {
    pub text: &'a str,
    pub default: Option<&'a str>,
    pub show_default: bool,
    pub choices: Option<&'a [String]>,
    pub show_choices: bool,
}

impl<'a> Prompt<'a> {
    /// `click.prompt(text, type=click.STRING)`.
    pub fn new(text: &'a str) -> Self {
        Prompt {
            text,
            default: None,
            show_default: true,
            choices: None,
            show_choices: true,
        }
    }
    pub fn default(mut self, d: Option<&'a str>) -> Self {
        self.default = d;
        self
    }
    pub fn choices(mut self, c: &'a [String]) -> Self {
        self.choices = Some(c);
        self
    }
    pub fn hide_default(mut self) -> Self {
        self.show_default = false;
        self
    }
    pub fn hide_choices(mut self) -> Self {
        self.show_choices = false;
        self
    }

    /// Asks until the answer converts: an empty answer takes the default (or asks again
    /// when there is none); a value outside `choices` prints click's `Error: ...`.
    pub fn ask(&self) -> CmdResult<String> {
        let mut p = self.text.to_owned();
        if let (Some(c), true) = (self.choices, self.show_choices) {
            p.push_str(&format!(" ({})", c.join(", ")));
        }
        if let (Some(d), true) = (self.default, self.show_default) {
            p.push_str(&format!(" [{d}]"));
        }
        p.push_str(": ");
        loop {
            print!("{p}");
            let _ = std::io::stdout().flush();
            let Some(line) = read_line()? else {
                return Err(abort());
            };
            let value = if line.is_empty() {
                match self.default {
                    Some(d) => d.to_owned(),
                    None => continue,
                }
            } else {
                line
            };
            if let Some(c) = self.choices {
                if !c.iter().any(|x| *x == value) {
                    let list: Vec<String> = c.iter().map(|x| py_repr(x)).collect();
                    if c.len() == 1 {
                        echo(&format!("Error: {} is not {}.", py_repr(&value), list[0]));
                    } else {
                        echo(&format!(
                            "Error: {} is not one of {}.",
                            py_repr(&value),
                            list.join(", ")
                        ));
                    }
                    continue;
                }
            }
            return Ok(value);
        }
    }
}

/// `click.confirm(text, default)`.
pub fn confirm(text: &str, default: bool) -> CmdResult<bool> {
    let p = format!("{text} [{}]: ", if default { "Y/n" } else { "y/N" });
    loop {
        print!("{p}");
        let _ = std::io::stdout().flush();
        let Some(line) = read_line()? else {
            return Err(abort());
        };
        match line.to_lowercase().trim() {
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            "" => return Ok(default),
            _ => echo("Error: invalid input"),
        }
    }
}
