//! click 8.1's `prompt` / `confirm` (`click/termui.py`) on the process's stdin, as Python
//! sam renders them when stdout is not a terminal (styles stripped):
//!
//! - the prompt text is `text [default]: `, written as `text [default]:` (`echo` of the
//!   right-stripped text) then `" "` (what `input(" ")` writes);
//! - the answer is `input()`'s line (only the newline is removed); end of input is click's
//!   `Abort`, printed `Aborted!` on stderr with exit 1;
//! - `prompt` repeats on an empty answer unless there is a default (`""` counts);
//! - `confirm` takes `y`/`yes`/`n`/`no` (any case, stripped), `""` for the default, and
//!   prints `Error: invalid input` and asks again otherwise;
//! - `hide_input` reads through `getpass.getpass(" ")`: with no `/dev/tty` that is
//!   `fallback_getpass`, which writes `Warning: Password input may be echoed.` and the `" "`
//!   prompt to stderr, reads stdin, and ends with a newline on stderr. (Its one-time
//!   `GetPassWarning` line is CPython's warnings output, not sam's; it is not emitted.)

use std::io::{BufRead, Write};

use super::{CmdError, CmdResult};

/// Asks questions on stdin.
#[derive(Debug, Default)]
pub struct Prompter;

impl Prompter {
    /// Ctrl-C at a prompt is click's `Abort` (see [`super::interrupt`]).
    pub fn new() -> Self {
        super::interrupt::ensure_watcher();
        Prompter
    }

    /// `click.prompt(text, default=default, type=STRING, show_default=show_default)`.
    pub fn prompt(
        &mut self,
        text: &str,
        default: Option<&str>,
        show_default: bool,
    ) -> CmdResult<String> {
        Ok(self
            .prompt_typed(text, default, show_default)?
            .unwrap_or_else(|| default.unwrap_or_default().to_owned()))
    }

    /// [`Self::prompt`] for a typed default: `None` when the answer was empty and the
    /// default is taken as is (click returns a non-string default without converting it).
    pub fn prompt_typed(
        &mut self,
        text: &str,
        default: Option<&str>,
        show_default: bool,
    ) -> CmdResult<Option<String>> {
        let shown = build_prompt(text, default.filter(|_| show_default));
        loop {
            echo_prompt(&shown, true);
            let value = {
                let _reading = super::interrupt::prompting(false);
                read_stdin_line()?
            }
            .ok_or_else(abort)?;
            if !value.is_empty() {
                return Ok(Some(value));
            }
            if default.is_some() {
                return Ok(None);
            }
        }
    }

    /// `click.prompt(text, type=STRING, hide_input=True)` (no default).
    pub fn prompt_hidden(&mut self, text: &str) -> CmdResult<String> {
        let shown = build_prompt(text, None);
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

    /// `click.confirm(text, default=default)`.
    pub fn confirm(&mut self, text: &str, default: Option<bool>) -> CmdResult<bool> {
        self.confirm_to(text, default, false)
    }

    /// `click.confirm(text, default=default, err=True)`: the prompt and `Error: invalid
    /// input` go to stderr (`input`'s space still goes to stdout).
    pub fn confirm_err(&mut self, text: &str, default: Option<bool>) -> CmdResult<bool> {
        self.confirm_to(text, default, true)
    }

    fn confirm_to(&mut self, text: &str, default: Option<bool>, err: bool) -> CmdResult<bool> {
        let hint = match default {
            None => "y/n",
            Some(true) => "Y/n",
            Some(false) => "y/N",
        };
        let shown = build_prompt(text, Some(hint));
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
            let value = line.trim().to_lowercase();
            match value.as_str() {
                "y" | "yes" => return Ok(true),
                "n" | "no" => return Ok(false),
                "" if default.is_some() => return Ok(default.unwrap_or(false)),
                _ if err => eprintln!("Error: invalid input"),
                _ => println!("Error: invalid input"),
            }
        }
    }
}

/// `_build_prompt(text, ": ", show_default, default)`.
fn build_prompt(text: &str, default: Option<&str>) -> String {
    match default {
        Some(d) => format!("{text} [{d}]: "),
        None => format!("{text}: "),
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
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line)? == 0 {
        return Ok(None);
    }
    if line.ends_with('\n') {
        line.pop();
    }
    Ok(Some(line))
}

/// `getpass.getpass(" ")` (`unix_getpass`).
fn getpass() -> CmdResult<Option<String>> {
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

/// click's `Abort`: `Aborted!` on stderr, exit 1.
fn abort() -> CmdError {
    let _ = std::io::stdout().flush();
    eprintln!("Aborted!");
    CmdError::Exit(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_text_like_click() {
        assert_eq!(
            build_prompt("\tStack Name", Some("sam-app")),
            "\tStack Name [sam-app]: "
        );
        assert_eq!(
            build_prompt("\tParameter X", Some("")),
            "\tParameter X []: "
        );
        assert_eq!(build_prompt("\tParameter X", None), "\tParameter X: ");
    }
}
