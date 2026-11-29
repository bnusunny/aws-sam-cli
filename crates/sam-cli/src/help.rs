//! `--help` rendered byte for byte as upstream sam 1.174.1 (click 8.1.8) renders it.
//!
//! `help_data.json` (from `tools/dump_help.sh`) holds, per command, the calls its upstream
//! `format_help` makes on the click `HelpFormatter` ("ops"), recorded width-independently.
//! [`Formatter`] is a port of click's `HelpFormatter` plus samcli's
//! `RootCommandHelpTextFormatter` / `CommandHelpTextFormatter` overrides, and replays them
//! at the terminal width ([`width`]). Plain-click pages (the `generate-event` service and
//! event levels) build the same formatter calls in code.
//!
//! Upstream: `click/formatting.py`, `click/_textwrap.py`, Python's `textwrap`,
//! `samcli/cli/formatters.py`, `samcli/cli/row_modifiers.py`, `samcli/commands/common/formatters.py`.

use std::io::{IsTerminal, Write};
use std::sync::OnceLock;

use serde_json::Value;

/// click's `style()` codes samcli uses.
const BOLD: &str = "\x1b[1m";
const UNDERLINE: &str = "\x1b[4m";
const GREEN: &str = "\x1b[32m";
const BRIGHT_YELLOW: &str = "\x1b[93m";
const RESET: &str = "\x1b[0m";

/// The help width: samcli's root context sets `terminal_width` to
/// `max(shutil.get_terminal_size().columns - 5, 60)` and every child context inherits it
/// (75 with no terminal and no `COLUMNS`).
pub fn width() -> usize {
    (terminal_columns().saturating_sub(5)).max(60)
}

/// `shutil.get_terminal_size().columns`: `COLUMNS` when it is a positive integer, else the
/// size of the terminal on stdout, else 80.
fn terminal_columns() -> usize {
    let env = std::env::var("COLUMNS")
        .ok()
        .and_then(|v| py_int(&v))
        .unwrap_or(0);
    if env > 0 {
        return usize::try_from(env).unwrap_or(usize::MAX);
    }
    match terminal_size::terminal_size_of(std::io::stdout()) {
        Some((terminal_size::Width(w), _)) if w > 0 => usize::from(w),
        _ => 80,
    }
}

/// Python `int(s)` for a decimal string: surrounding whitespace, an optional sign, and single
/// underscores between digits (`1_000`). `None` where Python raises `ValueError`.
/// shortcut: ASCII digits only (Python also takes other Unicode decimal digits).
fn py_int(s: &str) -> Option<i64> {
    let s = py_strip(s);
    let (neg, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let ok = !digits.is_empty()
        && !digits.starts_with('_')
        && !digits.ends_with('_')
        && !digits.contains("__")
        && digits.chars().all(|c| c.is_ascii_digit() || c == '_');
    if !ok {
        return None;
    }
    let n: i64 = digits.replace('_', "").parse().ok()?;
    Some(if neg { -n } else { n })
}

/// The rich console's width (rich 15 `Console.size`, the console writing to stdout).
fn rich_width() -> usize {
    let tty = terminal_size::terminal_size_of(std::io::stdin())
        .or_else(|| terminal_size::terminal_size_of(std::io::stdout()))
        .or_else(|| terminal_size::terminal_size_of(std::io::stderr()))
        .map(|(terminal_size::Width(w), _)| usize::from(w));
    rich_width_with(
        &|k| std::env::var(k).ok(),
        std::io::stdout().is_terminal(),
        tty,
    )
}

/// rich's width rules over `var` (the environment), whether stdout is a terminal, and the
/// size of the first of stdin / stdout / stderr that is one:
/// - `COLUMNS` and `LINES` both all digits: `COLUMNS`, as is (0 included);
/// - a dumb `TERM` (`dumb` / `unknown`) while the console is a terminal
///   (`Console.is_terminal`: `TTY_COMPATIBLE`, then `FORCE_COLOR`, then stdout): 80;
/// - `COLUMNS` all digits: `COLUMNS`, as is;
/// - else the terminal's width when not 0, else 80.
fn rich_width_with(
    var: &dyn Fn(&str) -> Option<String>,
    stdout_tty: bool,
    tty: Option<usize>,
) -> usize {
    let digits = |k: &str| {
        var(k)
            .filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()))
            .map(|v| v.parse::<usize>().unwrap_or(usize::MAX))
    };
    let columns = digits("COLUMNS");
    if let (Some(w), Some(_)) = (columns, digits("LINES")) {
        return w;
    }
    let is_terminal = match var("TTY_COMPATIBLE").as_deref() {
        Some("0") => false,
        Some("1") => true,
        _ => var("FORCE_COLOR").map_or(stdout_tty, |v| !v.is_empty()),
    };
    let term = var("TERM").unwrap_or_default().to_lowercase();
    if is_terminal && matches!(term.as_str(), "dumb" | "unknown") {
        return 80;
    }
    columns.unwrap_or(match tty {
        Some(w) if w > 0 => w,
        _ => 80,
    })
}

