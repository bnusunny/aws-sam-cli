//! `samcli/commands/_utils/table_print.py` (the change-set, event and output tables)
//! and the part of Python's `textwrap.TextWrapper` it relies on.

use sam_common::console::Console;

pub const MIN_OFFSET: usize = 20;
const MIN_WIDTH: usize = 100;
const MIN_MARGIN: usize = 2;

/// The column layout `pprint_column_names` computes once from the terminal width.
#[derive(Debug, Clone)]
pub struct Layout {
    pub format_args: Vec<usize>,
    pub width_per_column: usize,
    pub margin: usize,
    pub usable_width: usize,
}

impl Layout {
    pub fn new(terminal_width: usize, total_args: usize) -> Self {
        let mut width = terminal_width.max(MIN_WIDTH);
        width -= width % total_args;
        let usable_width = width - 1 - MIN_MARGIN;
        let width_per_column = usable_width / total_args;
        let mut format_args = vec![width_per_column; total_args - 1];
        format_args.push(width_per_column - 1);
        Layout {
            format_args,
            width_per_column,
            margin: MIN_MARGIN,
            usable_width,
        }
    }

    /// `format_string.format(*format_args, **columns)` for `{a:<N} {b:<N} ...`.
    pub fn format_row(&self, columns: &[&str]) -> String {
        columns
            .iter()
            .zip(&self.format_args)
            .map(|(c, w)| pad(c, *w))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Header block: optional title, rule, column names, rule.
    pub fn header(&self, console: &Console, title: Option<&str>, names: &[&str]) {
        if let Some(t) = title {
            console.echo(t);
        }
        console.echo(&"-".repeat(self.usable_width));
        console.echo(&self.format_row(names));
        console.echo(&"-".repeat(self.usable_width));
    }

    pub fn footer(&self, console: &Console) {
        console.echo(&format!("{}\n", "-".repeat(self.usable_width)));
    }

    /// `pprint_columns`: wrap each column to `width - margin` and print side by side.
    pub fn columns(&self, console: &Console, columns: &[&str], opts: WrapOptions) {
        let wrapped: Vec<Vec<String>> = columns
            .iter()
            .map(|c| wrap(c, self.width_per_column - self.margin, opts))
            .collect();
        let rows = wrapped.iter().map(Vec::len).max().unwrap_or(0);
        for i in 0..rows {
            let cells: Vec<&str> = wrapped
                .iter()
                .map(|w| w.get(i).map(String::as_str).unwrap_or(""))
                .collect();
            console.echo(&self.format_row(&cells));
        }
    }
}

/// `"{:<N}".format(s)`: left-align, pad with spaces, never truncate.
pub fn pad(s: &str, width: usize) -> String {
    let n = s.chars().count();
    if n >= width {
        s.to_string()
    } else {
        format!("{s}{}", " ".repeat(width - n))
    }
}

/// The `TextWrapper` switches the tables use.
#[derive(Debug, Clone, Copy)]
pub struct WrapOptions {
    pub replace_whitespace: bool,
    pub break_long_words: bool,
    pub drop_whitespace: bool,
}

impl Default for WrapOptions {
    fn default() -> Self {
        WrapOptions {
            replace_whitespace: true,
            break_long_words: true,
            drop_whitespace: true,
        }
    }
}

fn is_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0b' | '\x0c' | '\r' | ' ')
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_letter(c: char) -> bool {
    is_word(c) && !c.is_numeric()
}

fn is_word_punct(c: char) -> bool {
    is_word(c) || "!\"'&.,?".contains(c)
}

/// `TextWrapper.wordsep_re.split` (break_on_hyphens): whitespace runs, em-dashes between
/// words, and words split after hyphens that join two letters.
fn split_chunks(text: &[char]) -> Vec<String> {
    let n = text.len();
    let at = |i: isize| -> Option<char> {
        if i < 0 {
            None
        } else {
            text.get(i as usize).copied()
        }
    };
    let dashes_then_word = |i: usize| -> bool {
        let mut j = i;
        while j < n && text[j] == '-' {
            j += 1;
        }
        j - i >= 2 && j < n && is_word(text[j])
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        let start = i;
        if is_ws(text[i]) {
            while i < n && is_ws(text[i]) {
                i += 1;
            }
        } else if i > 0 && is_word_punct(text[i - 1]) && dashes_then_word(i) {
            while i < n && text[i] == '-' {
                i += 1;
            }
        } else {
            // nws+? then (hyphen | end-of-word | em-dash ahead)
            i += 1;
            loop {
                if i >= n || is_ws(text[i]) {
                    break;
                }
                let k = i as isize;
                // hyphenated word: the '-' at i belongs to this chunk
                if text[i] == '-' {
                    let behind = (at(k - 2).is_some_and(is_letter)
                        && at(k - 1).is_some_and(is_letter))
                        || (at(k - 3).is_some_and(is_letter)
                            && at(k - 2) == Some('-')
                            && at(k - 1).is_some_and(is_letter));
                    let ahead = at(k + 1).is_some_and(is_letter)
                        && (at(k + 2).is_some_and(is_letter)
                            || (at(k + 2) == Some('-') && at(k + 3).is_some_and(is_letter)));
                    if behind && ahead {
                        i += 1;
                        break;
                    }
                }
                if at(k - 1).is_some_and(is_word_punct) && dashes_then_word(i) {
                    break;
                }
                i += 1;
            }
        }
        out.push(text[start..i].iter().collect());
    }
    out
}

/// `textwrap.wrap(text, width, **opts)`.
pub fn wrap(text: &str, width: usize, opts: WrapOptions) -> Vec<String> {
    // _munge_whitespace: expandtabs(8), then whitespace -> ' '
    let mut munged = String::new();
    let mut col = 0;
    for c in text.chars() {
        if c == '\t' {
            let n = 8 - col % 8;
            munged.push_str(&" ".repeat(n));
            col += n;
        } else {
            munged.push(c);
            col = if c == '\n' || c == '\r' { 0 } else { col + 1 };
        }
    }
    if opts.replace_whitespace {
        munged = munged
            .chars()
            .map(|c| {
                if matches!(c, '\t' | '\n' | '\x0b' | '\x0c' | '\r') {
                    ' '
                } else {
                    c
                }
            })
            .collect();
    }
    let chars: Vec<char> = munged.chars().collect();
    let mut chunks = split_chunks(&chars);
    chunks.reverse();
    let len = |s: &String| s.chars().count();
    let blank = |s: &String| s.chars().all(char::is_whitespace);
    let mut lines: Vec<String> = Vec::new();
    while !chunks.is_empty() {
        let mut cur: Vec<String> = Vec::new();
        let mut cur_len = 0;
        if opts.drop_whitespace && chunks.last().is_some_and(blank) && !lines.is_empty() {
            chunks.pop();
        }
        while let Some(c) = chunks.last() {
            let l = len(c);
            if cur_len + l <= width {
                cur_len += l;
                cur.push(chunks.pop().expect("non-empty"));
            } else {
                break;
            }
        }
        if chunks.last().is_some_and(|c| len(c) > width) {
            let space_left = if width < 1 { 1 } else { width - cur_len };
            if opts.break_long_words {
                let chunk: Vec<char> = chunks.last().expect("checked").chars().collect();
                let mut end = space_left;
                if chunk.len() > space_left {
                    if let Some(h) = chunk[..space_left].iter().rposition(|c| *c == '-') {
                        if h > 0 && chunk[..h].iter().any(|c| *c != '-') {
                            end = h + 1;
                        }
                    }
                }
                cur.push(chunk[..end].iter().collect());
                *chunks.last_mut().expect("checked") = chunk[end..].iter().collect();
            } else if cur.is_empty() {
                cur.push(chunks.pop().expect("checked"));
            }
        }
        if opts.drop_whitespace && cur.last().is_some_and(blank) {
            cur.pop();
        }
        if !cur.is_empty() {
            lines.push(cur.concat());
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_for_four_columns_on_a_dumb_terminal() {
        let l = Layout::new(80, 4);
        assert_eq!(l.format_args, [24, 24, 24, 23]);
        assert_eq!(l.usable_width, 97);
        let o = Layout::new(80, 1);
        assert_eq!(o.format_args, [96]);
    }

    #[test]
    fn textwrap_matches_python() {
        let d = WrapOptions::default();
        assert_eq!(
            wrap("UPDATE_COMPLETE_CLEANUP_IN_PROGRESS", 22, d),
            ["UPDATE_COMPLETE_CLEANU", "P_IN_PROGRESS"]
        );
        assert_eq!(
            wrap("Resource creation Initiated", 22, d),
            ["Resource creation", "Initiated"]
        );
        assert_eq!(wrap("", 22, d), Vec::<String>::new());
        assert_eq!(
            wrap("sam-app-hello-world-function", 22, d),
            ["sam-app-hello-world-", "function"]
        );
        assert_eq!(wrap("a--b", 3, d), ["a--", "b"]);
        // Reference values from CPython 3.12 textwrap.wrap(text, width=22).
        assert_eq!(
            wrap(
                "Resource handler returned message: \"Invalid request provided: AWS::Lambda::Function\"",
                22,
                d
            ),
            ["Resource handler", "returned message:", "\"Invalid request", "provided:", "AWS::Lambda::Function\""]
        );
        assert_eq!(
            wrap(
                "arn:aws:cloudformation:us-east-1:123456789012:stack/sam-app/abc",
                22,
                d
            ),
            [
                "arn:aws:cloudformation",
                ":us-east-",
                "1:123456789012:stack/s",
                "am-app/abc"
            ]
        );
    }
}
