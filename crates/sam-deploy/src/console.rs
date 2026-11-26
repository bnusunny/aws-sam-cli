//! Where the commands print and how they ask. Upstream writes with `click.echo` /
//! `sys.stdout.write` (stdout), logs `LOG.info` to stderr, and prompts with
//! `click.confirm`. [`Console::live`] does the same on the real terminal;
//! [`Console::capture`] records both streams and answers prompts from a queue, for tests.
//! Colors are not emitted (click strips them when stdout is not a terminal).

use std::collections::VecDeque;
use std::io::Write as _;
use std::sync::{Arc, Mutex};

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
            print!("{s}");
            let _ = std::io::stdout().flush();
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
                print!("{question} [y/N]: ");
                let _ = std::io::stdout().flush();
                let mut line = String::new();
                match std::io::stdin().read_line(&mut line) {
                    Ok(0) | Err(_) => return None,
                    Ok(_) => {}
                }
                match line.trim().to_lowercase().as_str() {
                    "y" | "yes" => return Some(true),
                    "n" | "no" | "" => return Some(false),
                    _ => println!("Error: invalid input"),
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