/// rich `Console.print` output, each line cropped at the console width.
fn crop_lines(text: &str, width: usize) -> String {
    if width == 0 {
        // `Console.render` yields nothing below width 1 (the closing newline included).
        return String::new();
    }
    text.split('\n')
        .map(|l| l.chars().take(width).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

/// `click.echo(text)` to stdout: ANSI styles are kept only on a terminal.
pub fn echo(text: &str) {
    let _ = writeln!(std::io::stdout(), "{}", for_stdout(text));
}

/// `text` as `click.echo` writes it to stdout (styles stripped unless stdout is a terminal).
pub fn for_stdout(text: &str) -> String {
    if std::io::stdout().is_terminal() {
        text.to_owned()
    } else {
        strip_ansi(text)
    }
}

/// `text` as `click.echo(err=True)` writes it to stderr (styles stripped unless stderr is a
/// terminal).
pub fn for_stderr(text: &str) -> String {
    if std::io::stderr().is_terminal() {
        text.to_owned()
    } else {
        strip_ansi(text)
    }
}

/// click `_ansi_re` (`\033\[[;?0-9]*[a-zA-Z]`) removed.
pub fn strip_ansi(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < c.len() {
        if c[i] == '\x1b' && c.get(i + 1) == Some(&'[') {
            let mut j = i + 2;
            while j < c.len() && (c[j] == ';' || c[j] == '?' || c[j].is_ascii_digit()) {
                j += 1;
            }
            if j < c.len() && c[j].is_ascii_alphabetic() {
                i = j + 1;
                continue;
            }
        }
        out.push(c[i]);
        i += 1;
    }
    out
}

/// click `term_len`.
fn term_len(s: &str) -> usize {
    strip_ansi(s).chars().count()
}

/// Python `len(str)`.
fn len(s: &str) -> usize {
    s.chars().count()
}

/// Python `str.isspace` for one character.
fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

fn py_strip(s: &str) -> &str {
    s.trim_matches(py_isspace)
}

/// Python `str.ljust(n)`.
fn ljust(s: &str, n: usize) -> String {
    let l = len(s);
    if l >= n {
        s.to_owned()
    } else {
        format!("{s}{}", " ".repeat(n - l))
    }
}

/// Python `f"{s:>{n}}"`.
fn rjust(s: &str, n: usize) -> String {
    let l = len(s);
    if l >= n {
        s.to_owned()
    } else {
        format!("{}{s}", " ".repeat(n - l))
    }
}

/// Python `str.splitlines()`.
fn splitlines(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\r' => {
                if it.peek() == Some(&'\n') {
                    it.next();
                }
                out.push(std::mem::take(&mut cur));
            }
            '\n' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}'
            | '\u{2029}' => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Python `str.expandtabs()` (tab size 8).
fn expandtabs(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut col = 0;
    for c in s.chars() {
        match c {
            '\t' => {
                let n = 8 - col % 8;
                out.push_str(&" ".repeat(n));
                col += n;
            }
            '\n' | '\r' => {
                out.push(c);
                col = 0;
            }
            c => {
                out.push(c);
                col += 1;
            }
        }
    }
    out
}

// ---- Python textwrap (as click's TextWrapper subclass configures it) ----

/// `textwrap._whitespace`.
fn tw_space(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0b' | '\x0c' | '\r' | ' ')
}

/// regex `\w`.
fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `[^\d\W]`.
fn letter(c: char) -> bool {
    word(c) && !c.is_numeric()
}

/// `[\w!"\'&.,?]`.
fn word_punct(c: char) -> bool {
    word(c) || matches!(c, '!' | '"' | '\'' | '&' | '.' | ',' | '?')
}

/// `TextWrapper.wordsep_re.split(text)` without empty pieces (`break_on_hyphens=True`).
fn split_chunks(text: &str) -> Vec<String> {
    let c: Vec<char> = text.chars().collect();
    let at = |i: usize| c.get(i).copied();
    let is = |i: usize, f: fn(char) -> bool| at(i).is_some_and(f);
    // `-{2,}(?=\w)` at `i`: the run's end when it matches.
    let em_dash = |i: usize| -> bool {
        let mut j = i;
        while at(j) == Some('-') {
            j += 1;
        }
        j - i >= 2 && is(j, word)
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        let end = if tw_space(c[i]) {
            let mut j = i;
            while j < c.len() && tw_space(c[j]) {
                j += 1;
            }
            j
        } else if i > 0 && word_punct(c[i - 1]) && c[i] == '-' && em_dash(i) {
            let mut j = i;
            while at(j) == Some('-') {
                j += 1;
            }
            j
        } else {
            // `\S+?` then: a hyphenated-word break, the end of the word, or an em-dash.
            let mut j = i + 1;
            loop {
                if at(j) == Some('-') {
                    let behind = (j >= 2 && is(j - 2, letter) && is(j - 1, letter))
                        || (j >= 3
                            && is(j - 3, letter)
                            && at(j - 2) == Some('-')
                            && is(j - 1, letter));
                    let ahead = is(j + 1, letter)
                        && (is(j + 2, letter) || (at(j + 2) == Some('-') && is(j + 3, letter)));
                    if behind && ahead {
                        break j + 1;
                    }
                }
                if j >= c.len() || tw_space(c[j]) {
                    break j;
                }
                if word_punct(c[j - 1]) && em_dash(j) {
                    break j;
                }
                j += 1;
            }
        };
        out.push(c[i..end].iter().collect());
        i = end;
    }
    out
}

/// click's `TextWrapper` (Python `textwrap.TextWrapper` with `replace_whitespace=False` and
/// click's own `_handle_long_word`).
struct TextWrapper {
    width: usize,
    initial_indent: String,
    subsequent_indent: String,
}

impl TextWrapper {
    fn wrap(&self, text: &str) -> Vec<String> {
        let mut chunks: Vec<String> = split_chunks(&expandtabs(text));
        chunks.reverse();
        let blank = |s: &str| s.chars().all(py_isspace);
        let mut lines: Vec<String> = Vec::new();
        while !chunks.is_empty() {
            let mut cur: Vec<String> = Vec::new();
            let mut cur_len: i64 = 0;
            let indent = if lines.is_empty() {
                &self.initial_indent
            } else {
                &self.subsequent_indent
            };
            let width = self.width as i64 - len(indent) as i64;
            if !lines.is_empty() && chunks.last().is_some_and(|c| blank(c)) {
                chunks.pop();
            }
            while let Some(c) = chunks.last() {
                let l = len(c) as i64;
                if cur_len + l <= width {
                    cur_len += l;
                    cur.push(chunks.pop().expect("non-empty"));
                } else {
                    break;
                }
            }
            if chunks.last().is_some_and(|c| len(c) as i64 > width) {
                // click `_handle_long_word` (break_long_words=True).
                let space_left = (width - cur_len).max(1) as usize;
                let last: Vec<char> = chunks.last().expect("non-empty").chars().collect();
                let cut = space_left.min(last.len());
                cur.push(last[..cut].iter().collect());
                *chunks.last_mut().expect("non-empty") = last[cut..].iter().collect();
            }
            if cur.last().is_some_and(|c| blank(c)) {
                cur.pop();
            }
            if !cur.is_empty() {
                lines.push(format!("{indent}{}", cur.concat()));
            }
        }
        lines
    }

    fn fill(&self, text: &str) -> String {
        self.wrap(text).join("\n")
    }

    fn indent_only(&self, text: &str) -> String {
        splitlines(text)
            .iter()
            .enumerate()
            .map(|(i, l)| {
                let indent = if i == 0 {
                    &self.initial_indent
                } else {
                    &self.subsequent_indent
                };
                format!("{indent}{l}")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// click `formatting.wrap_text`.
fn wrap_text(
    text: &str,
    width: usize,
    initial: &str,
    subsequent: &str,
    paragraphs: bool,
) -> String {
    let text = expandtabs(text);
    let wrapper = |extra: &str| TextWrapper {
        width,
        initial_indent: format!("{initial}{extra}"),
        subsequent_indent: format!("{subsequent}{extra}"),
    };
    if !paragraphs {
        return wrapper("").fill(&text);
    }
    let mut p: Vec<(usize, bool, String)> = Vec::new();
    let mut buf: Vec<String> = Vec::new();
    let mut indent: Option<usize> = None;
    let flush =
        |buf: &mut Vec<String>, indent: Option<usize>, p: &mut Vec<(usize, bool, String)>| {
            if buf.is_empty() {
                return;
            }
            if py_strip(&buf[0]) == "\x08" {
                p.push((indent.unwrap_or(0), true, buf[1..].join("\n")));
            } else {
                p.push((indent.unwrap_or(0), false, buf.join(" ")));
            }
            buf.clear();
        };
    for line in splitlines(&text) {
        if line.is_empty() {
            flush(&mut buf, indent, &mut p);
            indent = None;
        } else {
            let mut line = line;
            if indent.is_none() {
                let orig = term_len(&line);
                line = line.trim_start_matches(py_isspace).to_owned();
                indent = Some(orig - term_len(&line));
            }
            buf.push(line);
        }
    }
    flush(&mut buf, indent, &mut p);
    p.iter()
        .map(|(indent, raw, text)| {
            let w = wrapper(&" ".repeat(*indent));
            if *raw {
                w.indent_only(text)
            } else {
                w.fill(text)
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// click `utils.make_default_short_help`.
fn make_default_short_help(help: &str, max_length: i64) -> String {
    let help = match help.find("\n\n") {
        Some(end) => &help[..end],
        None => help,
    };
    let mut words: Vec<&str> = help.split(py_isspace).filter(|w| !w.is_empty()).collect();
    if words.is_empty() {
        return String::new();
    }
    if words[0] == "\x08" {
        words.remove(0);
    }
    let mut total: i64 = 0;
    let last = words.len() as i64 - 1;
    let mut i: i64 = 0;
    let mut truncated = false;
    for (n, w) in words.iter().enumerate() {
        i = n as i64;
        total += len(w) as i64 + i64::from(n > 0);
        if total > max_length {
            truncated = true;
            break;
        }
        if w.ends_with('.') {
            return words[..=n].join(" ");
        }
        if total == max_length && i != last {
            truncated = true;
            break;
        }
    }
    if !truncated {
        return words.join(" ");
    }
    total += 3;
    while i > 0 {
        total -= len(words[i as usize]) as i64 + i64::from(i > 0);
        if total <= max_length {
            break;
        }
        i -= 1;
    }
    format!("{}...", words[..i as usize].join(" "))
}

// ---- the formatter ----

/// Which formatter class renders the page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    /// click's plain `HelpFormatter`.
    Plain,
    /// `RootCommandHelpTextFormatter` or a subclass: styled usage / headings / sections and
    /// row modifiers, `left_justification_length = min(want, width // 2 - 2)`.
    Root { want: usize },
    /// `DocsCommandHelpTextFormatter`: `left_justification_length = width // 2 - 2`.
    Docs,
}

/// A row of `write_rd` / `write_text_rows` (samcli `RowDefinition`).
#[derive(Debug, Clone)]
pub struct Row {
    pub name: String,
    pub text: String,
    pub mods: Vec<String>,
}

pub struct Formatter {
    kind: Kind,
    width: usize,
    indent_increment: usize,
    current_indent: usize,
    ljust: usize,
    buffer: String,
    writes: usize,
}

fn style(text: &str, codes: &[&str]) -> String {
    format!("{}{text}{RESET}", codes.concat())
}

impl Formatter {
    pub fn new(kind: Kind, width: usize) -> Self {
        let half = (width / 2).saturating_sub(2);
        let ljust = match kind {
            Kind::Plain => 0,
            Kind::Root { want } => want.min(half),
            Kind::Docs => half,
        };
        Formatter {
            kind,
            width,
            indent_increment: 2,
            current_indent: 0,
            ljust,
            buffer: String::new(),
            writes: 0,
        }
    }

    fn styled(&self) -> bool {
        self.kind != Kind::Plain
    }

    pub fn write(&mut self, s: &str) {
        self.buffer.push_str(s);
        self.writes += 1;
    }

    pub fn indent(&mut self) {
        self.current_indent += self.indent_increment;
    }

    pub fn dedent(&mut self) {
        self.current_indent = self.current_indent.saturating_sub(self.indent_increment);
    }

    /// `HelpFormatter.write_usage` (samcli's override styles it and writes a blank line first).
    pub fn write_usage(&mut self, prog: &str, args: &str, prefix: Option<&str>) {
        if self.styled() {
            let prefix = match prefix {
                None => format!("{} ", style("Usage:", &[BOLD, UNDERLINE])),
                Some(p) => style(p, &[BOLD, UNDERLINE]),
            };
            self.write("\n");
            let prog = style(prog, &[BOLD]);
            self.base_usage(&prog, args, &prefix);
        } else {
            self.base_usage(prog, args, prefix.unwrap_or("Usage: "));
        }
    }

    fn base_usage(&mut self, prog: &str, args: &str, prefix: &str) {
        // `f"{prefix:>{self.current_indent}}{prog} "`.
        let usage_prefix = format!("{}{prog} ", rjust(prefix, self.current_indent));
        let text_width = self.width as i64 - self.current_indent as i64;
        if text_width >= term_len(&usage_prefix) as i64 + 20 {
            let indent = " ".repeat(term_len(&usage_prefix));
            let w = wrap_text(
                args,
                text_width.max(1) as usize,
                &usage_prefix,
                &indent,
                false,
            );
            self.write(&w);
        } else {
            self.write(&usage_prefix);
            self.write("\n");
            let indent = " ".repeat(self.current_indent.max(term_len(prefix)) + 4);
            let w = wrap_text(args, text_width.max(1) as usize, &indent, &indent, false);
            self.write(&w);
        }
        self.write("\n");
    }

    pub fn write_heading(&mut self, heading: &str) {
        let heading = if self.styled() {
            style(heading, &[BOLD])
        } else {
            heading.to_owned()
        };
        let line = format!("{}{heading}:\n", " ".repeat(self.current_indent));
        self.write(&line);
    }

    pub fn write_paragraph(&mut self) {
        if self.writes > 0 {
            self.write("\n");
        }
    }

    pub fn write_text(&mut self, text: &str) {
        let indent = " ".repeat(self.current_indent);
        let w = wrap_text(text, self.width, &indent, &indent, true);
        self.write(&w);
        self.write("\n");
    }

    pub fn write_dl(&mut self, rows: &[(String, String)], col_max: usize, col_spacing: usize) {
        let w0 = rows.iter().map(|r| term_len(&r.0)).max().unwrap_or(0);
        let first_col = w0.min(col_max) + col_spacing;
        for (first, second) in rows {
            let line = format!("{}{first}", " ".repeat(self.current_indent));
            self.write(&line);
            if second.is_empty() {
                self.write("\n");
                continue;
            }
            if term_len(first) <= first_col - col_spacing {
                self.write(&" ".repeat(first_col - term_len(first)));
            } else {
                self.write("\n");
                self.write(&" ".repeat(first_col + self.current_indent));
            }
            let text_width = (self.width as i64 - first_col as i64 - 2).max(10) as usize;
            let wrapped = wrap_text(second, text_width, "", "", true);
            let lines = splitlines(&wrapped);
            match lines.split_first() {
                Some((head, rest)) => {
                    self.write(&format!("{head}\n"));
                    for l in rest {
                        let s = format!("{}{l}\n", " ".repeat(first_col + self.current_indent));
                        self.write(&s);
                    }
                }
                None => self.write("\n"),
            }
        }
    }

    /// samcli row modifiers: `BaseLineRowModifier` then the row's own.
    fn modify(&self, row: &Row) -> (String, String) {
        let j = self.ljust;
        let mut name = ljust(&row.name, j);
        let mut text = ljust(py_strip(&row.text), j);
        for m in &row.mods {
            match m.as_str() {
                "HighlightNewRowNameModifier" => {
                    name = style(
                        &ljust(&format!("{} NEW!", py_strip(&name)), j),
                        &[BRIGHT_YELLOW, BOLD],
                    );
                    text = py_strip(&text).to_owned();
                }
                "ShowcaseRowModifier" => {
                    name = style(&ljust(&name, j), &[GREEN]);
                    text = style(py_strip(&text), &[GREEN]);
                }
                "BaseLineRowModifier" => {
                    name = ljust(&name, j);
                    text = ljust(py_strip(&text), j);
                }
                other => unreachable!("row modifier {other} is not ported"),
            }
        }
        (name, text)
    }

    pub fn write_rd(&mut self, rows: &[Row], col_max: usize, col_spacing: usize) {
        let rows: Vec<(String, String)> = rows.iter().map(|r| self.modify(r)).collect();
        self.write_dl(&rows, col_max, col_spacing);
    }

    pub fn write_text_rows(&mut self, rows: &[Row]) {
        for r in rows {
            let (name, _) = self.modify(r);
            let line = format!(
                "{}{}\n",
                " ".repeat(self.current_indent),
                name.trim_end_matches(py_isspace)
            );
            self.write(&line);
        }
    }

    /// `section(name)` enter (`end_section` leaves it).
    pub fn section(&mut self, name: &str) {
        let name = if self.styled() {
            style(name, &[BOLD, UNDERLINE])
        } else {
            name.to_owned()
        };
        self.write_paragraph();
        self.write_heading(&name);
        self.indent();
    }

    pub fn end_section(&mut self) {
        self.dedent();
    }

    /// samcli `indented_section(name, extra_indents)` enter.
    pub fn indented_section(&mut self, name: &str, extra: usize) {
        self.section(name);
        for _ in 0..extra {
            self.indent();
        }
    }

    pub fn end_indented_section(&mut self, extra: usize) {
        for _ in 0..extra {
            self.dedent();
        }
        self.end_section();
    }

    /// Everything written so far.
    pub fn buffer(&self) -> &str {
        &self.buffer
    }

    /// `Command.get_help`: the buffer without trailing newlines.
    pub fn getvalue(&self) -> String {
        self.buffer.trim_end_matches('\n').to_owned()
    }
}

// ---- recorded upstream pages ----

fn data() -> &'static Value {
    static DATA: OnceLock<Value> = OnceLock::new();
    DATA.get_or_init(|| {
        serde_json::from_str(include_str!("help_data.json")).expect("help_data.json")
    })
}

fn entry(path: &[&str]) -> Option<&'static Value> {
    data()["commands"].as_array()?.iter().find(|c| {
        c["path"].as_array().is_some_and(|p| {
            p.iter()
                .map(|s| s.as_str().unwrap_or(""))
                .eq(path.iter().copied())
        })
    })
}

/// Whether upstream's help for `path` was recorded.
pub fn has_page(path: &[&str]) -> bool {
    entry(path).is_some()
}

fn kind_of(f: &Value) -> Kind {
    match (&f["ljust"], f["class"].as_str()) {
        (_, Some("HelpFormatter")) => Kind::Plain,
        (Value::String(s), _) if s == "docs" => Kind::Docs,
        (Value::Number(n), _) => Kind::Root {
            want: n.as_u64().unwrap_or(0) as usize,
        },
        other => unreachable!("formatter {other:?} is not ported"),
    }
}

/// The page of `path` at `width`, as `get_help()` returns it (ANSI styles included).
/// `prog` replaces the recorded program in the usage line (`sam docs <words>`).
pub fn render(path: &[&str], width: usize, prog: Option<&str>) -> Option<String> {
    render_with(path, width, rich_width(), prog)
}

/// [`render`] with the rich console's width given too.
pub fn render_with(path: &[&str], width: usize, rich: usize, prog: Option<&str>) -> Option<String> {
    let e = entry(path)?;
    let captures = e["rich"].as_array().cloned().unwrap_or_default();
    let mut f = Formatter::new(kind_of(&e["formatter"]), width);
    let shorts = e["shorts"].as_array().cloned().unwrap_or_default();
    // `get_short_help_str(limit)` tokens (`\0<n>\0`), limit = width + offset.
    let resolve = |s: &str| -> String {
        if !s.contains('\0') {
            return s.to_owned();
        }
        let parts: Vec<&str> = s.split('\0').collect();
        let mut out = String::new();
        for (i, p) in parts.iter().enumerate() {
            if i % 2 == 0 {
                out.push_str(p);
                continue;
            }
            if let Some(n) = p.strip_prefix('r') {
                let text = captures[n.parse::<usize>().expect("rich token")]
                    .as_str()
                    .unwrap_or("");
                out.push_str(&crop_lines(text, rich));
                continue;
            }
            let sh = &shorts[p.parse::<usize>().expect("short-help token")];
            let mut text = match (sh["short_help"].as_str(), sh["help"].as_str()) {
                (Some(s), _) if !s.is_empty() => s.to_owned(),
                (_, Some(h)) if !h.is_empty() => {
                    make_default_short_help(h, width as i64 + sh["offset"].as_i64().unwrap_or(0))
                }
                _ => String::new(),
            };
            if sh["deprecated"].as_bool() == Some(true) {
                text = format!("(Deprecated) {text}");
            }
            out.push_str(py_strip(&text));
        }
        out
    };
    let str_at = |op: &Value, i: usize| op[i].as_str().unwrap_or("").to_owned();
    let num_at = |op: &Value, i: usize| op[i].as_u64().unwrap_or(0) as usize;
    let rows = |v: &Value| -> Vec<Row> {
        v.as_array()
            .into_iter()
            .flatten()
            .map(|r| Row {
                name: resolve(r["name"].as_str().unwrap_or("")),
                text: resolve(r["text"].as_str().unwrap_or("")),
                mods: r["mods"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|m| m.as_str().map(str::to_owned))
                    .collect(),
            })
            .collect()
    };
    for op in e["ops"].as_array()? {
        match op[0].as_str()? {
            "write" => f.write(&resolve(&str_at(op, 1))),
            "usage" => {
                let p = prog.map_or_else(|| str_at(op, 1), str::to_owned);
                f.write_usage(&p, &str_at(op, 2), op[3].as_str());
            }
            "heading" => f.write_heading(&str_at(op, 1)),
            "paragraph" => f.write_paragraph(),
            "text" => f.write_text(&str_at(op, 1)),
            "dl" => {
                let rs: Vec<(String, String)> = op[1]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|r| {
                        (
                            resolve(r[0].as_str().unwrap_or("")),
                            resolve(r[1].as_str().unwrap_or("")),
                        )
                    })
                    .collect();
                f.write_dl(&rs, num_at(op, 2), num_at(op, 3));
            }
            "rd" => f.write_rd(&rows(&op[1]), num_at(op, 2), num_at(op, 3)),
            "text_rows" => f.write_text_rows(&rows(&op[1])),
            "indent" => f.indent(),
            "dedent" => f.dedent(),
            "section" => f.section(&str_at(op, 1)),
            "end" => f.end_section(),
            "isection" => f.indented_section(&str_at(op, 1), num_at(op, 2)),
            "iend" => f.end_indented_section(num_at(op, 1)),
            other => unreachable!("help op {other} is not ported"),
        }
    }
    Some(f.getvalue())
}

/// Prints upstream's page for `path` (click's help callback). Every command in the table has
/// a recorded page (`tests::every_command_has_a_recorded_page`); re-run `tools/dump_help.sh`
/// after adding one.
pub fn print(path: &[&str], prog: Option<&str>) {
    let text = render(path, width(), prog)
        .unwrap_or_else(|| panic!("no recorded help page for `sam {}`", path.join(" ")));
    echo(&text);
}

#[cfg(test)]
mod tests;
