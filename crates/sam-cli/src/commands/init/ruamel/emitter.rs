//! `ruamel.yaml.emitter.RoundTripEmitter` with `YAML()` defaults: indent 2 (maps and
//! sequences), dash offset 0, width 80, `allow_unicode=True`, no explicit document markers.

use super::comments::{get, CList, Ct, Slot};
use super::{DocInfo, Error, Tag};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EK {
    StreamStart,
    StreamEnd,
    DocumentStart,
    DocumentEnd,
    Scalar,
    SequenceStart,
    SequenceEnd,
    MappingStart,
    MappingEnd,
}

#[derive(Debug, Clone)]
pub struct EEv {
    pub k: EK,
    pub tag: Tag,
    /// Scalars: `(plain, quoted, core tag)`; collections: `.0`.
    pub implicit: (bool, bool, bool),
    pub value: String,
    pub style: Option<char>,
    pub comment: Option<CList>,
    pub flow_style: Option<bool>,
    pub nr_items: usize,
    pub anchor: Option<String>,
}

impl EEv {
    pub fn end(k: EK, comment: CList) -> EEv {
        EEv {
            k,
            tag: Tag::core("str"),
            implicit: (false, false, false),
            value: String::new(),
            style: None,
            comment: Some(comment),
            flow_style: None,
            nr_items: 0,
            anchor: None,
        }
    }
    fn comment_truthy(&self) -> bool {
        self.comment
            .as_ref()
            .is_some_and(|c| !c.borrow().is_empty())
    }
    fn comment_at(&self, i: usize) -> Slot {
        self.comment.as_ref().map(|c| get(c, i)).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum St {
    StreamStart,
    FirstDocumentStart,
    DocumentStart,
    DocumentEnd,
    Nothing,
    DocumentRoot,
    FirstFlowSequenceItem,
    FlowSequenceItem,
    FirstFlowMappingKey,
    FlowMappingKey,
    FlowMappingSimpleValue,
    FlowMappingValue,
    FirstBlockSequenceItem,
    BlockSequenceItem,
    FirstBlockMappingKey,
    BlockMappingKey,
    BlockMappingSimpleValue,
    BlockMappingValue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sty {
    Plain,
    Single,
    Double,
    Literal,
    Folded,
}

#[derive(Debug, Clone)]
struct Analysis {
    scalar: Vec<char>,
    empty: bool,
    multiline: bool,
    allow_flow_plain: bool,
    allow_block_plain: bool,
    allow_single_quoted: bool,
    allow_double_quoted: bool,
    allow_block: bool,
}

const BEST_WIDTH: i64 = 80;
const BEST_INDENT: i64 = 2;
const MAX_SIMPLE_KEY_LENGTH: usize = 128;

struct Emitter {
    out: String,
    events: Vec<EEv>,
    pos: usize,
    states: Vec<St>,
    state: St,
    /// (indent, is_sequence)
    indents: Vec<(Option<i64>, bool)>,
    indent: Option<i64>,
    flow_context: Vec<&'static str>,
    root_context: bool,
    sequence_context: bool,
    mapping_context: bool,
    simple_key_context: bool,
    column: i64,
    whitespace: bool,
    indention: bool,
    no_newline: bool,
    open_ended: bool,
    prepared_tag: Option<String>,
    analysis: Option<Analysis>,
    style: Option<Option<Sty>>,
    /// `tag_prefixes`: `(prefix, handle)`.
    tag_prefixes: Vec<(String, String)>,
    info: DocInfo,
}

pub fn emit(events: Vec<EEv>, info: &DocInfo) -> Result<String, Error> {
    let mut e = Emitter {
        out: String::new(),
        events,
        pos: 0,
        states: Vec::new(),
        state: St::StreamStart,
        indents: Vec::new(),
        indent: None,
        flow_context: Vec::new(),
        root_context: false,
        sequence_context: false,
        mapping_context: false,
        simple_key_context: false,
        column: 0,
        whitespace: true,
        indention: true,
        no_newline: false,
        open_ended: false,
        prepared_tag: None,
        analysis: None,
        style: None,
        tag_prefixes: default_tag_prefixes(),
        info: info.clone(),
    };
    while e.pos < e.events.len() {
        e.step()?;
        e.pos += 1;
    }
    Ok(e.out)
}

/// `RoundTripEmitter.DEFAULT_TAG_PREFIXES`.
fn default_tag_prefixes() -> Vec<(String, String)> {
    vec![
        ("!".into(), "!".into()),
        ("tag:yaml.org,2002:".into(), "!!".into()),
        ("!!".into(), "!!".into()),
    ]
}

/// `prepare_tag_prefix`: characters outside the URI set as `%XX`.
fn prepare_tag_prefix(prefix: &str, version: Option<&(String, String)>) -> String {
    let mut set = String::from("-;/?:@&=+$,_.~*'()[]");
    let v12 = version.is_none_or(|(a, b)| (a.as_str(), b.as_str()) != ("1", "1") && a != "0");
    if v12 {
        set.push('#');
    }
    let mut out = String::new();
    for (i, ch) in prefix.chars().enumerate() {
        if (i == 0 && ch == '!') || ch.is_ascii_alphanumeric() || set.contains(ch) {
            out.push(ch);
        } else {
            out.push_str(&format!("%{:02X}", ch as u32));
        }
    }
    out
}

fn is_break(c: char) -> bool {
    matches!(c, '\n' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

fn is_ws_end(c: char) -> bool {
    matches!(
        c,
        '\0' | ' ' | '\t' | '\r' | '\n' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

impl Emitter {
    fn ev(&self) -> &EEv {
        &self.events[self.pos]
    }
    fn next_ev(&self) -> Option<&EEv> {
        self.events.get(self.pos + 1)
    }
    fn flow_level(&self) -> usize {
        self.flow_context.len()
    }
    fn pop_state(&mut self) -> St {
        self.states.pop().unwrap_or(St::Nothing)
    }
    fn pop_indent(&mut self) -> Option<i64> {
        self.indents.pop().map(|(i, _)| i).unwrap_or(None)
    }

    fn step(&mut self) -> Result<(), Error> {
        match self.state {
            St::StreamStart => {
                if self.ev().k != EK::StreamStart {
                    return Err(Error::Python(
                        "EmitterError: expected StreamStartEvent".into(),
                    ));
                }
                self.state = St::FirstDocumentStart;
                Ok(())
            }
            St::FirstDocumentStart | St::DocumentStart => {
                match self.ev().k {
                    EK::DocumentStart => {
                        let version = self.info.version.clone();
                        let tags = self.info.tags.clone();
                        if (version.is_some() || !tags.is_empty()) && self.open_ended {
                            self.write_indicator("...", true, false, false);
                            self.write_indent();
                        }
                        if let Some((major, minor)) = &version {
                            self.write_raw(&format!("%YAML {major}.{minor}"));
                            self.write_line_break();
                        }
                        self.tag_prefixes = default_tag_prefixes();
                        let mut handles = tags.clone();
                        handles.sort();
                        for (handle, prefix) in handles {
                            match self.tag_prefixes.iter_mut().find(|(p, _)| *p == prefix) {
                                Some(e) => e.1 = handle.clone(),
                                None => self.tag_prefixes.push((prefix.clone(), handle.clone())),
                            }
                            let prefix_text = prepare_tag_prefix(&prefix, version.as_ref());
                            self.write_raw(&format!("%TAG {handle} {prefix_text}"));
                            self.write_line_break();
                        }
                        // implicit start: no version, no tags (an empty document cannot
                        // be a modified template)
                        if version.is_some() || !tags.is_empty() {
                            self.write_indent();
                            self.write_indicator("---", true, false, false);
                        }
                        self.state = St::DocumentRoot;
                    }
                    EK::StreamEnd => {
                        if self.open_ended {
                            self.write_indicator("...", true, false, false);
                            self.write_indent();
                        }
                        self.state = St::Nothing;
                    }
                    _ => {
                        return Err(Error::Python(
                            "EmitterError: expected DocumentStartEvent".into(),
                        ))
                    }
                }
                Ok(())
            }
            St::DocumentRoot => {
                self.states.push(St::DocumentEnd);
                self.expect_node(true, false, false, false)
            }
            St::DocumentEnd => {
                if self.ev().k != EK::DocumentEnd {
                    return Err(Error::Python(
                        "EmitterError: expected DocumentEndEvent".into(),
                    ));
                }
                self.write_indent();
                self.state = St::DocumentStart;
                Ok(())
            }
            St::Nothing => Err(Error::Python("EmitterError: expected nothing".into())),
            St::FirstFlowSequenceItem => self.expect_flow_sequence_item(true),
            St::FlowSequenceItem => self.expect_flow_sequence_item(false),
            St::FirstFlowMappingKey => self.expect_flow_mapping_key(true),
            St::FlowMappingKey => self.expect_flow_mapping_key(false),
            St::FlowMappingSimpleValue => {
                if self.ev().style != Some('-') {
                    self.write_indicator(":", false, false, false);
                }
                self.states.push(St::FlowMappingKey);
                self.expect_node(false, false, true, false)
            }
            St::FlowMappingValue => {
                if self.column > BEST_WIDTH {
                    self.write_indent();
                }
                self.write_indicator(":", true, false, false);
                self.states.push(St::FlowMappingKey);
                self.expect_node(false, false, true, false)
            }
            St::FirstBlockSequenceItem => self.expect_block_sequence_item(true),
            St::BlockSequenceItem => self.expect_block_sequence_item(false),
            St::FirstBlockMappingKey => self.expect_block_mapping_key(true),
            St::BlockMappingKey => self.expect_block_mapping_key(false),
            St::BlockMappingSimpleValue => {
                if self.ev().style != Some('?') {
                    self.write_indicator(":", false, false, false);
                }
                self.states.push(St::BlockMappingKey);
                self.expect_node(false, false, true, false)
            }
            St::BlockMappingValue => {
                self.write_indent();
                self.write_indicator(":", true, false, true);
                self.states.push(St::BlockMappingKey);
                self.expect_node(false, false, true, false)
            }
        }
    }

    fn increase_indent(&mut self, flow: bool, sequence: bool, indentless: bool) {
        self.indents.push((self.indent, sequence));
        match self.indent {
            None => {
                // top level: flow -> requested_indent (None)
                self.indent = if flow { None } else { Some(0) };
            }
            Some(i) if !indentless => {
                // best_sequence_indent == best_map_indent
                self.indent = Some(i + BEST_INDENT);
            }
            Some(_) => {}
        }
    }

    fn seq_flow_align(&self, column: i64, pre_comment: bool) -> i64 {
        let n = self.indents.len();
        if (n < 2 || !self.indents[n - 1].1) && (n == 0 || !pre_comment) {
            return 0;
        }
        let base = self.indents[n - 1].0.unwrap_or(0);
        if pre_comment {
            return base + BEST_INDENT;
        }
        base + BEST_INDENT - column - 1
    }

    fn seq_seq(&self) -> bool {
        let n = self.indents.len();
        n >= 2 && self.indents[n - 2].1 && self.indents[n - 1].1
    }

    // -- nodes ----------------------------------------------------------------------------

    fn expect_node(
        &mut self,
        root: bool,
        sequence: bool,
        mapping: bool,
        simple_key: bool,
    ) -> Result<(), Error> {
        self.root_context = root;
        self.sequence_context = sequence;
        let mut force_flow_indent = false;
        self.mapping_context = mapping;
        self.simple_key_context = simple_key;
        let k = self.ev().k;
        if matches!(k, EK::Scalar | EK::SequenceStart | EK::MappingStart)
            && self.process_anchor()?
            && k == EK::Scalar
            && self.sequence_context
        {
            self.sequence_context = false;
        }
        match k {
            EK::Scalar => {
                self.process_tag()?;
                self.expect_scalar()
            }
            EK::SequenceStart => {
                self.process_tag()?;
                let i2 = self.indention;
                let flow = self.ev().flow_style;
                if self.ev().comment_truthy() {
                    if flow == Some(false) && self.write_post_comment()? {
                        self.indention = false;
                        self.no_newline = true;
                    }
                    let column = self.column;
                    if self.write_pre_comment()? {
                        if flow == Some(true) {
                            force_flow_indent = !self.indents.last().map(|v| v.1).unwrap_or(false);
                        }
                        self.indention = i2;
                        self.no_newline = !self.indention;
                    }
                    if flow == Some(true) {
                        self.column = column;
                    }
                }
                if self.flow_level() > 0 || flow == Some(true) || self.check_empty_sequence() {
                    self.expect_flow_sequence(force_flow_indent);
                } else {
                    self.expect_block_sequence();
                }
                if self.seq_seq() {
                    self.indention = true;
                    self.no_newline = false;
                }
                Ok(())
            }
            EK::MappingStart => {
                self.process_tag()?;
                let flow = self.ev().flow_style;
                if flow == Some(false) && self.ev().comment_truthy() {
                    self.write_post_comment()?;
                }
                if self.ev().comment_truthy() && self.ev().comment_at(1).truthy() {
                    self.write_pre_comment()?;
                    if flow == Some(true) && !self.indents.is_empty() {
                        force_flow_indent = !self.indents.last().map(|v| v.1).unwrap_or(false);
                    }
                }
                if self.flow_level() > 0 || flow == Some(true) || self.check_empty_mapping() {
                    let single = self.ev().nr_items == 1;
                    self.expect_flow_mapping(single, force_flow_indent);
                } else {
                    self.expect_block_mapping();
                }
                Ok(())
            }
            _ => Err(Error::Python("EmitterError: expected NodeEvent".into())),
        }
    }

    fn expect_scalar(&mut self) -> Result<(), Error> {
        self.increase_indent(true, false, false);
        self.process_scalar()?;
        self.indent = self.pop_indent();
        self.state = self.pop_state();
        Ok(())
    }

    // -- flow sequences -------------------------------------------------------------------

    fn expect_flow_sequence(&mut self, force_flow_indent: bool) {
        if force_flow_indent {
            self.increase_indent(true, true, false);
        }
        let ind = self.seq_flow_align(self.column, force_flow_indent);
        let ind = " ".repeat(ind.max(0) as usize);
        self.write_indicator(&format!("{ind}["), true, true, false);
        if !force_flow_indent {
            self.increase_indent(true, true, false);
        }
        self.flow_context.push("[");
        self.state = St::FirstFlowSequenceItem;
    }

    fn expect_flow_sequence_item(&mut self, first: bool) -> Result<(), Error> {
        if self.ev().k == EK::SequenceEnd {
            self.indent = self.pop_indent();
            self.flow_context.pop();
            self.write_indicator("]", false, false, false);
            if self.ev().comment_truthy() && self.ev().comment_at(0).truthy() {
                self.write_post_comment()?;
            } else if first {
                if self.flow_level() == 0 {
                    self.write_line_break();
                }
            } else {
                self.no_newline = false;
            }
            self.state = self.pop_state();
            return Ok(());
        }
        if !first {
            self.write_indicator(",", false, false, false);
        }
        if self.column > BEST_WIDTH {
            self.write_indent();
        }
        self.states.push(St::FlowSequenceItem);
        self.expect_node(false, true, false, false)
    }

    // -- flow mappings --------------------------------------------------------------------

    fn expect_flow_mapping(&mut self, single: bool, force_flow_indent: bool) {
        if force_flow_indent {
            self.increase_indent(true, false, false);
        }
        let ind = self.seq_flow_align(self.column, force_flow_indent);
        let mut map_init = "{";
        if single && self.flow_level() > 0 && self.flow_context.last() == Some(&"[") {
            map_init = "";
        }
        let ind = " ".repeat(ind.max(0) as usize);
        self.write_indicator(&format!("{ind}{map_init}"), true, true, false);
        self.flow_context.push(map_init);
        if !force_flow_indent {
            self.increase_indent(true, false, false);
        }
        self.state = St::FirstFlowMappingKey;
    }

    fn expect_flow_mapping_key(&mut self, first: bool) -> Result<(), Error> {
        if self.ev().k == EK::MappingEnd {
            self.indent = self.pop_indent();
            let popped = self.flow_context.pop().unwrap_or("{");
            if first || !popped.is_empty() {
                self.write_indicator("}", false, false, false);
            }
            if self.ev().comment_truthy() && self.ev().comment_at(0).truthy() {
                self.write_post_comment()?;
            } else if first {
                if self.flow_level() == 0 {
                    self.write_line_break();
                }
            } else {
                self.no_newline = false;
            }
            self.state = self.pop_state();
            return Ok(());
        }
        if !first {
            self.write_indicator(",", false, false, false);
        }
        if self.column > BEST_WIDTH {
            self.write_indent();
        }
        if self.check_simple_key()? {
            self.states.push(St::FlowMappingSimpleValue);
            self.expect_node(false, false, true, true)
        } else {
            self.write_indicator("?", true, false, false);
            self.states.push(St::FlowMappingValue);
            self.expect_node(false, false, true, false)
        }
    }

    // -- block sequences ------------------------------------------------------------------

    fn expect_block_sequence(&mut self) {
        let indentless = if self.mapping_context {
            !self.indention
        } else {
            false
        };
        self.increase_indent(false, true, indentless);
        self.state = St::FirstBlockSequenceItem;
    }

    fn expect_block_sequence_item(&mut self, first: bool) -> Result<(), Error> {
        if !first && self.ev().k == EK::SequenceEnd {
            if self.ev().comment_truthy() && self.ev().comment_at(1).truthy() {
                self.write_pre_comment()?;
            }
            self.indent = self.pop_indent();
            self.state = self.pop_state();
            self.no_newline = false;
            return Ok(());
        }
        if self.ev().comment_truthy() && self.ev().comment_at(1).truthy() {
            self.write_pre_comment()?;
        }
        let nonl = if self.column == 0 {
            self.no_newline
        } else {
            false
        };
        self.write_indent();
        self.write_indicator("-", true, false, true);
        if nonl {
            // (dash offset 0 + 2 is not > the sequence indent 2)
            self.no_newline = true;
        }
        self.states.push(St::BlockSequenceItem);
        self.expect_node(false, true, false, false)
    }

    // -- block mappings -------------------------------------------------------------------

    fn expect_block_mapping(&mut self) {
        // compact_seq_map is True: never a line break here
        self.increase_indent(false, false, false);
        self.state = St::FirstBlockMappingKey;
    }

    fn expect_block_mapping_key(&mut self, first: bool) -> Result<(), Error> {
        if !first && self.ev().k == EK::MappingEnd {
            if self.ev().comment_truthy() && self.ev().comment_at(1).truthy() {
                self.write_pre_comment()?;
            }
            self.indent = self.pop_indent();
            self.state = self.pop_state();
            return Ok(());
        }
        if self.ev().comment_truthy() && self.ev().comment_at(1).truthy() {
            self.write_pre_comment()?;
        }
        self.write_indent();
        if self.check_simple_key()? {
            if self.ev().k == EK::Scalar && self.ev().style == Some('?') {
                self.write_indicator("?", true, false, true);
            }
            self.states.push(St::BlockMappingSimpleValue);
            self.expect_node(false, false, true, true)
        } else {
            self.write_indicator("?", true, false, true);
            self.states.push(St::BlockMappingValue);
            self.expect_node(false, false, true, false)
        }
    }

    // -- checkers -------------------------------------------------------------------------

    fn check_empty_sequence(&self) -> bool {
        self.ev().k == EK::SequenceStart && self.next_ev().is_some_and(|e| e.k == EK::SequenceEnd)
    }

    fn check_empty_mapping(&self) -> bool {
        self.ev().k == EK::MappingStart && self.next_ev().is_some_and(|e| e.k == EK::MappingEnd)
    }

    fn check_simple_key(&mut self) -> Result<bool, Error> {
        let mut length = 0;
        let k = self.ev().k;
        if let Some(a) = &self.ev().anchor {
            length += a.chars().count();
        }
        if matches!(k, EK::Scalar | EK::SequenceStart | EK::MappingStart) {
            if self.prepared_tag.is_none() {
                self.prepared_tag = Some(self.prepare_tag(&self.ev().tag.clone()));
            }
            length += self.prepared_tag.as_ref().map_or(0, |t| t.chars().count());
        }
        if k == EK::Scalar {
            if self.analysis.is_none() {
                self.analysis = Some(self.analyze_scalar(&self.ev().value.clone()));
            }
            length += self.analysis.as_ref().map_or(0, |a| a.scalar.len());
        }
        let ev = self.ev();
        let ok = length < MAX_SIMPLE_KEY_LENGTH
            && ((k == EK::SequenceStart && ev.flow_style == Some(true))
                || (k == EK::MappingStart && ev.flow_style == Some(true))
                || (k == EK::Scalar && {
                    let a = self.analysis.as_ref().expect("analysis");
                    // `self.style and self.style not in '\'"'`: a non-empty, non-quoted style
                    let explicit = matches!(
                        self.style,
                        Some(Some(Sty::Literal)) | Some(Some(Sty::Folded))
                    );
                    !(a.empty && explicit) && !a.multiline
                })
                || self.check_empty_sequence()
                || self.check_empty_mapping());
        Ok(ok)
    }

    // -- tags and scalars -----------------------------------------------------------------

    fn process_tag(&mut self) -> Result<(), Error> {
        let k = self.ev().k;
        let tag = self.ev().tag.clone();
        if k == EK::Scalar {
            if self.style.is_none() {
                let s = self.choose_scalar_style();
                self.style = Some(s);
            }
            let imp = self.ev().implicit;
            let sty = self.style.flatten();
            let is_plain = sty == Some(Sty::Plain);
            if (is_plain && imp.0) || (!is_plain && imp.1) {
                self.prepared_tag = None;
                return Ok(());
            }
        } else if self.ev().implicit.0 {
            self.prepared_tag = None;
            return Ok(());
        }
        if self.prepared_tag.is_none() {
            self.prepared_tag = Some(self.prepare_tag(&tag));
        }
        if let Some(pt) = self.prepared_tag.take() {
            if !pt.is_empty() {
                self.write_indicator(&pt, true, false, false);
                if self.sequence_context && self.flow_level() == 0 && k == EK::Scalar {
                    self.no_newline = true;
                }
            }
        }
        Ok(())
    }

    fn choose_scalar_style(&mut self) -> Option<Sty> {
        let ev = self.ev().clone();
        if ev.value.is_empty() && ev.tag.handle.as_deref() == Some("!!") {
            return None;
        }
        if self.analysis.is_none() {
            self.analysis = Some(self.analyze_scalar(&ev.value));
        }
        if ev.style == Some('"') {
            return Some(Sty::Double);
        }
        let fl = self.flow_level() > 0;
        let simple = self.simple_key_context;
        let a = self.analysis.as_mut().expect("analysis");
        if matches!(ev.style, None | Some('?') | Some('-')) && (ev.implicit.0 || !ev.implicit.2) {
            if !(simple && (a.empty || a.multiline))
                && ((fl && a.allow_flow_plain) || (!fl && a.allow_block_plain))
            {
                return Some(Sty::Plain);
            }
            if ev.style == Some('-') {
                return Some(Sty::Plain);
            }
        }
        a.allow_block = true;
        if let Some(s @ ('|' | '>')) = ev.style {
            if !fl && !simple && a.allow_block {
                return Some(if s == '|' { Sty::Literal } else { Sty::Folded });
            }
        }
        if ev.style.is_none()
            && a.allow_double_quoted
            && (ev.value.contains('\'') || ev.value.contains('\n'))
        {
            return Some(Sty::Double);
        }
        if (ev.style.is_none() || ev.style == Some('\''))
            && a.allow_single_quoted
            && !(simple && a.multiline)
        {
            return Some(Sty::Single);
        }
        Some(Sty::Double)
    }

    fn process_scalar(&mut self) -> Result<(), Error> {
        if self.analysis.is_none() {
            self.analysis = Some(self.analyze_scalar(&self.ev().value.clone()));
        }
        if self.style.is_none() {
            let s = self.choose_scalar_style();
            self.style = Some(s);
        }
        let split = !self.simple_key_context;
        if self.sequence_context && self.flow_level() == 0 {
            self.write_indent();
        }
        let text = self.analysis.as_ref().expect("analysis").scalar.clone();
        match self.style.flatten() {
            Some(Sty::Double) => self.write_double_quoted(&text, split),
            Some(Sty::Single) => self.write_single_quoted(&text, split),
            Some(s @ (Sty::Folded | Sty::Literal)) => {
                // cmx = comment[1][0]: only a plain str (the comment after the indicator)
                // is written
                let cmx = match self.ev().comment_at(1) {
                    Slot::Toks(l) => l
                        .borrow()
                        .first()
                        .filter(|c| c.borrow().raw)
                        .map(|c| c.borrow().value.clone())
                        .unwrap_or_default(),
                    _ => String::new(),
                };
                if s == Sty::Folded {
                    self.write_folded(&text, &cmx)?;
                } else {
                    self.write_literal(&text, &cmx);
                }
                let ev = self.ev();
                if ev.comment_truthy() {
                    if let Slot::Tok(c) = ev.comment_at(0) {
                        let indent = self.indent.ok_or_else(|| {
                            Error::Python(
                                "TypeError: comment after a block scalar at the root".into(),
                            )
                        })?;
                        let mut cb = c.borrow_mut();
                        if cb.column >= indent {
                            cb.column = indent - 1;
                        }
                    }
                }
            }
            _ => self.write_plain(&text, split),
        }
        self.analysis = None;
        self.style = None;
        if self.ev().comment_truthy() {
            self.write_post_comment()?;
        }
        Ok(())
    }

    /// `process_anchor('&')`.
    fn process_anchor(&mut self) -> Result<bool, Error> {
        let Some(a) = self.ev().anchor.clone() else {
            return Ok(false);
        };
        if a.is_empty() {
            return Err(Error::Python(
                "EmitterError: anchor must not be empty".into(),
            ));
        }
        self.write_indicator(&format!("&{a}"), true, false, false);
        self.no_newline = false;
        Ok(true)
    }

    /// `RoundTripEmitter.prepare_tag`.
    fn prepare_tag(&self, tag: &Tag) -> String {
        let t = tag.trval();
        if t == "!" || t == "!!" {
            return t;
        }
        let (mut handle, mut suffix) = (tag.handle.clone(), tag.suffix.clone());
        if handle.is_none() {
            // sorted(self.tag_prefixes): each matching prefix strips the suffix again
            let mut prefixes = self.tag_prefixes.clone();
            prefixes.sort();
            for (prefix, h) in prefixes {
                if t.starts_with(&prefix) && (prefix == "!" || prefix.len() < t.len()) {
                    handle = Some(h);
                    suffix = suffix.chars().skip(prefix.chars().count()).collect();
                }
            }
        }
        match handle {
            Some(h) if !h.is_empty() => format!("{h}{suffix}"),
            _ => format!("!<{suffix}>"),
        }
    }

    fn analyze_scalar(&self, scalar: &str) -> Analysis {
        let s: Vec<char> = scalar.chars().collect();
        if s.is_empty() {
            return Analysis {
                scalar: s,
                empty: true,
                multiline: false,
                allow_flow_plain: false,
                allow_block_plain: true,
                allow_single_quoted: true,
                allow_double_quoted: true,
                allow_block: false,
            };
        }
        let mut block_indicators = false;
        let mut flow_indicators = false;
        let mut line_breaks = false;
        let mut special_characters = false;
        let mut leading_space = false;
        let mut leading_break = false;
        let mut trailing_space = false;
        let mut trailing_break = false;
        let mut break_space = false;
        let mut space_break = false;
        if scalar.starts_with("---") || scalar.starts_with("...") {
            block_indicators = true;
            flow_indicators = true;
        }
        let mut preceded_by_whitespace = true;
        let mut followed_by_whitespace = s.len() == 1 || is_ws_end(s[1]);
        let mut previous_space = false;
        let mut previous_break = false;
        let n = s.len();
        let mut index = 0;
        while index < n {
            let ch = s[index];
            if index == 0 {
                if "#,[]{}&*!|>'\"%@`".contains(ch) {
                    flow_indicators = true;
                    block_indicators = true;
                }
                if ch == '?' || ch == ':' {
                    if n == 1 {
                        flow_indicators = true;
                    }
                    if followed_by_whitespace {
                        block_indicators = true;
                    }
                }
                if ch == '-' && followed_by_whitespace {
                    flow_indicators = true;
                    block_indicators = true;
                }
            } else {
                if ",[]{}".contains(ch) {
                    flow_indicators = true;
                }
                if ch == ':' && followed_by_whitespace {
                    flow_indicators = true;
                    block_indicators = true;
                }
                if ch == '#' && preceded_by_whitespace {
                    flow_indicators = true;
                    block_indicators = true;
                }
            }
            if is_break(ch) {
                line_breaks = true;
            }
            if !(ch == '\n' || ('\x20'..='\x7e').contains(&ch)) {
                let unicode = (ch == '\u{85}'
                    || ('\u{a0}'..='\u{d7ff}').contains(&ch)
                    || ('\u{e000}'..='\u{fffd}').contains(&ch)
                    || (('\u{10000}'..='\u{10ffff}').contains(&ch)
                        && super::surrogate(ch).is_none()))
                    && ch != '\u{feff}';
                if !unicode {
                    special_characters = true;
                }
            }
            if ch == ' ' {
                if index == 0 {
                    leading_space = true;
                }
                if index == n - 1 {
                    trailing_space = true;
                }
                if previous_break {
                    break_space = true;
                }
                previous_space = true;
                previous_break = false;
            } else if is_break(ch) {
                if index == 0 {
                    leading_break = true;
                }
                if index == n - 1 {
                    trailing_break = true;
                }
                if previous_space {
                    space_break = true;
                }
                previous_space = false;
                previous_break = true;
            } else {
                previous_space = false;
                previous_break = false;
            }
            index += 1;
            preceded_by_whitespace = is_ws_end(ch);
            followed_by_whitespace = index + 1 >= n || is_ws_end(s[index + 1]);
        }
        let mut allow_flow_plain = true;
        let mut allow_block_plain = true;
        let mut allow_single_quoted = true;
        let allow_double_quoted = true;
        let mut allow_block = true;
        if leading_space || leading_break || trailing_space || trailing_break {
            allow_flow_plain = false;
            allow_block_plain = false;
        }
        if trailing_space {
            allow_block = false;
        }
        if break_space {
            allow_flow_plain = false;
            allow_block_plain = false;
            allow_single_quoted = false;
        }
        if special_characters {
            allow_flow_plain = false;
            allow_block_plain = false;
            allow_single_quoted = false;
            allow_block = false;
        } else if space_break {
            allow_flow_plain = false;
            allow_block_plain = false;
            allow_single_quoted = false;
            allow_block = false; // allow_space_break is None
        }
        if line_breaks {
            allow_flow_plain = false;
            allow_block_plain = false;
        }
        if flow_indicators {
            allow_flow_plain = false;
        }
        if block_indicators {
            allow_block_plain = false;
        }
        Analysis {
            scalar: s,
            empty: false,
            multiline: line_breaks,
            allow_flow_plain,
            allow_block_plain,
            allow_single_quoted,
            allow_double_quoted,
            allow_block,
        }
    }

    // -- writers --------------------------------------------------------------------------

    fn write(&mut self, s: &str) {
        self.out.push_str(s);
    }

    fn write_indicator(
        &mut self,
        indicator: &str,
        need_whitespace: bool,
        whitespace: bool,
        indention: bool,
    ) {
        let data = if self.whitespace || !need_whitespace {
            indicator.to_owned()
        } else {
            format!(" {indicator}")
        };
        self.whitespace = whitespace;
        self.indention = self.indention && indention;
        self.column += data.chars().count() as i64;
        self.open_ended = false;
        self.write(&data);
    }

    fn write_indent(&mut self) {
        let indent = self.indent.unwrap_or(0);
        if !self.indention || self.column > indent || (self.column == indent && !self.whitespace) {
            if self.no_newline {
                self.no_newline = false;
            } else {
                self.write_line_break();
            }
        }
        if self.column < indent {
            self.whitespace = true;
            let data = " ".repeat((indent - self.column) as usize);
            self.column = indent;
            self.write(&data);
        }
    }

    fn write_line_break_ch(&mut self, data: char) {
        self.whitespace = true;
        self.indention = true;
        self.column = 0;
        self.out.push(data);
    }

    fn write_line_break(&mut self) {
        self.write_line_break_ch('\n');
    }

    /// `self.stream.write(data)` (directives: the column is reset by the line break).
    fn write_raw(&mut self, data: &str) {
        self.out.push_str(data);
    }

    fn write_chunk(&mut self, text: &[char], start: usize, end: usize) {
        let data: String = text[start..end].iter().collect();
        self.column += (end - start) as i64;
        self.write(&data);
    }

    fn write_single_quoted(&mut self, text: &[char], split: bool) {
        self.write_indicator("'", true, false, false);
        let mut spaces = false;
        let mut breaks = false;
        let (mut start, mut end) = (0usize, 0usize);
        let n = text.len();
        while end <= n {
            let ch = text.get(end).copied();
            if spaces {
                if ch != Some(' ') {
                    if start + 1 == end
                        && self.column > BEST_WIDTH
                        && split
                        && start != 0
                        && end != n
                    {
                        self.write_indent();
                    } else {
                        self.write_chunk(text, start, end);
                    }
                    start = end;
                }
            } else if breaks {
                if ch.is_none_or(|c| !is_break(c)) {
                    if text[start] == '\n' {
                        self.write_line_break();
                    }
                    for &br in &text[start..end] {
                        self.write_line_break_ch(br);
                    }
                    self.write_indent();
                    start = end;
                }
            } else if ch.is_none_or(|c| c == ' ' || is_break(c) || c == '\'') && start < end {
                self.write_chunk(text, start, end);
                start = end;
            }
            if ch == Some('\'') {
                self.column += 2;
                self.write("''");
                start = end + 1;
            }
            if let Some(c) = ch {
                spaces = c == ' ';
                breaks = is_break(c);
            }
            end += 1;
        }
        self.write_indicator("'", false, false, false);
    }

    fn write_double_quoted(&mut self, text: &[char], split: bool) {
        self.write_indicator("\"", true, false, false);
        let (mut start, mut end) = (0usize, 0usize);
        let n = text.len();
        while end <= n {
            let ch = text.get(end).copied();
            let needs_escape = match ch {
                None => true,
                Some(c) => {
                    "\"\\\u{85}\u{2028}\u{2029}\u{feff}".contains(c)
                        || !(('\x20'..='\x7e').contains(&c)
                            || ('\u{a0}'..='\u{d7ff}').contains(&c)
                            || ('\u{e000}'..='\u{fffd}').contains(&c)
                            || (('\u{10000}'..='\u{10ffff}').contains(&c)
                                && super::surrogate(c).is_none()))
                }
            };
            if needs_escape {
                if start < end {
                    self.write_chunk(text, start, end);
                    start = end;
                }
                if let Some(c) = ch {
                    let data = match c {
                        '\0' => "\\0".to_owned(),
                        '\x07' => "\\a".into(),
                        '\x08' => "\\b".into(),
                        '\x09' => "\\t".into(),
                        '\x0a' => "\\n".into(),
                        '\x0b' => "\\v".into(),
                        '\x0c' => "\\f".into(),
                        '\x0d' => "\\r".into(),
                        '\x1b' => "\\e".into(),
                        '"' => "\\\"".into(),
                        '\\' => "\\\\".into(),
                        '\u{85}' => "\\N".into(),
                        '\u{a0}' => "\\_".into(),
                        '\u{2028}' => "\\L".into(),
                        '\u{2029}' => "\\P".into(),
                        c if super::surrogate(c).is_some() => {
                            format!("\\u{:04X}", super::surrogate(c).unwrap_or(0))
                        }
                        c if (c as u32) <= 0xff => format!("\\x{:02X}", c as u32),
                        c if (c as u32) <= 0xffff => format!("\\u{:04X}", c as u32),
                        c => format!("\\U{:08X}", c as u32),
                    };
                    self.column += data.chars().count() as i64;
                    self.write(&data);
                    start = end + 1;
                }
            }
            if 0 < end
                && end + 1 < n
                && (ch == Some(' ') || start >= end)
                && self.column + (end as i64 - start as i64) > BEST_WIDTH
                && split
            {
                let mut need_backslash = true;
                if n > end {
                    // text.index(' ', end); then '\n' between end and that space
                    if let Some(mut space_pos) = (end..n).find(|&i| text[i] == ' ') {
                        if let Some(nl) = (end..space_pos).find(|&i| text[i] == '\n') {
                            space_pos = nl;
                        }
                        let at = |i: usize| text.get(i).copied();
                        if at(space_pos) == Some('\n') && at(space_pos + 1) != Some(' ') {
                            // keep the backslash
                            if at(space_pos + 1).is_none() {
                                // IndexError in Python: swallowed, backslash kept
                            }
                        } else if let Some(next) = at(space_pos + 1) {
                            let seg = &text[end..space_pos];
                            let prev2: String = text[end - 1..(end + 1).min(n)].iter().collect();
                            if !seg.contains(&'"')
                                && !seg.contains(&'\'')
                                && next != ' '
                                && next != '\n'
                                && prev2 != "  "
                                && start != end
                            {
                                need_backslash = false;
                            }
                        }
                    }
                }
                let mut data: String = text[start..end].iter().collect();
                if need_backslash {
                    data.push('\\');
                }
                if start < end {
                    start = end;
                }
                self.column += data.chars().count() as i64;
                self.write(&data);
                self.write_indent();
                self.whitespace = false;
                self.indention = false;
                if text.get(start) == Some(&' ') {
                    if !need_backslash {
                        start += 1;
                    }
                    if need_backslash {
                        self.column += 1;
                        self.write("\\");
                    }
                }
            }
            end += 1;
        }
        self.write_indicator("\"", false, false, false);
    }

    fn determine_block_hints(&self, text: &[char]) -> (String, i64, &'static str) {
        let mut indent = 0;
        let mut indicator = "";
        let mut hints = String::new();
        if !text.is_empty() {
            if " \n\u{85}\u{2028}\u{2029}".contains(text[0]) {
                indent = 2;
                hints.push('2');
            }
            let last = text[text.len() - 1];
            if !is_break(last) {
                indicator = "-";
            } else if text.len() == 1 || is_break(text[text.len() - 2]) {
                indicator = "+";
            }
        }
        hints.push_str(indicator);
        (hints, indent, indicator)
    }

    fn write_folded(&mut self, text: &[char], cmx: &str) -> Result<(), Error> {
        let (hints, _indent, indicator) = self.determine_block_hints(text);
        self.write_indicator(&format!(">{hints}{cmx}"), true, false, false);
        if indicator == "+" {
            self.open_ended = true;
        }
        self.write_line_break();
        let mut leading_space = true;
        let mut spaces = false;
        let mut breaks = true;
        let (mut start, mut end) = (0usize, 0usize);
        let n = text.len();
        while end <= n {
            let ch = text.get(end).copied();
            if breaks {
                if ch.is_none_or(|c| !is_break(c) && c != '\u{7}') {
                    if !leading_space && ch.is_some_and(|c| c != ' ') && text[start] == '\n' {
                        self.write_line_break();
                    }
                    leading_space = ch == Some(' ');
                    for &br in &text[start..end] {
                        self.write_line_break_ch(br);
                    }
                    if ch.is_some() {
                        self.write_indent();
                    }
                    start = end;
                }
            } else if spaces {
                if ch != Some(' ') {
                    if start + 1 == end && self.column > BEST_WIDTH {
                        self.write_indent();
                    } else {
                        self.write_chunk(text, start, end);
                    }
                    start = end;
                }
            } else if ch.is_none_or(|c| c == ' ' || is_break(c) || c == '\u{7}') {
                self.write_chunk(text, start, end);
                if ch == Some('\u{7}') {
                    if end + 1 < n && text.get(end + 2).is_some_and(|c| !c.is_whitespace()) {
                        self.write_line_break();
                        self.write_indent();
                        end += 2;
                    } else {
                        return Err(Error::Python(
                            "EmitterError: unexcpected fold indicator \\a before space".into(),
                        ));
                    }
                }
                if ch.is_none() {
                    self.write_line_break();
                }
                start = end;
            }
            if let Some(c) = ch {
                breaks = is_break(c);
                spaces = c == ' ';
            }
            end += 1;
        }
        Ok(())
    }

    fn write_literal(&mut self, text: &[char], cmx: &str) {
        let (hints, indent_hint, indicator) = self.determine_block_hints(text);
        self.write_indicator(&format!("|{hints}{cmx}"), true, false, false);
        if indicator == "+" {
            self.open_ended = true;
        }
        self.write_line_break();
        let mut breaks = true;
        let (mut start, mut end) = (0usize, 0usize);
        let n = text.len();
        while end <= n {
            let ch = text.get(end).copied();
            if breaks {
                if ch.is_none_or(|c| !is_break(c)) {
                    for &br in &text[start..end] {
                        self.write_line_break_ch(br);
                    }
                    if ch.is_some() {
                        if self.root_context {
                            let idnx = self.indent.unwrap_or(0);
                            let pad = " ".repeat((indent_hint + idnx).max(0) as usize);
                            self.write(&pad);
                        } else {
                            self.write_indent();
                        }
                    }
                    start = end;
                }
            } else if ch.is_none_or(is_break) {
                let data: String = text[start..end].iter().collect();
                self.write(&data);
                if ch.is_none() {
                    self.write_line_break();
                }
                start = end;
            }
            if let Some(c) = ch {
                breaks = is_break(c);
            }
            end += 1;
        }
    }

    fn write_plain(&mut self, text: &[char], split: bool) {
        if self.root_context {
            self.open_ended = true;
        }
        if text.is_empty() {
            return;
        }
        if !self.whitespace {
            self.column += 1;
            self.write(" ");
        }
        self.whitespace = false;
        self.indention = false;
        let mut spaces = false;
        let mut breaks = false;
        let (mut start, mut end) = (0usize, 0usize);
        let n = text.len();
        while end <= n {
            let ch = text.get(end).copied();
            if spaces {
                if ch != Some(' ') {
                    if start + 1 == end && self.column >= BEST_WIDTH && split {
                        self.write_indent();
                        self.whitespace = false;
                        self.indention = false;
                    } else {
                        self.write_chunk(text, start, end);
                    }
                    start = end;
                }
            } else if breaks {
                if ch.is_none_or(|c| !is_break(c)) {
                    if text[start] == '\n' {
                        self.write_line_break();
                    }
                    for &br in &text[start..end] {
                        self.write_line_break_ch(br);
                    }
                    self.write_indent();
                    self.whitespace = false;
                    self.indention = false;
                    start = end;
                }
            } else if ch.is_none_or(|c| c == ' ' || is_break(c)) {
                let len = (end - start) as i64;
                if len + self.column > BEST_WIDTH
                    && self.indent.is_some()
                    && self.column > self.indent.unwrap_or(0)
                {
                    self.write_indent();
                }
                self.write_chunk(text, start, end);
                start = end;
            }
            if let Some(c) = ch {
                spaces = c == ' ';
                breaks = is_break(c);
            }
            end += 1;
        }
    }

    fn write_comment(&mut self, comment: &Ct, pre: bool) {
        let c = comment.borrow();
        let mut value = c.value.clone();
        if !pre && value.ends_with('\n') {
            value.pop();
        }
        let col = if c.value.starts_with('\n') {
            self.column
        } else {
            c.column
        };
        let mut nr_spaces = col - self.column;
        if self.column != 0 && !value.trim().is_empty() && nr_spaces < 1 && !value.starts_with('\n')
        {
            nr_spaces = 1;
        }
        let value = format!("{}{value}", " ".repeat(nr_spaces.max(0) as usize));
        drop(c);
        self.write(&value);
        if !pre {
            self.write_line_break();
        }
    }

    fn write_pre_comment(&mut self) -> Result<bool, Error> {
        let ev = self.ev().clone();
        let Some(c) = &ev.comment else {
            return Ok(false);
        };
        let comments = match get(c, 1) {
            Slot::None => return Ok(false),
            Slot::Toks(l) => l,
            Slot::Tok(_) => {
                return Err(Error::Python(
                    "TypeError: 'CommentToken' object is not iterable".into(),
                ))
            }
        };
        let start_event = matches!(ev.k, EK::MappingStart | EK::SequenceStart);
        let list: Vec<Ct> = comments.borrow().clone();
        for comment in list {
            if start_event && comment.borrow().pre_done {
                continue;
            }
            if self.column != 0 {
                self.write_line_break();
            }
            self.write_comment(&comment, true);
            if start_event {
                comment.borrow_mut().pre_done = true;
            }
        }
        Ok(true)
    }

    fn write_post_comment(&mut self) -> Result<bool, Error> {
        match self.ev().comment_at(0) {
            Slot::None => Ok(false),
            Slot::Tok(c) => {
                self.write_comment(&c, false);
                Ok(true)
            }
            Slot::Toks(_) => Err(Error::Python(
                "AttributeError: 'list' object has no attribute 'value'".into(),
            )),
        }
    }
}
