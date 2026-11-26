//! click 8.1's `prompt` / `confirm` (`click/termui.py`) on the process's stdin, as Python
//! sam renders them when stdout is not a terminal (styles stripped). One API for every
//! guided flow (`init`, `pipeline init` / `bootstrap`, `deploy --guided`, `build`'s
//! `--mount-with` question):
//!
//! - the prompt text is `text (choices) [default]: `, written as its right-stripped text
//!   (`echo(prompt.rstrip(" "), nl=False)`) then `" "` (what `input(" ")` writes);
//! - the answer is `input()`'s line without its newline (`\r\n` too: stdin is text mode
//!   with universal newlines); end of input is click's `Abort`, printed `Aborted!` on
//!   stderr with exit 1 (or `Error: ` under [`AbortAsUserError`]);
//! - `prompt` repeats on an empty answer unless there is a default (`""` counts); a value
//!   outside `choices` prints click's `Error: ... is not one of ...` and asks again;
//! - `confirm` takes `y`/`yes`/`n`/`no` (any case, stripped), `""` for the default, and
//!   prints `Error: invalid input` and asks again otherwise;
//! - `hide_input` reads through `getpass.getpass(" ")`: with no `/dev/tty` that is
//!   `fallback_getpass`, which writes `Warning: Password input may be echoed.` and the `" "`
//!   prompt to stderr, reads stdin, and ends with a newline on stderr. (Its one-time
//!   `GetPassWarning` line is CPython's warnings output, not sam's; it is not emitted.)
//!
//! Every read marks stdin as being prompted (see [`super::interrupt`]), so Ctrl-C at any
//! prompt is click's `Abort`.

use std::io::{BufRead, Write};

use super::{CmdError, CmdResult};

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

/// click's `Abort`: `Aborted!` on stderr, exit 1.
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

    /// `_build_prompt(text, ": ", show_default, default, show_choices, type)`.
    fn shown(&self) -> String {
        let mut p = self.text.to_owned();
        if let (Some(c), true) = (self.choices, self.show_choices) {
            p.push_str(&format!(" ({})", c.join(", ")));
        }
        if let (Some(d), true) = (self.default, self.show_default) {
            p.push_str(&format!(" [{d}]"));
        }
        p.push_str(": ");
        p
    }

    /// Asks until the answer converts; an empty answer takes the default.
    pub fn ask(&self) -> CmdResult<String> {
        Ok(self
            .ask_typed()?
            .unwrap_or_else(|| self.default.unwrap_or_default().to_owned()))
    }

    /// [`Self::ask`] for a typed default: `None` when the answer was empty and the default
    /// is taken as is (click returns a non-string default without converting it).
    pub fn ask_typed(&self) -> CmdResult<Option<String>> {
        let shown = self.shown();
        loop {
            echo_prompt(&shown, true);
            let line = {
                let _reading = super::interrupt::prompting(false);
                read_stdin_line()?
            }
            .ok_or_else(abort)?;
            let value = if line.is_empty() {
                match self.default {
                    Some(d) if self.choices.is_some() => d.to_owned(),
                    Some(_) => return Ok(None),
                    None => continue,
                }
            } else {
                line
            };
            if let Some(c) = self.choices {
                if !c.contains(&value) {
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
            return Ok(Some(value));
        }
    }

    /// `click.prompt(text, type=STRING, hide_input=True)` (no default, no choices).
    pub fn ask_hidden(&self) -> CmdResult<String> {
        let shown = self.shown();
        loop {
            echo_prompt(&shown, false);
            let answer = {
                let _reading = super::interrupt::prompting(true);
                getpass()?
            };
            match answer {
                Some(v) if !v.is_empty() => return Ok(v),
                Some(_) => continue,
                None => {
                    // click echoes a newline when a hidden prompt is aborted.
                    println!();
                    return Err(abort());
                }
            }
        }
    }
}

/// `click.confirm(text, default)`.
pub fn confirm(text: &str, default: bool) -> CmdResult<bool> {
    confirm_to(text, default, false)
}

/// `click.confirm(text, default, err=True)`: the prompt and `Error: invalid input` go to
/// stderr (`input`'s space still goes to stdout).
pub fn confirm_err(text: &str, default: bool) -> CmdResult<bool> {
    confirm_to(text, default, true)
}

fn confirm_to(text: &str, default: bool, err: bool) -> CmdResult<bool> {
    let shown = format!("{text} [{}]: ", if default { "Y/n" } else { "y/N" });
    loop {
        if err {
            let mut e = std::io::stderr();
            let _ = write!(e, "{}", shown.trim_end_matches(' '));
            let _ = e.flush();
            echo_prompt("", true);
        } else {
            echo_prompt(&shown, true);
        }
        let line = {
            let _reading = super::interrupt::prompting(false);
            read_stdin_line()?
        }
        .ok_or_else(abort)?;
        match line.trim().to_lowercase().as_str() {
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            "" => return Ok(default),
            _ if err => eprintln!("Error: invalid input"),
            _ => echo("Error: invalid input"),
        }
    }
}

/// `echo(prompt.rstrip(" "), nl=False)`, then `input(" ")`'s space (on stdout) unless the
/// input is hidden (getpass writes its prompt elsewhere).
fn echo_prompt(shown: &str, visible: bool) {
    let mut out = std::io::stdout();
    let _ = write!(out, "{}", shown.trim_end_matches(' '));
    if visible {
        let _ = write!(out, " ");
    }
    let _ = out.flush();
}

/// `input()`: one line of stdin without its newline; `None` at end of input.
fn read_stdin_line() -> CmdResult<Option<String>> {
    super::interrupt::ensure_watcher();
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

/// `getpass.getpass(" ")` (`unix_getpass`).
fn getpass() -> CmdResult<Option<String>> {
    super::interrupt::ensure_watcher();
    if let Ok(mut tty) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
    {
        // shortcut: the answer is read from the terminal with echo on (Python turns echo
        // off with termios); upgrade when a terminal crate is in the workspace.
        let _ = write!(tty, " ");
        let _ = tty.flush();
        let mut line = String::new();
        let n = std::io::BufReader::new(&tty).read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let _ = writeln!(tty);
        if line.ends_with('\n') {
            line.pop();
        }
        return Ok(Some(line));
    }
    let mut err = std::io::stderr();
    let _ = write!(err, "Warning: Password input may be echoed.\n ");
    let _ = err.flush();
    let line = read_stdin_line()?;
    if line.is_some() {
        let _ = writeln!(err);
    }
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_text_like_click() {
        assert_eq!(
            Prompt::new("\tStack Name").default(Some("sam-app")).shown(),
            "\tStack Name [sam-app]: "
        );
        assert_eq!(
            Prompt::new("\tParameter X").default(Some("")).shown(),
            "\tParameter X []: "
        );
        assert_eq!(Prompt::new("\tParameter X").shown(), "\tParameter X: ");
        let c = ["1".to_owned(), "2".to_owned()];
        assert_eq!(
            Prompt::new("Choice").choices(&c).default(Some("1")).shown(),
            "Choice (1, 2) [1]: "
        );
        assert_eq!(
            Prompt::new("Choice")
                .choices(&c)
                .hide_choices()
                .hide_default()
                .shown(),
            "Choice: "
        );
    }

    #[test]
    fn py_repr_quotes_like_cpython() {
        assert_eq!(py_repr("a"), "'a'");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("a'\"b"), "'a\\'\"b'");
        assert_eq!(py_repr("\t\x01"), "'\\t\\x01'");
    }
}
