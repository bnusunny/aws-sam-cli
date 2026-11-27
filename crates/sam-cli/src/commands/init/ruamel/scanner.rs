//! `ruamel.yaml.reader.Reader` + `scanner.RoundTripScanner` (YAML 1.2), and, with
//! [`Scanner::pyyaml`], PyYAML 6's `Scanner` (YAML 1.1 rules, comments dropped) for the
//! modifiers' sanity check.

use std::collections::{BTreeMap, VecDeque};

use super::comments::{clist, ct, get, set, toklist, CList, Ct, Slot};
use super::Error;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mark {
    pub index: usize,
    pub line: usize,
    pub column: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum K {
    StreamStart,
    StreamEnd,
    Directive,
    DocumentStart,
    DocumentEnd,
    BlockSequenceStart,
    BlockMappingStart,
    BlockEnd,
    FlowSequenceStart,
    FlowMappingStart,
    FlowSequenceEnd,
    FlowMappingEnd,
    Key,
    Value,
    BlockEntry,
    FlowEntry,
    Alias,
    Anchor,
    Tag,
    Scalar,
    Comment,
}

impl K {
    pub fn id(self) -> &'static str {
        match self {
            K::StreamStart => "<stream start>",
            K::StreamEnd => "<stream end>",
            K::Directive => "<directive>",
            K::DocumentStart => "<document start>",
            K::DocumentEnd => "<document end>",
            K::BlockSequenceStart => "<block sequence start>",
            K::BlockMappingStart => "<block mapping start>",
            K::BlockEnd => "<block end>",
            K::FlowSequenceStart => "[",
            K::FlowMappingStart => "{",
            K::FlowSequenceEnd => "]",
            K::FlowMappingEnd => "}",
            K::Key => "?",
            K::Value => ":",
            K::BlockEntry => "-",
            K::FlowEntry => ",",
            K::Alias => "<alias>",
            K::Anchor => "<anchor>",
            K::Tag => "<tag>",
            K::Scalar => "<scalar>",
            K::Comment => "<comment>",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Token {
    pub k: K,
    pub start: Mark,
    pub end: Mark,
    /// `_comment` (old style: `[post, pre]`, or the five-slot empty-value variant).
    pub comment: Option<CList>,
    /// Scalar value, alias/anchor name, tag suffix.
    pub value: String,
    /// Tag handle.
    pub handle: Option<String>,
    pub plain: bool,
    pub style: Option<char>,
    pub ct: Option<Ct>,
    /// Directive value: `%YAML` (major, minor) or `%TAG` (handle, prefix).
    pub directive: Option<(String, String)>,
}

impl Token {
    fn new(k: K, start: Mark, end: Mark) -> Token {
        Token {
            k,
            start,
            end,
            comment: None,
            value: String::new(),
            handle: None,
            plain: false,
            style: None,
            ct: None,
            directive: None,
        }
    }

    /// `add_post_comment`.
    fn add_post_comment(&mut self, c: Ct) -> Result<(), Error> {
        match &self.comment {
            None => self.comment = Some(clist(vec![Slot::Tok(c), Slot::None])),
            Some(l) => {
                let n = l.borrow().len();
                if n != 2 && n != 5 {
                    return Err(Error::Python("AssertionError: ".into()));
                }
                set(l, 0, Slot::Tok(c));
            }
        }
        Ok(())
    }

    /// `add_pre_comments`.
    fn add_pre_comments(&mut self, cs: Vec<Ct>) -> Result<(), Error> {
        match &self.comment {
            None => self.comment = Some(clist(vec![Slot::None, Slot::Toks(toklist(cs))])),
            Some(l) => {
                if l.borrow().len() != 2 || !get(l, 1).is_none() {
                    return Err(Error::Python("AssertionError: ".into()));
                }
                set(l, 1, Slot::Toks(toklist(cs)));
            }
        }
        Ok(())
    }

    /// `split_old_comment`.
    pub fn split_old_comment(&mut self) -> Option<CList> {
        let c = self.comment.clone()?;
        let c0 = get(&c, 0);
        if c0.is_none() {
            return None;
        }
        let ret = clist(vec![c0, Slot::None]);
        if get(&c, 1).is_none() {
            self.comment = None;
        }
        Some(ret)
    }
}

/// `Token.move_old_comment(target, empty)`.
pub fn move_old_comment(src: &mut Token, target: &mut Token, empty: bool) -> Result<(), Error> {
    let Some(c) = src.comment.clone() else {
        return Ok(());
    };
    if matches!(target.k, K::StreamEnd | K::DocumentStart) {
        return Ok(());
    }
    src.comment = None;
    let tc = match &target.comment {
        Some(tc) if !tc.borrow().is_empty() => tc.clone(),
        _ => {
            let c = if empty {
                let (c0, c1) = (get(&c, 0), get(&c, 1));
                clist(vec![c0.clone(), c1, Slot::None, Slot::None, c0])
            } else {
                c
            };
            target.comment = Some(c);
            return Ok(());
        }
    };
    let (c0, c1, t0, t1) = (get(&c, 0), get(&c, 1), get(&tc, 0), get(&tc, 1));
    if (c0.truthy() && t0.truthy()) || (c1.truthy() && t1.truthy()) {
        match (&c1, &t1) {
            (Slot::Toks(a), Slot::Toks(b)) => {
                let add: Vec<Ct> = b.borrow().clone();
                a.borrow_mut().extend(add);
            }
            _ => return Err(Error::NotImplemented("overlap in comment".into())),
        }
    }
    if c0.truthy() {
        set(&tc, 0, c0);
    }
    let c1 = get(&c, 1);
    if c1.truthy() {
        set(&tc, 1, c1);
    }
    Ok(())
}

struct SimpleKey {
    token_number: usize,
    required: bool,
    index: usize,
    line: usize,
    column: usize,
    mark: Mark,
}

const THE_END: &str = "\n\0\r\u{85}\u{2028}\u{2029}";
const THE_END_SPACE_TAB: &str = " \n\0\t\r\u{85}\u{2028}\u{2029}";

/// `check_anchorname_char` (ruamel.yaml.compat): not a flow indicator, and a
/// `check_namespace_char`.
fn check_anchorname_char(ch: char) -> bool {
    if is_in(ch, ",[]{}") {
        return false;
    }
    let c = ch as u32;
    (0x21..=0x7E).contains(&c)
        || (0xA0..=0xD7FF).contains(&c)
        || ((0xE000..=0xFFFD).contains(&c) && c != 0xFEFF)
        || (0x10000..=0x10FFFF).contains(&c)
}

fn is_in(ch: char, set: &str) -> bool {
    set.contains(ch)
}

pub struct Scanner {
    buf: Vec<char>,
    ptr: usize,
    line: usize,
    column: usize,
    /// PyYAML mode: YAML 1.1 rules, comments dropped.
    pyyaml: bool,
    done: bool,
    flow_context: Vec<char>,
    tokens: VecDeque<Token>,
    tokens_taken: usize,
    indent: i64,
    indents: Vec<i64>,
    allow_simple_key: bool,
    possible_simple_keys: BTreeMap<usize, SimpleKey>,
    /// `yaml_version`, set by a `%YAML` directive.
    pub yaml_version: Option<(u32, u32)>,
}

impl Scanner {
    pub fn new(text: &str, pyyaml: bool) -> Result<Scanner, Error> {
        for (i, ch) in text.chars().enumerate() {
            let ok = matches!(ch, '\t' | '\n' | '\r' | '\x20'..='\x7e' | '\u{85}' | '\u{a0}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}');
            if !ok {
                return Err(Error::Reader(format!(
                    "unacceptable character #x{:04x}: special characters are not allowed (position {i})",
                    ch as u32
                )));
            }
        }
        let mut buf: Vec<char> = text.chars().collect();
        buf.push('\0');
        let mut s = Scanner {
            buf,
            ptr: 0,
            line: 0,
            column: 0,
            pyyaml,
            done: false,
            flow_context: Vec::new(),
            tokens: VecDeque::new(),
            tokens_taken: 0,
            indent: -1,
            indents: Vec::new(),
            allow_simple_key: true,
            possible_simple_keys: BTreeMap::new(),
            yaml_version: None,
        };
        let m = s.mark();
        s.tokens.push_back(Token::new(K::StreamStart, m, m));
        Ok(s)
    }

    // -- reader ---------------------------------------------------------------------------

    fn peek(&self, i: usize) -> char {
        // Python raises IndexError past the NUL; the scanner never reads that far.
        self.buf.get(self.ptr + i).copied().unwrap_or('\0')
    }
    fn ch(&self) -> char {
        self.peek(0)
    }
    fn prefix(&self, n: usize) -> String {
        let end = (self.ptr + n).min(self.buf.len());
        self.buf[self.ptr..end].iter().collect()
    }
    fn forward(&mut self, n: usize) {
        for _ in 0..n {
            let ch = self.buf[self.ptr];
            self.ptr += 1;
            let nl = if self.pyyaml {
                is_in(ch, "\n\u{85}\u{2028}\u{2029}")
            } else {
                ch == '\n'
            };
            if nl || (ch == '\r' && self.buf.get(self.ptr) != Some(&'\n')) {
                self.line += 1;
                self.column = 0;
            } else if ch != '\u{feff}' {
                self.column += 1;
            }
        }
    }
    fn mark(&self) -> Mark {
        Mark {
            index: self.ptr,
            line: self.line,
            column: self.column,
        }
    }
    fn flow_level(&self) -> usize {
        self.flow_context.len()
    }

    fn err(&self, context: &str, problem: impl Into<String>) -> Error {
        // ruamel's `MarkedYAMLError.__str__` for a problem without a context: the problem,
        // then its mark (`StreamMark`: no snippet). The stream name is filled in later
        // (`Error::with_name`).
        if context.is_empty() {
            return Error::Scanner(format!(
                "{}\n  in \"{}\", line {}, column {}",
                problem.into(),
                super::NAME_SLOT,
                self.line + 1,
                self.column + 1
            ));
        }
        Error::Scanner(format!(
            "{context}: {} (line {}, column {})",
            problem.into(),
            self.line + 1,
            self.column + 1
        ))
    }

    // -- public ---------------------------------------------------------------------------

    pub fn check_token(&mut self, choices: &[K]) -> Result<bool, Error> {
        while self.need_more_tokens()? {
            self.fetch_more_tokens()?;
        }
        if !self.pyyaml {
            self.gather_comments()?;
        }
        Ok(match self.tokens.front() {
            Some(t) => choices.is_empty() || choices.contains(&t.k),
            None => false,
        })
    }

    pub fn peek_token(&mut self) -> Result<&mut Token, Error> {
        while self.need_more_tokens()? {
            self.fetch_more_tokens()?;
        }
        if !self.pyyaml {
            self.gather_comments()?;
        }
        self.tokens
            .front_mut()
            .ok_or_else(|| Error::Scanner("unexpected end of token stream".into()))
    }

    pub fn get_token(&mut self) -> Result<Token, Error> {
        while self.need_more_tokens()? {
            self.fetch_more_tokens()?;
        }
        if self.pyyaml {
            self.tokens_taken += 1;
            return self
                .tokens
                .pop_front()
                .ok_or_else(|| Error::Scanner("unexpected end of token stream".into()));
        }
        self.gather_comments()?;
        if self.tokens.is_empty() {
            return Err(Error::Scanner("unexpected end of token stream".into()));
        }
        let post_ok = |k: K| {
            matches!(
                k,
                K::Scalar | K::Value | K::FlowSequenceEnd | K::FlowMappingEnd
            )
        };
        if self.tokens.len() > 1
            && post_ok(self.tokens[0].k)
            && self.tokens[1].k == K::Comment
            && self.tokens[0].end.line == self.tokens[1].start.line
        {
            self.tokens_taken += 1;
            let c = self.tokens.remove(1).and_then(|t| t.ct).expect("comment");
            self.fetch_more_tokens()?;
            while self.tokens.len() > 1 && self.tokens[1].k == K::Comment {
                self.tokens_taken += 1;
                let c1 = self.tokens.remove(1).expect("comment");
                let add = format!(
                    "{}{}",
                    " ".repeat(c1.start.column),
                    c1.ct.as_ref().expect("comment").borrow().value
                );
                c.borrow_mut().value.push_str(&add);
                self.fetch_more_tokens()?;
            }
            self.tokens[0].add_post_comment(c)?;
        } else if self.tokens.len() > 1
            && self.tokens[0].k == K::Scalar
            && self.tokens[1].k == K::Comment
            && self.tokens[0].end.line != self.tokens[1].start.line
        {
            self.tokens_taken += 1;
            let t1 = self.tokens.remove(1).expect("comment");
            let c = t1.ct.expect("comment");
            {
                let mut cb = c.borrow_mut();
                let nl = t1.start.line.saturating_sub(self.tokens[0].end.line);
                cb.value = format!(
                    "{}{}{}",
                    "\n".repeat(nl),
                    " ".repeat(t1.start.column),
                    cb.value
                );
            }
            self.tokens[0].add_post_comment(c.clone())?;
            self.fetch_more_tokens()?;
            while self.tokens.len() > 1 && self.tokens[1].k == K::Comment {
                self.tokens_taken += 1;
                let c1 = self.tokens.remove(1).expect("comment");
                let add = format!(
                    "{}{}",
                    " ".repeat(c1.start.column),
                    c1.ct.as_ref().expect("comment").borrow().value
                );
                c.borrow_mut().value.push_str(&add);
                self.fetch_more_tokens()?;
            }
        }
        self.tokens_taken += 1;
        Ok(self.tokens.pop_front().expect("token"))
    }

    /// `RoundTripScanner._gather_comments`.
    fn gather_comments(&mut self) -> Result<(), Error> {
        let mut comments: Vec<Ct> = Vec::new();
        if self.tokens.is_empty() {
            return Ok(());
        }
        if self.tokens[0].k == K::Comment {
            let t = self.tokens.pop_front().expect("token");
            self.tokens_taken += 1;
            comments.push(t.ct.expect("comment"));
        }
        while self.need_more_tokens()? {
            self.fetch_more_tokens()?;
            if self.tokens.is_empty() {
                return Ok(());
            }
            if self.tokens[0].k == K::Comment {
                self.tokens_taken += 1;
                let t = self.tokens.pop_front().expect("token");
                comments.push(t.ct.expect("comment"));
            }
        }
        if !comments.is_empty() {
            self.tokens[0].add_pre_comments(comments)?;
        }
        if !self.done && self.tokens.len() < 2 {
            self.fetch_more_tokens()?;
        }
        Ok(())
    }

    fn need_more_tokens(&mut self) -> Result<bool, Error> {
        if self.done {
            return Ok(false);
        }
        if self.tokens.is_empty() {
            return Ok(true);
        }
        self.stale_possible_simple_keys()?;
        Ok(self.next_possible_simple_key() == Some(self.tokens_taken))
    }

    fn fetch_more_tokens(&mut self) -> Result<(), Error> {
        if let Some((value, start, end)) = self.scan_to_next_token()? {
            // fetch_comment
            let value = value.trim_end_matches(' ').to_owned();
            let c = ct(value, start.line, start.column as i64);
            let mut t = Token::new(K::Comment, start, end);
            t.ct = Some(c);
            self.tokens.push_back(t);
            return Ok(());
        }
        self.stale_possible_simple_keys()?;
        self.unwind_indent(self.column as i64);
        let ch = self.ch();
        if ch == '\0' {
            return self.fetch_stream_end();
        }
        if ch == '%' && self.column == 0 {
            return self.fetch_directive();
        }
        if ch == '-' && self.check_document_start() {
            return self.fetch_document_indicator(K::DocumentStart);
        }
        if ch == '.' && self.check_document_end() {
            return self.fetch_document_indicator(K::DocumentEnd);
        }
        match ch {
            '[' => return self.fetch_flow_collection_start(K::FlowSequenceStart, '['),
            '{' => return self.fetch_flow_collection_start(K::FlowMappingStart, '{'),
            ']' => return self.fetch_flow_collection_end(K::FlowSequenceEnd),
            '}' => return self.fetch_flow_collection_end(K::FlowMappingEnd),
            ',' => return self.fetch_flow_entry(),
            _ => {}
        }
        if ch == '-' && is_in(self.peek(1), THE_END_SPACE_TAB) {
            return self.fetch_block_entry();
        }
        if ch == '?' && self.check_key() {
            return self.fetch_key();
        }
        if ch == ':' && self.check_value() {
            return self.fetch_value();
        }
        if ch == '*' || ch == '&' {
            // fetch_alias / fetch_anchor
            self.save_possible_simple_key()?;
            self.allow_simple_key = false;
            let t = self.scan_anchor(if ch == '*' { K::Alias } else { K::Anchor })?;
            self.tokens.push_back(t);
            return Ok(());
        }
        if ch == '!' {
            return self.fetch_tag();
        }
        if ch == '|' && self.flow_level() == 0 {
            return self.fetch_block_scalar('|');
        }
        if ch == '>' && self.flow_level() == 0 {
            return self.fetch_block_scalar('>');
        }
        if ch == '\'' || ch == '"' {
            return self.fetch_flow_scalar(ch);
        }
        if self.check_plain() {
            return self.fetch_plain();
        }
        Err(self.err(
            "while scanning for the next token",
            format!("found character {ch:?} that cannot start any token"),
        ))
    }

    // -- simple keys ----------------------------------------------------------------------

    fn next_possible_simple_key(&self) -> Option<usize> {
        self.possible_simple_keys
            .values()
            .map(|k| k.token_number)
            .min()
    }

    fn stale_possible_simple_keys(&mut self) -> Result<(), Error> {
        let (line, ptr) = (self.line, self.ptr);
        let stale = |k: &SimpleKey| k.line != line || ptr - k.index > 1024;
        // the first stale required key raises (the stale keys before it are dropped, but
        // the error ends the scan anyway); otherwise every stale key goes
        if let Some(k) = self
            .possible_simple_keys
            .values()
            .find(|k| stale(k) && k.required)
        {
            return Err(Error::Scanner(format!(
                "while scanning a simple key (line {}): could not find expected ':'",
                k.mark.line + 1
            )));
        }
        self.possible_simple_keys.retain(|_, k| !stale(k));
        Ok(())
    }

    fn save_possible_simple_key(&mut self) -> Result<(), Error> {
        let required = self.flow_level() == 0 && self.indent == self.column as i64;
        if self.allow_simple_key {
            self.remove_possible_simple_key()?;
            let token_number = self.tokens_taken + self.tokens.len();
            let key = SimpleKey {
                token_number,
                required,
                index: self.ptr,
                line: self.line,
                column: self.column,
                mark: self.mark(),
            };
            self.possible_simple_keys.insert(self.flow_level(), key);
        }
        Ok(())
    }

    fn remove_possible_simple_key(&mut self) -> Result<(), Error> {
        if let Some(key) = self.possible_simple_keys.get(&self.flow_level()) {
            if key.required {
                return Err(Error::Scanner(format!(
                    "while scanning a simple key (line {}): could not find expected ':'",
                    key.mark.line + 1
                )));
            }
            self.possible_simple_keys.remove(&self.flow_level());
        }
        Ok(())
    }

    fn unwind_indent(&mut self, column: i64) {
        if self.flow_level() > 0 {
            return;
        }
        while self.indent > column {
            let m = self.mark();
            self.indent = self.indents.pop().expect("indent");
            self.tokens.push_back(Token::new(K::BlockEnd, m, m));
        }
    }

    fn add_indent(&mut self, column: i64) -> bool {
        if self.indent < column {
            self.indents.push(self.indent);
            self.indent = column;
            return true;
        }
        false
    }

    // -- fetchers -------------------------------------------------------------------------

    fn simple(&mut self, k: K) {
        let s = self.mark();
        self.forward(1);
        let e = self.mark();
        self.tokens.push_back(Token::new(k, s, e));
    }

    fn fetch_stream_end(&mut self) -> Result<(), Error> {
        self.unwind_indent(-1);
        self.remove_possible_simple_key()?;
        self.allow_simple_key = false;
        self.possible_simple_keys.clear();
        let m = self.mark();
        self.tokens.push_back(Token::new(K::StreamEnd, m, m));
        self.done = true;
        Ok(())
    }

    fn fetch_directive(&mut self) -> Result<(), Error> {
        self.unwind_indent(-1);
        self.remove_possible_simple_key()?;
        self.allow_simple_key = false;
        let t = self.scan_directive()?;
        self.tokens.push_back(t);
        Ok(())
    }

    /// `scanner_processing_version` while loading: the `%YAML` version, else 1.2 (the
    /// PyYAML scanner of the sanity check is YAML 1.1).
    pub fn processing_version(&self) -> (u32, u32) {
        if self.pyyaml {
            return (1, 1);
        }
        self.yaml_version.unwrap_or((1, 2))
    }

    fn scan_directive(&mut self) -> Result<Token, Error> {
        let start = self.mark();
        self.forward(1);
        let name = self.scan_directive_name()?;
        let mut value = None;
        let end;
        if name == "YAML" {
            value = Some(self.scan_yaml_directive_value()?);
            end = self.mark();
        } else if name == "TAG" {
            value = Some(self.scan_tag_directive_value()?);
            end = self.mark();
        } else {
            end = self.mark();
            while !is_in(self.ch(), THE_END) {
                self.forward(1);
            }
        }
        // scan_directive_ignored_line
        while self.ch() == ' ' {
            self.forward(1);
        }
        if self.ch() == '#' {
            while !is_in(self.ch(), THE_END) {
                self.forward(1);
            }
        }
        let ch = self.ch();
        if !is_in(ch, THE_END) {
            return Err(self.err(
                "while scanning a directive",
                format!("expected a comment or a line break, but found {ch:?}"),
            ));
        }
        self.scan_line_break(false);
        let mut t = Token::new(K::Directive, start, end);
        t.value = name;
        t.directive = value;
        Ok(t)
    }

    fn scan_directive_name(&mut self) -> Result<String, Error> {
        let mut length = 0;
        let mut ch = self.peek(length);
        while ch.is_ascii_alphanumeric() || is_in(ch, "-_:.") {
            length += 1;
            ch = self.peek(length);
        }
        if length == 0 {
            return Err(self.err(
                "while scanning a directive",
                format!("expected alphabetic or numeric character, but found {ch:?}"),
            ));
        }
        let value = self.prefix(length);
        self.forward(length);
        let ch = self.ch();
        if !is_in(ch, "\0 \r\n\u{85}\u{2028}\u{2029}") {
            return Err(self.err(
                "while scanning a directive",
                format!("expected alphabetic or numeric character, but found {ch:?}"),
            ));
        }
        Ok(value)
    }

    fn scan_yaml_directive_value(&mut self) -> Result<(String, String), Error> {
        while self.ch() == ' ' {
            self.forward(1);
        }
        let major = self.scan_yaml_directive_number()?;
        if self.ch() != '.' {
            return Err(self.err(
                "while scanning a directive",
                format!("expected a digit or '.', but found {:?}", self.ch()),
            ));
        }
        self.forward(1);
        let minor = self.scan_yaml_directive_number()?;
        if !is_in(self.ch(), "\0 \r\n\u{85}\u{2028}\u{2029}") {
            return Err(self.err(
                "while scanning a directive",
                format!("expected a digit or '.', but found {:?}", self.ch()),
            ));
        }
        // shortcut: a version number past u32 saturates (Python ints do not); no
        // template has one.
        let n = |s: &str| s.parse::<u32>().unwrap_or(u32::MAX);
        let (major, minor) = (n(&major), n(&minor));
        self.yaml_version = Some((major, minor));
        // `int(...)`: the token value (and what the dump writes back) has no leading zeros
        Ok((major.to_string(), minor.to_string()))
    }

    fn scan_yaml_directive_number(&mut self) -> Result<String, Error> {
        let ch = self.ch();
        if !ch.is_ascii_digit() {
            return Err(self.err(
                "while scanning a directive",
                format!("expected a digit, but found {ch:?}"),
            ));
        }
        let mut length = 0;
        while self.peek(length).is_ascii_digit() {
            length += 1;
        }
        let v = self.prefix(length);
        self.forward(length);
        // int(...): leading zeros dropped
        let t = v.trim_start_matches('0');
        Ok(if t.is_empty() { "0".into() } else { t.into() })
    }

    fn scan_tag_directive_value(&mut self) -> Result<(String, String), Error> {
        while self.ch() == ' ' {
            self.forward(1);
        }
        let handle = self.scan_tag_handle("directive")?;
        if self.ch() != ' ' {
            return Err(self.err(
                "while scanning a directive",
                format!("expected ' ', but found {:?}", self.ch()),
            ));
        }
        while self.ch() == ' ' {
            self.forward(1);
        }
        let prefix = self.scan_tag_uri("directive")?;
        if !is_in(self.ch(), "\0 \r\n\u{85}\u{2028}\u{2029}") {
            return Err(self.err(
                "while scanning a directive",
                format!("expected ' ', but found {:?}", self.ch()),
            ));
        }
        Ok((handle, prefix))
    }

    fn scan_anchor(&mut self, k: K) -> Result<Token, Error> {
        let start = self.mark();
        let name = if k == K::Alias { "alias" } else { "anchor" };
        self.forward(1);
        let mut length = 0;
        let mut ch = self.peek(length);
        // PyYAML (sanity check): `[0-9A-Za-z_-]` only
        while if self.pyyaml {
            ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'
        } else {
            check_anchorname_char(ch)
        } {
            length += 1;
            ch = self.peek(length);
        }
        if length == 0 {
            return Err(self.err(
                &format!("while scanning an {name}"),
                format!("expected alphabetic or numeric character, but found {ch:?}"),
            ));
        }
        let value = self.prefix(length);
        self.forward(length);
        let ends = if self.pyyaml {
            "\0 \t\r\n\u{85}\u{2028}\u{2029}?:,]}%@`"
        } else {
            "\0 \t\r\n\u{85}\u{2028}\u{2029}?:,[]{}%@`"
        };
        if !is_in(ch, ends) {
            return Err(self.err(
                &format!("while scanning an {name}"),
                format!("expected alphabetic or numeric character, but found {ch:?}"),
            ));
        }
        let mut t = Token::new(k, start, self.mark());
        t.value = value;
        Ok(t)
    }

    fn scan_tag_handle(&mut self, name: &str) -> Result<String, Error> {
        let ch = self.ch();
        if ch != '!' {
            return Err(self.err(
                &format!("while scanning an {name}"),
                format!("expected '!', but found {ch:?}"),
            ));
        }
        let mut length = 1;
        let mut ch = self.peek(length);
        if ch != ' ' {
            while ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                length += 1;
                ch = self.peek(length);
            }
            if ch != '!' {
                self.forward(length);
                return Err(self.err(
                    &format!("while scanning an {name}"),
                    format!("expected '!' but found {ch:?}"),
                ));
            }
            length += 1;
        }
        let value = self.prefix(length);
        self.forward(length);
        Ok(value)
    }

    fn fetch_document_indicator(&mut self, k: K) -> Result<(), Error> {
        self.unwind_indent(-1);
        self.remove_possible_simple_key()?;
        self.allow_simple_key = false;
        let s = self.mark();
        self.forward(3);
        let e = self.mark();
        self.tokens.push_back(Token::new(k, s, e));
        Ok(())
    }

    fn fetch_flow_collection_start(&mut self, k: K, push: char) -> Result<(), Error> {
        self.save_possible_simple_key()?;
        self.flow_context.push(push);
        self.allow_simple_key = true;
        self.simple(k);
        Ok(())
    }

    fn fetch_flow_collection_end(&mut self, k: K) -> Result<(), Error> {
        self.remove_possible_simple_key()?;
        self.flow_context.pop();
        self.allow_simple_key = false;
        self.simple(k);
        Ok(())
    }

    fn fetch_flow_entry(&mut self) -> Result<(), Error> {
        self.allow_simple_key = true;
        self.remove_possible_simple_key()?;
        self.simple(K::FlowEntry);
        Ok(())
    }

    fn fetch_block_entry(&mut self) -> Result<(), Error> {
        if self.flow_level() == 0 {
            if !self.allow_simple_key {
                return Err(self.err("", "sequence entries are not allowed here"));
            }
            if self.add_indent(self.column as i64) {
                let m = self.mark();
                self.tokens
                    .push_back(Token::new(K::BlockSequenceStart, m, m));
            }
        }
        self.allow_simple_key = true;
        self.remove_possible_simple_key()?;
        self.simple(K::BlockEntry);
        Ok(())
    }

    fn check_key(&self) -> bool {
        self.flow_level() > 0 || is_in(self.peek(1), THE_END_SPACE_TAB)
    }

    fn fetch_key(&mut self) -> Result<(), Error> {
        if self.flow_level() == 0 {
            if !self.allow_simple_key {
                return Err(self.err("", "mapping keys are not allowed here"));
            }
            if self.add_indent(self.column as i64) {
                let m = self.mark();
                self.tokens
                    .push_back(Token::new(K::BlockMappingStart, m, m));
            }
        }
        self.allow_simple_key = self.flow_level() == 0;
        self.remove_possible_simple_key()?;
        self.simple(K::Key);
        Ok(())
    }

    fn check_value(&self) -> bool {
        if self.pyyaml {
            if self.flow_level() > 0 {
                return true;
            }
        } else if self.flow_level() > 0 {
            if self.flow_context.last() == Some(&'[') {
                if !is_in(self.peek(1), THE_END_SPACE_TAB) {
                    return false;
                }
            } else if self.tokens.back().is_some_and(|t| t.k == K::Value)
                && !is_in(self.peek(1), THE_END_SPACE_TAB)
            {
                return false;
            }
            return true;
        }
        is_in(self.peek(1), THE_END_SPACE_TAB)
    }

    fn fetch_value(&mut self) -> Result<(), Error> {
        let fl = self.flow_level();
        if let Some(key) = self.possible_simple_keys.remove(&fl) {
            let pos = key.token_number - self.tokens_taken;
            self.tokens
                .insert(pos, Token::new(K::Key, key.mark, key.mark));
            if fl == 0 && self.add_indent(key.column as i64) {
                self.tokens
                    .insert(pos, Token::new(K::BlockMappingStart, key.mark, key.mark));
            }
            self.allow_simple_key = false;
        } else {
            if fl == 0 && !self.allow_simple_key {
                return Err(self.err("", "mapping values are not allowed here"));
            }
            if fl == 0 && self.add_indent(self.column as i64) {
                let m = self.mark();
                self.tokens
                    .push_back(Token::new(K::BlockMappingStart, m, m));
            }
            self.allow_simple_key = fl == 0;
            self.remove_possible_simple_key()?;
        }
        self.simple(K::Value);
        Ok(())
    }

    fn fetch_tag(&mut self) -> Result<(), Error> {
        self.save_possible_simple_key()?;
        self.allow_simple_key = false;
        let t = self.scan_tag()?;
        self.tokens.push_back(t);
        Ok(())
    }

    fn fetch_block_scalar(&mut self, style: char) -> Result<(), Error> {
        self.allow_simple_key = true;
        self.remove_possible_simple_key()?;
        let t = self.scan_block_scalar(style)?;
        self.tokens.push_back(t);
        Ok(())
    }

    fn fetch_flow_scalar(&mut self, style: char) -> Result<(), Error> {
        self.save_possible_simple_key()?;
        self.allow_simple_key = false;
        let t = self.scan_flow_scalar(style)?;
        self.tokens.push_back(t);
        Ok(())
    }

    fn fetch_plain(&mut self) -> Result<(), Error> {
        self.save_possible_simple_key()?;
        self.allow_simple_key = false;
        let t = self.scan_plain()?;
        self.tokens.push_back(t);
        Ok(())
    }

    fn check_document_start(&self) -> bool {
        self.column == 0 && self.prefix(3) == "---" && is_in(self.peek(3), THE_END_SPACE_TAB)
    }

    fn check_document_end(&self) -> bool {
        self.column == 0 && self.prefix(3) == "..." && is_in(self.peek(3), THE_END_SPACE_TAB)
    }

    fn check_plain(&self) -> bool {
        let ch = self.ch();
        const IND: &str = "\0 \t\r\n\u{85}\u{2028}\u{2029}-?:,[]{}#&*!|>'\"%@`";
        let fl = self.flow_level() > 0;
        if self.pyyaml {
            return !is_in(ch, IND)
                || (!is_in(self.peek(1), THE_END_SPACE_TAB)
                    && (ch == '-' || (!fl && (ch == '?' || ch == ':'))));
        }
        if !is_in(ch, IND) {
            return true;
        }
        let ch1 = self.peek(1);
        if ch == '-' && !is_in(ch1, THE_END_SPACE_TAB) {
            return true;
        }
        if ch == ':' && fl && !is_in(ch1, " \t") {
            return true;
        }
        !is_in(ch1, THE_END_SPACE_TAB) && (ch == '-' || (!fl && (ch == '?' || ch == ':')))
    }

    // -- scanners -------------------------------------------------------------------------

    /// `RoundTripScanner.scan_to_next_token` (PyYAML's `Scanner.scan_to_next_token` in
    /// PyYAML mode). Returns a comment `(value, start, end)`.
    fn scan_to_next_token(&mut self) -> Result<Option<(String, Mark, Mark)>, Error> {
        if self.ptr == 0 && self.ch() == '\u{feff}' {
            self.forward(1);
        }
        if self.pyyaml {
            loop {
                while self.ch() == ' ' {
                    self.forward(1);
                }
                if self.ch() == '#' {
                    while !is_in(self.ch(), THE_END) {
                        self.forward(1);
                    }
                }
                if !self.scan_line_break(false).is_empty() {
                    if self.flow_level() == 0 {
                        self.allow_simple_key = true;
                    }
                } else {
                    return Ok(None);
                }
            }
        }
        let white: &str = if self.flow_level() > 0 { " \t" } else { " " };
        loop {
            while is_in(self.ch(), white) && self.ch() != '\0' {
                self.forward(1);
            }
            let mut ch = self.ch();
            if ch == '#' {
                let start = self.mark();
                let mut comment = String::from(ch);
                self.forward(1);
                while !is_in(ch, THE_END) {
                    ch = self.ch();
                    if ch == '\0' {
                        comment.push('\n');
                        break;
                    }
                    comment.push(ch);
                    self.forward(1);
                }
                let mut lb = self.scan_line_break(false);
                while !lb.is_empty() {
                    comment.push_str(&lb);
                    lb = self.scan_line_break(false);
                }
                let end = self.mark();
                if self.flow_level() == 0 {
                    self.allow_simple_key = true;
                }
                return Ok(Some((comment, start, end)));
            }
            if !self.scan_line_break(false).is_empty() {
                if self.flow_level() == 0 {
                    self.allow_simple_key = true;
                }
                if self.ch() == '\n' {
                    // empty toplevel lines (`scan_line_break(empty_line=True)` also eats
                    // spaces and tabs)
                    let start = self.mark();
                    let mut comment = String::new();
                    loop {
                        let s = self.scan_line_break(true);
                        if s.is_empty() {
                            break;
                        }
                        comment.push_str(&s);
                    }
                    if self.ch() == '#' {
                        comment = match comment.rfind('\n') {
                            Some(i) => format!("{}\n", &comment[..i]),
                            None => format!("{comment}\n"),
                        };
                    }
                    let end = self.mark();
                    return Ok(Some((comment, start, end)));
                }
            } else {
                return Ok(None);
            }
        }
    }

    fn scan_line_break(&mut self, empty_line: bool) -> String {
        let ch = self.ch();
        if is_in(ch, "\r\n\u{85}") && ch != '\0' {
            if self.prefix(2) == "\r\n" {
                self.forward(2);
            } else {
                self.forward(1);
            }
            return "\n".into();
        }
        if ch == '\u{2028}' || ch == '\u{2029}' {
            self.forward(1);
            return ch.into();
        }
        if empty_line && (ch == '\t' || ch == ' ') {
            self.forward(1);
            return ch.into();
        }
        String::new()
    }

    fn scan_tag(&mut self) -> Result<Token, Error> {
        let start = self.mark();
        let mut ch = self.peek(1);
        let mut short_handle = "!";
        if ch == '!' {
            short_handle = "!!";
            self.forward(1);
            ch = self.peek(1);
        }
        let (handle, suffix);
        if ch == '<' {
            handle = None;
            self.forward(2);
            suffix = self.scan_tag_uri("tag")?;
            if self.ch() != '>' {
                return Err(self.err(
                    "while parsing a tag",
                    format!("expected '>' but found {:?}", self.ch()),
                ));
            }
            self.forward(1);
        } else if is_in(ch, THE_END_SPACE_TAB) {
            handle = None;
            suffix = short_handle.to_owned();
            self.forward(1);
        } else {
            let mut length = 1;
            let mut use_handle = false;
            while !is_in(ch, "\0 \r\n\u{85}\u{2028}\u{2029}") {
                if ch == '!' {
                    use_handle = true;
                    break;
                }
                length += 1;
                ch = self.peek(length);
            }
            if use_handle {
                handle = Some(self.scan_tag_handle("tag")?);
            } else {
                handle = Some(short_handle.to_owned());
                self.forward(1);
            }
            suffix = self.scan_tag_uri("tag")?;
        }
        let ch = self.ch();
        if !is_in(ch, "\0 \r\n\u{85}\u{2028}\u{2029}") {
            return Err(self.err(
                "while scanning a tag",
                format!("expected ' ', but found {ch:?}"),
            ));
        }
        let mut t = Token::new(K::Tag, start, self.mark());
        t.handle = handle;
        t.value = suffix;
        Ok(t)
    }

    fn scan_tag_uri(&mut self, name: &str) -> Result<String, Error> {
        let mut chunks = String::new();
        let mut length = 0;
        let mut ch = self.peek(length);
        let hash = self.processing_version() > (1, 1);
        while ch.is_ascii_alphanumeric()
            || is_in(ch, "-;/?:@&=+$,_.!~*'()[]%")
            || (hash && ch == '#')
        {
            if ch == '%' {
                chunks.push_str(&self.prefix(length));
                self.forward(length);
                length = 0;
                chunks.push_str(&self.scan_uri_escapes(name)?);
            } else {
                length += 1;
            }
            ch = self.peek(length);
        }
        if length != 0 {
            chunks.push_str(&self.prefix(length));
            self.forward(length);
        }
        if chunks.is_empty() {
            return Err(self.err(
                &format!("while parsing an {name}"),
                format!("expected URI, but found {ch:?}"),
            ));
        }
        Ok(chunks)
    }

    /// `scan_uri_escapes`: the round-trip scanner keeps the escapes as written (it only
    /// checks they decode); PyYAML's decodes them.
    fn scan_uri_escapes(&mut self, name: &str) -> Result<String, Error> {
        let mut bytes = Vec::new();
        let mut chunk = String::new();
        while self.ch() == '%' {
            chunk.push('%');
            self.forward(1);
            for k in 0..2 {
                if !self.peek(k).is_ascii_hexdigit() {
                    return Err(self.err(
                        &format!("while scanning an {name}"),
                        format!(
                            "expected URI escape sequence of 2 hexdecimal numbers, but found {:?}",
                            self.peek(k)
                        ),
                    ));
                }
            }
            let hex = self.prefix(2);
            bytes.push(u8::from_str_radix(&hex, 16).expect("hex digits"));
            chunk.push_str(&hex);
            self.forward(2);
        }
        match String::from_utf8(bytes) {
            Ok(decoded) => Ok(if self.pyyaml { decoded } else { chunk }),
            Err(_) => Err(self.err(
                &format!("while scanning an {name}"),
                "'utf-8' codec can't decode bytes",
            )),
        }
    }

    fn scan_block_scalar(&mut self, style: char) -> Result<Token, Error> {
        let folded = style == '>';
        let rt = !self.pyyaml;
        let mut chunks = String::new();
        let start = self.mark();
        self.forward(1);
        let (chomping, increment) = self.scan_block_scalar_indicators()?;
        // block scalar comment e.g. `|+  # comment text`: kept as a plain str
        let block_scalar_comment = self.scan_block_scalar_ignored_line()?;
        let mut min_indent = self.indent + 1;
        let indent;
        let mut breaks;
        let mut end;
        if let Some(inc) = increment {
            if min_indent < 1 {
                min_indent = 1;
            }
            indent = min_indent + inc as i64 - 1;
            (breaks, end) = self.scan_block_scalar_breaks(indent);
        } else {
            if min_indent < 1 && self.pyyaml {
                min_indent = 1;
            }
            let (b, max_indent, e) = self.scan_block_scalar_indentation()?;
            breaks = b;
            end = e;
            indent = min_indent.max(max_indent as i64);
        }
        let mut line_break = String::new();
        while self.column as i64 == indent && self.ch() != '\0' {
            for b in &breaks {
                chunks.push_str(b);
            }
            let leading_non_space = !is_in(self.ch(), " \t");
            let mut length = 0;
            while !is_in(self.peek(length), THE_END) {
                length += 1;
            }
            chunks.push_str(&self.prefix(length));
            self.forward(length);
            line_break = self.scan_line_break(false);
            (breaks, end) = self.scan_block_scalar_breaks(indent);
            if !self.pyyaml
                && min_indent == 0
                && (self.check_document_start() || self.check_document_end())
            {
                break;
            }
            if self.column as i64 == indent && self.ch() != '\0' {
                if rt && folded && line_break == "\n" {
                    chunks.push('\u{7}');
                }
                if folded && line_break == "\n" && leading_non_space && !is_in(self.ch(), " \t") {
                    if breaks.is_empty() {
                        chunks.push(' ');
                    }
                } else {
                    chunks.push_str(&line_break);
                }
            } else {
                break;
            }
        }
        let mut trailing: Vec<String> = Vec::new();
        if chomping != Some(false) {
            chunks.push_str(&line_break);
        }
        if chomping == Some(true) {
            for b in &breaks {
                chunks.push_str(b);
            }
        } else {
            trailing.extend(breaks);
        }
        let mut token = Token::new(K::Scalar, start, end);
        token.value = chunks;
        token.style = Some(style);
        if let Some(c) = block_scalar_comment.filter(|_| !self.pyyaml) {
            token.add_pre_comments(vec![super::comments::raw_str(c)])?;
        }
        if !trailing.is_empty() && !self.pyyaml {
            let mut comment = self.scan_to_next_token()?;
            while let Some((value, s, _)) = comment {
                trailing.push(format!("{}{}", " ".repeat(s.column), value));
                comment = self.scan_to_next_token()?;
            }
            let value: String = trailing.concat();
            token.add_post_comment(ct(value, end.line, end.column as i64))?;
        }
        Ok(token)
    }

    fn scan_block_scalar_indicators(&mut self) -> Result<(Option<bool>, Option<u32>), Error> {
        let mut chomping = None;
        let mut increment = None;
        let mut ch = self.ch();
        if ch == '+' || ch == '-' {
            chomping = Some(ch == '+');
            self.forward(1);
            ch = self.ch();
            if let Some(d) = ch.to_digit(10) {
                if d == 0 {
                    return Err(self.err(
                        "while scanning a block scalar",
                        "expected indentation indicator in the range 1-9, but found 0",
                    ));
                }
                increment = Some(d);
                self.forward(1);
            }
        } else if let Some(d) = ch.to_digit(10) {
            if d == 0 {
                return Err(self.err(
                    "while scanning a block scalar",
                    "expected indentation indicator in the range 1-9, but found 0",
                ));
            }
            increment = Some(d);
            self.forward(1);
            ch = self.ch();
            if ch == '+' || ch == '-' {
                chomping = Some(ch == '+');
                self.forward(1);
            }
        }
        let ch = self.ch();
        if !is_in(ch, "\0 \r\n\u{85}\u{2028}\u{2029}") {
            return Err(self.err(
                "while scanning a block scalar",
                format!("expected chomping or indentation indicators, but found {ch:?}"),
            ));
        }
        Ok((chomping, increment))
    }

    fn scan_block_scalar_ignored_line(&mut self) -> Result<Option<String>, Error> {
        let mut prefix = String::new();
        let mut comment = None;
        while self.ch() == ' ' {
            prefix.push(' ');
            self.forward(1);
        }
        if self.ch() == '#' {
            let mut c = prefix;
            while !is_in(self.ch(), THE_END) {
                c.push(self.ch());
                self.forward(1);
            }
            comment = Some(c);
        }
        let ch = self.ch();
        if !is_in(ch, THE_END) {
            return Err(self.err(
                "while scanning a block scalar",
                format!("expected a comment or a line break, but found {ch:?}"),
            ));
        }
        self.scan_line_break(false);
        Ok(comment)
    }

    fn scan_block_scalar_indentation(&mut self) -> Result<(Vec<String>, usize, Mark), Error> {
        let mut chunks = Vec::new();
        let mut first_indent: i64 = -1;
        let mut max_indent = 0;
        let mut end = self.mark();
        while is_in(self.ch(), " \r\n\u{85}\u{2028}\u{2029}") && self.ch() != '\0' {
            if self.ch() != ' ' {
                if first_indent < 0 {
                    first_indent = self.column as i64;
                }
                chunks.push(self.scan_line_break(false));
                end = self.mark();
            } else {
                self.forward(1);
                if self.column > max_indent {
                    max_indent = self.column;
                }
            }
        }
        if !self.pyyaml && first_indent > 0 && max_indent as i64 > first_indent {
            return Err(self.err(
                "",
                "more indented follow up line than first in a block scalar",
            ));
        }
        Ok((chunks, max_indent, end))
    }

    fn scan_block_scalar_breaks(&mut self, indent: i64) -> (Vec<String>, Mark) {
        let mut chunks = Vec::new();
        let mut end = self.mark();
        while (self.column as i64) < indent && self.ch() == ' ' {
            self.forward(1);
        }
        while is_in(self.ch(), "\r\n\u{85}\u{2028}\u{2029}") && self.ch() != '\0' {
            chunks.push(self.scan_line_break(false));
            end = self.mark();
            while (self.column as i64) < indent && self.ch() == ' ' {
                self.forward(1);
            }
        }
        (chunks, end)
    }

    fn scan_flow_scalar(&mut self, style: char) -> Result<Token, Error> {
        let double = style == '"';
        let mut chunks = String::new();
        let start = self.mark();
        let quote = self.ch();
        self.forward(1);
        self.scan_flow_scalar_non_spaces(double, &mut chunks)?;
        while self.ch() != quote {
            self.scan_flow_scalar_spaces(&mut chunks)?;
            self.scan_flow_scalar_non_spaces(double, &mut chunks)?;
        }
        self.forward(1);
        let mut t = Token::new(K::Scalar, start, self.mark());
        t.value = chunks;
        t.style = Some(style);
        Ok(t)
    }

    fn scan_flow_scalar_non_spaces(
        &mut self,
        double: bool,
        chunks: &mut String,
    ) -> Result<(), Error> {
        loop {
            let mut length = 0;
            while !is_in(self.peek(length), " \n'\"\\\0\t\r\u{85}\u{2028}\u{2029}") {
                length += 1;
            }
            if length != 0 {
                chunks.push_str(&self.prefix(length));
                self.forward(length);
            }
            let ch = self.ch();
            if !double && ch == '\'' && self.peek(1) == '\'' {
                chunks.push('\'');
                self.forward(2);
            } else if (double && ch == '\'') || (!double && (ch == '"' || ch == '\\')) {
                chunks.push(ch);
                self.forward(1);
            } else if double && ch == '\\' {
                self.forward(1);
                let ch = self.ch();
                let rep = match ch {
                    '0' => Some('\0'),
                    'a' => Some('\x07'),
                    'b' => Some('\x08'),
                    't' | '\t' => Some('\t'),
                    'n' => Some('\n'),
                    'v' => Some('\x0b'),
                    'f' => Some('\x0c'),
                    'r' => Some('\r'),
                    'e' => Some('\x1b'),
                    ' ' => Some(' '),
                    '"' => Some('"'),
                    '/' => Some('/'),
                    '\\' => Some('\\'),
                    'N' => Some('\u{85}'),
                    '_' => Some('\u{a0}'),
                    'L' => Some('\u{2028}'),
                    'P' => Some('\u{2029}'),
                    _ => None,
                };
                if let Some(r) = rep {
                    chunks.push(r);
                    self.forward(1);
                } else if let Some(n) = match ch {
                    'x' => Some(2),
                    'u' => Some(4),
                    'U' => Some(8),
                    _ => None,
                } {
                    self.forward(1);
                    for k in 0..n {
                        if !self.peek(k).is_ascii_hexdigit() {
                            return Err(self.err(
                                "while scanning a double-quoted scalar",
                                format!(
                                    "expected escape sequence of {n} hexdecimal numbers, but found {:?}",
                                    self.peek(k)
                                ),
                            ));
                        }
                    }
                    let code = u32::from_str_radix(&self.prefix(n), 16).unwrap_or(0);
                    // chr(code): a lone surrogate is a valid Python str character; it is
                    // carried as its plane-16 stand-in (see `super::surrogate`)
                    let c = match code {
                        0xD800..=0xDFFF => char::from_u32(super::SURROGATE_BASE + code - 0xD800),
                        _ => char::from_u32(code),
                    }
                    .ok_or_else(|| {
                        Error::Python("ValueError: chr() arg not in range(0x110000)".into())
                    })?;
                    chunks.push(c);
                    self.forward(n);
                } else if is_in(ch, "\n\r\u{85}\u{2028}\u{2029}") && ch != '\0' {
                    self.scan_line_break(false);
                    self.scan_flow_scalar_breaks(chunks)?;
                } else {
                    return Err(self.err(
                        "while scanning a double-quoted scalar",
                        format!("found unknown escape character {ch:?}"),
                    ));
                }
            } else {
                return Ok(());
            }
        }
    }

    fn scan_flow_scalar_spaces(&mut self, chunks: &mut String) -> Result<(), Error> {
        let mut length = 0;
        while is_in(self.peek(length), " \t") && self.peek(length) != '\0' {
            length += 1;
        }
        let whitespaces = self.prefix(length);
        self.forward(length);
        let ch = self.ch();
        if ch == '\0' {
            return Err(self.err(
                "while scanning a quoted scalar",
                "found unexpected end of stream",
            ));
        } else if is_in(ch, "\r\n\u{85}\u{2028}\u{2029}") {
            let line_break = self.scan_line_break(false);
            let mut breaks = String::new();
            self.scan_flow_scalar_breaks(&mut breaks)?;
            if line_break != "\n" {
                chunks.push_str(&line_break);
            } else if breaks.is_empty() {
                chunks.push(' ');
            }
            chunks.push_str(&breaks);
        } else {
            chunks.push_str(&whitespaces);
        }
        Ok(())
    }

    fn scan_flow_scalar_breaks(&mut self, chunks: &mut String) -> Result<(), Error> {
        loop {
            let prefix = self.prefix(3);
            if (prefix == "---" || prefix == "...") && is_in(self.peek(3), THE_END_SPACE_TAB) {
                return Err(self.err(
                    "while scanning a quoted scalar",
                    "found unexpected document separator",
                ));
            }
            while self.ch() == ' ' || self.ch() == '\t' {
                self.forward(1);
            }
            if is_in(self.ch(), "\r\n\u{85}\u{2028}\u{2029}") && self.ch() != '\0' {
                let b = self.scan_line_break(false);
                chunks.push_str(&b);
            } else {
                return Ok(());
            }
        }
    }

    fn scan_plain(&mut self) -> Result<Token, Error> {
        let mut chunks = String::new();
        let start = self.mark();
        let mut end = start;
        let indent = self.indent + 1;
        let mut spaces: Option<Vec<String>> = Some(Vec::new());
        loop {
            let mut length = 0;
            if self.ch() == '#' {
                break;
            }
            let fl = self.flow_level() > 0;
            let mut ch;
            loop {
                ch = self.peek(length);
                if self.pyyaml {
                    let after = self.peek(length + 1);
                    if is_in(ch, THE_END_SPACE_TAB)
                        || (ch == ':'
                            && (is_in(after, THE_END_SPACE_TAB) || (fl && is_in(after, ",[]{}"))))
                        || (fl && is_in(ch, ",?[]{}"))
                    {
                        break;
                    }
                } else if ch == ':' && !is_in(self.peek(length + 1), THE_END_SPACE_TAB) {
                    // part of the scalar
                } else if ch == '?' && self.processing_version() != (1, 1) {
                    // YAML 1.2: part of the scalar (under `%YAML 1.1` it ends a flow one)
                } else if is_in(ch, THE_END_SPACE_TAB)
                    || (!fl && ch == ':' && is_in(self.peek(length + 1), THE_END_SPACE_TAB))
                    || (fl && is_in(ch, ",:?[]{}"))
                {
                    break;
                }
                length += 1;
            }
            if !self.pyyaml
                && fl
                && ch == ':'
                && !is_in(
                    self.peek(length + 1),
                    "\0 \t\r\n\u{85}\u{2028}\u{2029},[]{}",
                )
            {
                self.forward(length);
                return Err(self.err("while scanning a plain scalar", "found unexpected ':'"));
            }
            if length == 0 {
                break;
            }
            self.allow_simple_key = false;
            if let Some(sp) = &spaces {
                for s in sp {
                    chunks.push_str(s);
                }
            }
            chunks.push_str(&self.prefix(length));
            self.forward(length);
            end = self.mark();
            spaces = self.scan_plain_spaces();
            let empty = spaces.as_ref().is_none_or(|s| s.is_empty());
            if empty || self.ch() == '#' || (!fl && (self.column as i64) < indent) {
                break;
            }
        }
        let mut token = Token::new(K::Scalar, start, end);
        token.value = chunks;
        token.plain = true;
        if !self.pyyaml {
            if let Some(sp) = &spaces {
                if sp.first().is_some_and(|s| s == "\n") {
                    let value = format!("{}\n", sp.concat());
                    token.add_post_comment(ct(value, start.line, start.column as i64))?;
                }
            }
        }
        Ok(token)
    }

    /// `scan_plain_spaces`; `None` is Python's bare `return` (a document separator).
    fn scan_plain_spaces(&mut self) -> Option<Vec<String>> {
        let mut chunks = Vec::new();
        let mut length = 0;
        while self.peek(length) == ' ' {
            length += 1;
        }
        let whitespaces = self.prefix(length);
        self.forward(length);
        let ch = self.ch();
        if is_in(ch, "\r\n\u{85}\u{2028}\u{2029}") && ch != '\0' {
            let line_break = self.scan_line_break(false);
            self.allow_simple_key = true;
            let prefix = self.prefix(3);
            if (prefix == "---" || prefix == "...") && is_in(self.peek(3), THE_END_SPACE_TAB) {
                return None;
            }
            let mut breaks = Vec::new();
            while is_in(self.ch(), " \r\n\u{85}\u{2028}\u{2029}") && self.ch() != '\0' {
                if self.ch() == ' ' {
                    self.forward(1);
                } else {
                    breaks.push(self.scan_line_break(false));
                    let prefix = self.prefix(3);
                    if (prefix == "---" || prefix == "...")
                        && is_in(self.peek(3), THE_END_SPACE_TAB)
                    {
                        return None;
                    }
                }
            }
            if line_break != "\n" {
                chunks.push(line_break);
            } else if breaks.is_empty() {
                chunks.push(" ".into());
            }
            chunks.extend(breaks);
        } else if !whitespaces.is_empty() {
            chunks.push(whitespaces);
        }
        Some(chunks)
    }
}
