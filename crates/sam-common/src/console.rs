//! Where the commands print and how they ask. Upstream writes with `click.echo` /
//! `sys.stdout.write` (stdout), logs `LOG.info` to stderr, and prompts with
//! `click.confirm`. [`Console::live`] does the same on the real terminal;
//! [`Console::capture`] records both streams and answers prompts from a queue, for tests.
//! Colors are not emitted (click strips them when stdout is not a terminal).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// Writes `s` to `w` and flushes. `Err` only for a closed reader (`BrokenPipe`); other
/// write errors are dropped, as before.
pub fn write_all_or_broken_pipe(w: &mut impl std::io::Write, s: &[u8]) -> Result<(), BrokenPipe> {
    match w.write_all(s).and_then(|()| w.flush()) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Err(BrokenPipe),
        _ => Ok(()),
    }
}

/// The reader of stdout went away (`sam logs --tail | head`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrokenPipe;

/// `click.echo` / `sys.stdout.write` on the process's stdout. When the reader has gone,
/// click's `main` turns the `BrokenPipeError` (`EPIPE`) into a silent `sys.exit(1)`; so
/// does this, instead of `print!`'s panic (exit 101) or polling on unread.
pub fn stdout_write(s: &str) {
    let mut w = std::io::stdout().lock();
    if write_all_or_broken_pipe(&mut w, s.as_bytes()).is_err() {
        std::process::exit(1);
    }
}

#[derive(Clone, Debug)]
pub struct Console {
    inner: Arc<Mutex<Inner>>,
}

#[derive(Debug, Default)]
struct Inner {
    live: bool,
    out: String,
    err: String,
    answers: VecDeque<bool>,
    /// `shutil.get_terminal_size()[0]` (column width for the tables).
    width: usize,
}

impl Console {
    /// Print to the process's stdout/stderr and prompt on stdin.
    pub fn live() -> Self {
        let width = std::env::var("COLUMNS")
            .ok()
            .and_then(|c| c.parse().ok())
            .unwrap_or(80);
        Console {
            inner: Arc::new(Mutex::new(Inner {
                live: true,
                width,
                ..Inner::default()
            })),
        }
    }

    /// Record output; prompts take `answers` in order (then `false`). Terminal width 80,
    /// the `shutil.get_terminal_size` fallback when there is no terminal.
    pub fn capture(answers: impl IntoIterator<Item = bool>) -> Self {
        Console {
            inner: Arc::new(Mutex::new(Inner {
                live: false,
                width: 80,
                answers: answers.into_iter().collect(),
                ..Inner::default()
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn width(&self) -> usize {
        self.lock().width
    }

    /// `sys.stdout.write(s)`.
    pub fn write(&self, s: &str) {
        let mut i = self.lock();
        if i.live {
            stdout_write(s);
        } else {
            i.out.push_str(s);
        }
    }

    /// `click.echo(s)` / `click.secho(s)`: `s` and a newline.
    pub fn echo(&self, s: &str) {
        self.write(&format!("{s}\n"));
    }

    /// `LOG.info(...)` / `sys.stderr.write(...)`.
    pub fn err(&self, s: &str) {
        let mut i = self.lock();
        if i.live {
            eprint!("{s}");
        } else {
            i.err.push_str(s);
        }
    }

    pub fn info(&self, s: &str) {
        self.err(&format!("{s}\n"));
    }

    /// `click.confirm(question, default=False)`; end of input answers no.
    pub fn confirm(&self, question: &str) -> bool {
        self.confirm_checked(question).unwrap_or(false)
    }

    /// `click.confirm(question, default=False)`: `None` at end of input (click's `Abort`).
    /// Anything but `y`/`yes`/`n`/`no`/empty prints `Error: invalid input` and asks again.
    pub fn confirm_checked(&self, question: &str) -> Option<bool> {
        let mut i = self.lock();
        if i.live {
            drop(i);
            loop {
                // EPIPE-safe (`sam ... | head`), as click's echo.
                stdout_write(&format!("{question} [y/N]: "));
                let mut line = String::new();
                match std::io::stdin().read_line(&mut line) {
                    Ok(0) | Err(_) => return None,
                    Ok(_) => {}
                }
                match line.trim().to_lowercase().as_str() {
                    "y" | "yes" => return Some(true),
                    "n" | "no" | "" => return Some(false),
                    _ => stdout_write("Error: invalid input\n"),
                }
            }
        } else {
            i.out.push_str(&format!("{question} [y/N]: \n"));
            Some(i.answers.pop_front().unwrap_or(false))
        }
    }

    pub fn stdout(&self) -> String {
        self.lock().out.clone()
    }

    pub fn stderr(&self) -> String {
        self.lock().err.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_closed_reader_is_reported_not_a_panic() {
        // A socket pair, not `std::io::pipe` (Rust 1.87, above the MSRV).
        use std::os::unix::net::UnixStream;
        let (reader, mut writer) = UnixStream::pair().expect("pair");
        drop(reader);
        // Rust ignores SIGPIPE, so the write fails with EPIPE.
        assert_eq!(
            write_all_or_broken_pipe(&mut writer, b"line\n"),
            Err(BrokenPipe)
        );
        let (_reader, mut writer) = UnixStream::pair().expect("pair");
        assert_eq!(write_all_or_broken_pipe(&mut writer, b"line\n"), Ok(()));
    }
}
