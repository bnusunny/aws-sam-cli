//! `ruamel.yaml.parser.RoundTripParser` (and, through the scanner's PyYAML mode, PyYAML's
//! `Parser` for the sanity check).

use super::comments::{clist, get, set, CList, Slot};
use super::scanner::{move_old_comment, Mark, Scanner, Token, K};
use super::{Error, Tag};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvK {
    StreamStart,
    StreamEnd,
    DocumentStart,
    DocumentEnd,
    Scalar,
    SequenceStart,
    SequenceEnd,
    MappingStart,
    MappingEnd,
    Alias,
}

#[derive(Debug, Clone)]
pub struct Event {
    pub k: EvK,
    pub comment: Option<CList>,
    pub tag: Option<Tag>,
    /// Scalars: `(plain, quoted)` implicit flags; collections use `.0`.
    pub implicit: (bool, bool),
    pub value: String,
    pub style: Option<char>,
    pub flow_style: Option<bool>,
    /// Node anchor, or the alias name of an `Alias` event.
    pub anchor: Option<String>,
}

impl Event {
    /// The marks are kept in the signature for parity with ruamel; nothing downstream
    /// reads them.
    fn new(k: EvK, _start: Mark, _end: Mark) -> Event {
        Event {
            k,
            comment: None,
            tag: None,
            implicit: (false, false),
            value: String::new(),
            style: None,
            flow_style: None,
            anchor: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum St {
    StreamStart,
    ImplicitDocumentStart,
    DocumentStart,
    DocumentEnd,
    DocumentContent,
    BlockNode,
    BlockSequenceFirstEntry,
    BlockSequenceEntry,
    IndentlessSequenceEntry,
    BlockMappingFirstKey,
    BlockMappingKey,
    BlockMappingValue,
    FlowSequenceFirstEntry,
    FlowSequenceEntry,
    FlowSequenceEntryMappingKey,
    FlowSequenceEntryMappingValue,
    FlowSequenceEntryMappingEnd,
    FlowMappingFirstKey,
    FlowMappingKey,
    FlowMappingValue,
    FlowMappingEmptyValue,
    Done,
}

pub struct Parser {
    pub scanner: Scanner,
    pyyaml: bool,
    current: Option<Event>,
    states: Vec<St>,
    marks: Vec<Mark>,
    state: St,
    /// `tag_handles` of the current document (`DEFAULT_TAGS` plus its `%TAG`s).
    tag_handles: Vec<(String, String)>,
    /// What `process_directives` leaves on the loader for the dump: `YAML.version`
    /// and `YAML.tags` (the `%TAG` handles, in directive order).
    pub version: Option<(String, String)>,
    pub tags: Vec<(String, String)>,
}

fn default_tags() -> Vec<(String, String)> {
    vec![
        ("!".into(), "!".into()),
        ("!!".into(), "tag:yaml.org,2002:".into()),
    ]
}

fn perr(context: &str, problem: String, m: Mark) -> Error {
    Error::Parser(format!(
        "{context}: {problem} (line {}, column {})",
        m.line + 1,
        m.column + 1
    ))
}

impl Parser {
    pub fn new(text: &str, pyyaml: bool) -> Result<Parser, Error> {
        Ok(Parser {
            scanner: Scanner::new(text, pyyaml)?,
            pyyaml,
            current: None,
            states: Vec::new(),
            marks: Vec::new(),
            state: St::StreamStart,
            tag_handles: default_tags(),
            version: None,
            tags: Vec::new(),
        })
    }

    pub fn check_event(&mut self, k: EvK) -> Result<bool, Error> {
        Ok(self.peek_event()?.is_some_and(|e| e.k == k))
    }

    pub fn peek_event(&mut self) -> Result<Option<&Event>, Error> {
        if self.current.is_none() && self.state != St::Done {
            self.current = Some(self.step()?);
        }
        Ok(self.current.as_ref())
    }

    pub fn get_event(&mut self) -> Result<Event, Error> {
        if self.current.is_none() && self.state != St::Done {
            self.current = Some(self.step()?);
        }
        self.current
            .take()
            .ok_or_else(|| Error::Parser("unexpected end of event stream".into()))
    }

    fn step(&mut self) -> Result<Event, Error> {
        match self.state {
            St::StreamStart => self.parse_stream_start(),
            St::ImplicitDocumentStart => self.parse_implicit_document_start(),
            St::DocumentStart => self.parse_document_start(),
            St::DocumentEnd => self.parse_document_end(),
            St::DocumentContent => self.parse_document_content(),
            St::BlockNode => self.parse_node(true, false),
            St::BlockSequenceFirstEntry => {
                let t = self.scanner.get_token()?;
                self.marks.push(t.start);
                self.parse_block_sequence_entry()
            }
            St::BlockSequenceEntry => self.parse_block_sequence_entry(),
            St::IndentlessSequenceEntry => self.parse_indentless_sequence_entry(),
            St::BlockMappingFirstKey => {
                let t = self.scanner.get_token()?;
                self.marks.push(t.start);
                self.parse_block_mapping_key()
            }
            St::BlockMappingKey => self.parse_block_mapping_key(),
            St::BlockMappingValue => self.parse_block_mapping_value(),
            St::FlowSequenceFirstEntry => {
                let t = self.scanner.get_token()?;
                self.marks.push(t.start);
                self.parse_flow_sequence_entry(true)
            }
            St::FlowSequenceEntry => self.parse_flow_sequence_entry(false),
            St::FlowSequenceEntryMappingKey => self.parse_flow_sequence_entry_mapping_key(),
            St::FlowSequenceEntryMappingValue => self.parse_flow_sequence_entry_mapping_value(),
            St::FlowSequenceEntryMappingEnd => {
                self.state = St::FlowSequenceEntry;
                let m = self.scanner.peek_token()?.start;
                Ok(Event::new(EvK::MappingEnd, m, m))
            }
            St::FlowMappingFirstKey => {
                let t = self.scanner.get_token()?;
                self.marks.push(t.start);
                self.parse_flow_mapping_key(true)
            }
            St::FlowMappingKey => self.parse_flow_mapping_key(false),
            St::FlowMappingValue => self.parse_flow_mapping_value(),
            St::FlowMappingEmptyValue => {
                self.state = St::FlowMappingKey;
                let m = self.scanner.peek_token()?.start;
                Ok(empty_scalar(m, None))
            }
            St::Done => Err(Error::Parser("no more events".into())),
        }
    }

    /// `Tag(handle, suffix, handles=self.tag_handles)`.
    fn make_tag(&self, t: &Token) -> Tag {
        let prefix = t.handle.as_ref().and_then(|h| {
            self.tag_handles
                .iter()
                .find(|(k, _)| k == h)
                .map(|(_, p)| p.clone())
        });
        Tag {
            handle: t.handle.clone(),
            suffix: t.value.clone(),
            prefix,
        }
    }

    fn pop_state(&mut self) -> St {
        self.states.pop().unwrap_or(St::Done)
    }

    /// `RoundTripParser.move_token_comment(token, empty=...)`.
    fn move_token_comment(&mut self, token: &mut Token, empty: bool) -> Result<(), Error> {
        if self.pyyaml {
            return Ok(());
        }
        let nt = self.scanner.peek_token()?;
        move_old_comment(token, nt, empty)
    }

    fn parse_stream_start(&mut self) -> Result<Event, Error> {
        let mut t = self.scanner.get_token()?;
        self.move_token_comment(&mut t, false)?;
        self.state = St::ImplicitDocumentStart;
        Ok(Event::new(EvK::StreamStart, t.start, t.end))
    }

    fn parse_implicit_document_start(&mut self) -> Result<Event, Error> {
        if !self
            .scanner
            .check_token(&[K::Directive, K::DocumentStart, K::StreamEnd])?
        {
            self.tag_handles = default_tags();
            let m = self.scanner.peek_token()?.start;
            self.states.push(St::DocumentEnd);
            self.state = St::BlockNode;
            Ok(Event::new(EvK::DocumentStart, m, m))
        } else {
            self.parse_document_start()
        }
    }

    fn parse_document_start(&mut self) -> Result<Event, Error> {
        while self.scanner.check_token(&[K::DocumentEnd])? {
            self.scanner.get_token()?;
        }
        if !self.scanner.check_token(&[K::StreamEnd])? {
            self.process_directives()?;
            if !self.scanner.check_token(&[K::DocumentStart])? {
                let t = self.scanner.peek_token()?;
                return Err(perr(
                    "",
                    format!("expected '<document start>', but found {:?}", t.k.id()),
                    t.start,
                ));
            }
            let t = self.scanner.get_token()?;
            let mut e = Event::new(EvK::DocumentStart, t.start, t.end);
            e.comment = t.comment;
            self.states.push(St::DocumentEnd);
            self.state = St::DocumentContent;
            return Ok(e);
        }
        let t = self.scanner.get_token()?;
        let mut e = Event::new(EvK::StreamEnd, t.start, t.end);
        e.comment = t.comment;
        self.state = St::Done;
        Ok(e)
    }

    fn process_directives(&mut self) -> Result<(), Error> {
        let mut yaml_version: Option<(String, String)> = None;
        let mut handles: Vec<(String, String)> = Vec::new();
        while self.scanner.check_token(&[K::Directive])? {
            let t = self.scanner.get_token()?;
            match (t.value.as_str(), t.directive) {
                ("YAML", Some((major, minor))) => {
                    if yaml_version.is_some() {
                        return Err(perr("", "found duplicate YAML directive".into(), t.start));
                    }
                    if major != "1" {
                        return Err(perr(
                            "",
                            "found incompatible YAML document (version 1.* is required)".into(),
                            t.start,
                        ));
                    }
                    yaml_version = Some((major, minor));
                }
                ("TAG", Some((handle, prefix))) => {
                    if handles.iter().any(|(h, _)| *h == handle) {
                        return Err(perr(
                            "",
                            format!("duplicate tag handle {handle:?}"),
                            t.start,
                        ));
                    }
                    handles.push((handle, prefix));
                }
                _ => {}
            }
        }
        if !self.pyyaml {
            // the loader keeps them for the dump (`self.loader.version = yaml_version`),
            // whose setter asserts the minor version
            if let Some((_, minor)) = &yaml_version {
                if minor != "1" && minor != "2" {
                    return Err(Error::Python(format!(
                        "AssertionError: version minor part can only be 2 or 1, got (1, {minor})"
                    )));
                }
            }
            self.version = yaml_version;
            for (h, p) in &handles {
                match self.tags.iter_mut().find(|(k, _)| k == h) {
                    Some(e) => e.1 = p.clone(),
                    None => self.tags.push((h.clone(), p.clone())),
                }
            }
        }
        for (k, v) in default_tags() {
            if !handles.iter().any(|(h, _)| *h == k) {
                handles.push((k, v));
            }
        }
        self.tag_handles = handles;
        Ok(())
    }

    fn parse_document_end(&mut self) -> Result<Event, Error> {
        let m = self.scanner.peek_token()?.start;
        let mut explicit = false;
        if self.scanner.check_token(&[K::DocumentEnd])? {
            let t = self.scanner.get_token()?;
            let pt = self.scanner.peek_token()?;
            if pt.k != K::StreamEnd && t.end.line == pt.start.line {
                return Err(perr(
                    "",
                    format!(
                        "found non-comment content after document end marker, {:?}",
                        pt.k.id()
                    ),
                    pt.start,
                ));
            }
            explicit = true;
        }
        // YAML 1.2: an explicit end can be followed by an implicit document
        self.state = if explicit && !self.pyyaml && self.scanner.processing_version() != (1, 1) {
            St::ImplicitDocumentStart
        } else {
            St::DocumentStart
        };
        Ok(Event::new(EvK::DocumentEnd, m, m))
    }

    fn parse_document_content(&mut self) -> Result<Event, Error> {
        if self.scanner.check_token(&[
            K::Directive,
            K::DocumentStart,
            K::DocumentEnd,
            K::StreamEnd,
        ])? {
            let m = self.scanner.peek_token()?.start;
            self.state = self.pop_state();
            return Ok(empty_scalar(m, None));
        }
        self.parse_node(true, false)
    }

    fn parse_node(&mut self, block: bool, indentless_sequence: bool) -> Result<Event, Error> {
        if self.scanner.check_token(&[K::Alias])? {
            let t = self.scanner.get_token()?;
            let mut e = Event::new(EvK::Alias, t.start, t.end);
            e.anchor = Some(t.value);
            self.state = self.pop_state();
            return Ok(e);
        }
        let mut anchor: Option<String> = None;
        let mut tag: Option<Tag> = None;
        let mut start_mark: Option<Mark> = None;
        let mut end_mark: Option<Mark> = None;
        let mut tag_mark: Option<Mark> = None;
        if self.scanner.check_token(&[K::Anchor])? {
            let mut t = self.scanner.get_token()?;
            self.move_token_comment(&mut t, false)?;
            start_mark = Some(t.start);
            end_mark = Some(t.end);
            anchor = Some(t.value.clone());
            if self.scanner.check_token(&[K::Tag])? {
                let t = self.scanner.get_token()?;
                tag_mark = Some(t.start);
                end_mark = Some(t.end);
                tag = Some(self.make_tag(&t));
            }
        } else if self.scanner.check_token(&[K::Tag])? {
            let mut t = self.scanner.get_token()?;
            match self.move_token_comment(&mut t, false) {
                Err(Error::NotImplemented(_)) | Ok(()) => {}
                Err(e) => return Err(e),
            }
            start_mark = Some(t.start);
            tag_mark = Some(t.start);
            end_mark = Some(t.end);
            tag = Some(self.make_tag(&t));
            if self.scanner.check_token(&[K::Anchor])? {
                let t = self.scanner.get_token()?;
                start_mark = Some(t.start);
                tag_mark = Some(t.start);
                end_mark = Some(t.end);
                anchor = Some(t.value.clone());
            }
        }
        if let Some(t) = &tag {
            if t.handle.is_some() && t.prefix.is_none() {
                return Err(perr(
                    "while parsing a node",
                    format!(
                        "found undefined tag handle {:?}",
                        t.handle.as_deref().unwrap_or("")
                    ),
                    tag_mark.unwrap_or_default(),
                ));
            }
        }
        let start_mark = match start_mark {
            Some(m) => m,
            None => {
                let m = self.scanner.peek_token()?.start;
                end_mark = Some(m);
                m
            }
        };
        let mut end_mark = end_mark.unwrap_or(start_mark);
        let implicit = tag.as_ref().is_none_or(|t| t.trval() == "!");
        if indentless_sequence && self.scanner.check_token(&[K::BlockEntry])? {
            let pyyaml = self.pyyaml;
            let pt = self.scanner.peek_token()?;
            let mut comment = None;
            if !pyyaml {
                if let Some(pc) = pt.comment.clone() {
                    let c0 = get(&pc, 0);
                    let c1 = get(&pc, 1);
                    if c0.truthy() {
                        comment = Some(clist(vec![
                            c0,
                            Slot::Toks(super::comments::toklist(Vec::new())),
                        ]));
                        set(&pc, 0, Slot::None);
                    } else if c0.is_none() && c1.truthy() {
                        comment = Some(clist(vec![Slot::None, c1]));
                        set(&pc, 1, Slot::None);
                    }
                }
            }
            end_mark = pt.end;
            let mut e = Event::new(EvK::SequenceStart, start_mark, end_mark);
            e.tag = tag;
            e.anchor = anchor;
            e.implicit = (implicit, false);
            e.flow_style = Some(false);
            e.comment = comment;
            self.state = St::IndentlessSequenceEntry;
            return Ok(e);
        }
        if self.scanner.check_token(&[K::Scalar])? {
            let t = self.scanner.get_token()?;
            end_mark = t.end;
            let tstr = tag.as_ref().map(|t| t.trval());
            let dimplicit = if (t.plain && tag.is_none()) || tstr.as_deref() == Some("!") {
                (true, false)
            } else if tag.is_none() {
                (false, true)
            } else {
                (false, false)
            };
            let mut e = Event::new(EvK::Scalar, start_mark, end_mark);
            e.tag = tag;
            e.anchor = anchor.clone();
            e.implicit = dimplicit;
            e.value = t.value;
            e.style = t.style;
            e.comment = t.comment;
            self.state = self.pop_state();
            return Ok(e);
        }
        if self.scanner.check_token(&[K::FlowSequenceStart])? {
            let pt = self.scanner.peek_token()?;
            let mut e = Event::new(EvK::SequenceStart, start_mark, pt.end);
            e.tag = tag;
            e.anchor = anchor.clone();
            e.implicit = (implicit, false);
            e.flow_style = Some(true);
            e.comment = pt.comment.clone();
            self.state = St::FlowSequenceFirstEntry;
            return Ok(e);
        }
        if self.scanner.check_token(&[K::FlowMappingStart])? {
            let pt = self.scanner.peek_token()?;
            let mut e = Event::new(EvK::MappingStart, start_mark, pt.end);
            e.tag = tag;
            e.anchor = anchor.clone();
            e.implicit = (implicit, false);
            e.flow_style = Some(true);
            e.comment = pt.comment.clone();
            self.state = St::FlowMappingFirstKey;
            return Ok(e);
        }
        if block && self.scanner.check_token(&[K::BlockSequenceStart])? {
            let pt = self.scanner.peek_token()?;
            let end = pt.start;
            let mut comment = pt.comment.clone();
            if comment.as_ref().is_none_or(|c| get(c, 1).is_none()) {
                comment = pt.split_old_comment();
            }
            let mut e = Event::new(EvK::SequenceStart, start_mark, end);
            e.tag = tag;
            e.anchor = anchor.clone();
            e.implicit = (implicit, false);
            e.flow_style = Some(false);
            e.comment = comment;
            self.state = St::BlockSequenceFirstEntry;
            return Ok(e);
        }
        if block && self.scanner.check_token(&[K::BlockMappingStart])? {
            let pt = self.scanner.peek_token()?;
            let mut e = Event::new(EvK::MappingStart, start_mark, pt.start);
            e.tag = tag;
            e.anchor = anchor.clone();
            e.implicit = (implicit, false);
            e.flow_style = Some(false);
            e.comment = pt.comment.clone();
            self.state = St::BlockMappingFirstKey;
            return Ok(e);
        }
        if tag.is_some() || anchor.is_some() {
            // empty scalars are allowed even if a tag or an anchor is specified
            let mut e = Event::new(EvK::Scalar, start_mark, end_mark);
            e.tag = tag;
            e.anchor = anchor.clone();
            e.implicit = (implicit, false);
            self.state = self.pop_state();
            return Ok(e);
        }
        let t = self.scanner.peek_token()?;
        Err(perr(
            &format!(
                "while parsing a {} node",
                if block { "block" } else { "flow" }
            ),
            format!("expected the node content, but found {:?}", t.k.id()),
            t.start,
        ))
    }

    fn parse_block_sequence_entry(&mut self) -> Result<Event, Error> {
        if self.scanner.check_token(&[K::BlockEntry])? {
            let mut t = self.scanner.get_token()?;
            self.move_token_comment(&mut t, false)?;
            if !self.scanner.check_token(&[K::BlockEntry, K::BlockEnd])? {
                self.states.push(St::BlockSequenceEntry);
                return self.parse_node(true, false);
            }
            self.state = St::BlockSequenceEntry;
            return Ok(empty_scalar(t.end, None));
        }
        if !self.scanner.check_token(&[K::BlockEnd])? {
            let t = self.scanner.peek_token()?;
            return Err(perr(
                "while parsing a block collection",
                format!("expected <block end>, but found {:?}", t.k.id()),
                t.start,
            ));
        }
        let t = self.scanner.get_token()?;
        let mut e = Event::new(EvK::SequenceEnd, t.start, t.end);
        e.comment = t.comment;
        self.state = self.pop_state();
        self.marks.pop();
        Ok(e)
    }

    fn parse_indentless_sequence_entry(&mut self) -> Result<Event, Error> {
        if self.scanner.check_token(&[K::BlockEntry])? {
            let mut t = self.scanner.get_token()?;
            self.move_token_comment(&mut t, false)?;
            if !self
                .scanner
                .check_token(&[K::BlockEntry, K::Key, K::Value, K::BlockEnd])?
            {
                self.states.push(St::IndentlessSequenceEntry);
                return self.parse_node(true, false);
            }
            self.state = St::IndentlessSequenceEntry;
            return Ok(empty_scalar(t.end, None));
        }
        let t = self.scanner.peek_token()?;
        let mut e = Event::new(EvK::SequenceEnd, t.start, t.start);
        e.comment = t.comment.clone();
        self.state = self.pop_state();
        Ok(e)
    }

    fn parse_block_mapping_key(&mut self) -> Result<Event, Error> {
        if self.scanner.check_token(&[K::Key])? {
            let mut t = self.scanner.get_token()?;
            self.move_token_comment(&mut t, false)?;
            if !self.scanner.check_token(&[K::Key, K::Value, K::BlockEnd])? {
                self.states.push(St::BlockMappingValue);
                return self.parse_node(true, true);
            }
            self.state = St::BlockMappingValue;
            return Ok(empty_scalar(t.end, None));
        }
        if !self.pyyaml && self.scanner.check_token(&[K::Value])? {
            self.state = St::BlockMappingValue;
            let m = self.scanner.peek_token()?.start;
            return Ok(empty_scalar(m, None));
        }
        if !self.scanner.check_token(&[K::BlockEnd])? {
            let t = self.scanner.peek_token()?;
            return Err(perr(
                "while parsing a block mapping",
                format!("expected <block end>, but found {:?}", t.k.id()),
                t.start,
            ));
        }
        let mut t = self.scanner.get_token()?;
        self.move_token_comment(&mut t, false)?;
        let mut e = Event::new(EvK::MappingEnd, t.start, t.end);
        e.comment = t.comment;
        self.state = self.pop_state();
        self.marks.pop();
        Ok(e)
    }

    fn parse_block_mapping_value(&mut self) -> Result<Event, Error> {
        if self.scanner.check_token(&[K::Value])? {
            let mut t = self.scanner.get_token()?;
            if self.scanner.check_token(&[K::Value])? {
                self.move_token_comment(&mut t, false)?;
            } else if !self.scanner.check_token(&[K::Key])? {
                self.move_token_comment(&mut t, true)?;
            }
            if !self.scanner.check_token(&[K::Key, K::Value, K::BlockEnd])? {
                self.states.push(St::BlockMappingKey);
                return self.parse_node(true, true);
            }
            self.state = St::BlockMappingKey;
            let mut comment = t.comment.clone();
            let mut mark = t.end;
            if comment.is_none() {
                let pt = self.scanner.peek_token()?;
                mark = pt.end;
                comment = pt.comment.clone();
                if let Some(c) = comment.clone().filter(|c| !c.borrow().is_empty()) {
                    pt.comment = Some(clist(vec![Slot::None, get(&c, 1)]));
                    comment = Some(clist(vec![get(&c, 0), Slot::None]));
                }
            }
            return Ok(empty_scalar(mark, comment));
        }
        self.state = St::BlockMappingKey;
        let m = self.scanner.peek_token()?.start;
        Ok(empty_scalar(m, None))
    }

    fn parse_flow_sequence_entry(&mut self, first: bool) -> Result<Event, Error> {
        if !self.scanner.check_token(&[K::FlowSequenceEnd])? {
            if !first {
                if self.scanner.check_token(&[K::FlowEntry])? {
                    self.scanner.get_token()?;
                } else {
                    let t = self.scanner.peek_token()?;
                    return Err(perr(
                        "while parsing a flow sequence",
                        format!("expected ',' or ']', but got {:?}", t.k.id()),
                        t.start,
                    ));
                }
            }
            if self.scanner.check_token(&[K::Key])? {
                let t = self.scanner.peek_token()?;
                let mut e = Event::new(EvK::MappingStart, t.start, t.end);
                e.implicit = (true, false);
                e.flow_style = Some(true);
                self.state = St::FlowSequenceEntryMappingKey;
                return Ok(e);
            } else if !self.scanner.check_token(&[K::FlowSequenceEnd])? {
                self.states.push(St::FlowSequenceEntry);
                return self.parse_node(false, false);
            }
        }
        let t = self.scanner.get_token()?;
        let mut e = Event::new(EvK::SequenceEnd, t.start, t.end);
        e.comment = t.comment;
        self.state = self.pop_state();
        self.marks.pop();
        Ok(e)
    }

    fn parse_flow_sequence_entry_mapping_key(&mut self) -> Result<Event, Error> {
        let t = self.scanner.get_token()?;
        if !self
            .scanner
            .check_token(&[K::Value, K::FlowEntry, K::FlowSequenceEnd])?
        {
            self.states.push(St::FlowSequenceEntryMappingValue);
            return self.parse_node(false, false);
        }
        self.state = St::FlowSequenceEntryMappingValue;
        Ok(empty_scalar(t.end, None))
    }

    fn parse_flow_sequence_entry_mapping_value(&mut self) -> Result<Event, Error> {
        if self.scanner.check_token(&[K::Value])? {
            let t = self.scanner.get_token()?;
            if !self
                .scanner
                .check_token(&[K::FlowEntry, K::FlowSequenceEnd])?
            {
                self.states.push(St::FlowSequenceEntryMappingEnd);
                return self.parse_node(false, false);
            }
            self.state = St::FlowSequenceEntryMappingEnd;
            return Ok(empty_scalar(t.end, None));
        }
        self.state = St::FlowSequenceEntryMappingEnd;
        let m = self.scanner.peek_token()?.start;
        Ok(empty_scalar(m, None))
    }

    fn parse_flow_mapping_key(&mut self, first: bool) -> Result<Event, Error> {
        if !self.scanner.check_token(&[K::FlowMappingEnd])? {
            if !first {
                if self.scanner.check_token(&[K::FlowEntry])? {
                    self.scanner.get_token()?;
                } else {
                    let t = self.scanner.peek_token()?;
                    return Err(perr(
                        "while parsing a flow mapping",
                        format!("expected ',' or '}}', but got {:?}", t.k.id()),
                        t.start,
                    ));
                }
            }
            if self.scanner.check_token(&[K::Key])? {
                let t = self.scanner.get_token()?;
                if !self
                    .scanner
                    .check_token(&[K::Value, K::FlowEntry, K::FlowMappingEnd])?
                {
                    self.states.push(St::FlowMappingValue);
                    return self.parse_node(false, false);
                }
                self.state = St::FlowMappingValue;
                return Ok(empty_scalar(t.end, None));
            } else if !self.pyyaml && self.scanner.check_token(&[K::Value])? {
                self.state = St::FlowMappingValue;
                let m = self.scanner.peek_token()?.end;
                return Ok(empty_scalar(m, None));
            } else if !self.scanner.check_token(&[K::FlowMappingEnd])? {
                self.states.push(St::FlowMappingEmptyValue);
                return self.parse_node(false, false);
            }
        }
        let t = self.scanner.get_token()?;
        let mut e = Event::new(EvK::MappingEnd, t.start, t.end);
        e.comment = t.comment;
        self.state = self.pop_state();
        self.marks.pop();
        Ok(e)
    }

    fn parse_flow_mapping_value(&mut self) -> Result<Event, Error> {
        if self.scanner.check_token(&[K::Value])? {
            let t = self.scanner.get_token()?;
            if !self
                .scanner
                .check_token(&[K::FlowEntry, K::FlowMappingEnd])?
            {
                self.states.push(St::FlowMappingKey);
                return self.parse_node(false, false);
            }
            self.state = St::FlowMappingKey;
            return Ok(empty_scalar(t.end, None));
        }
        self.state = St::FlowMappingKey;
        let m = self.scanner.peek_token()?.start;
        Ok(empty_scalar(m, None))
    }
}

fn empty_scalar(m: Mark, comment: Option<CList>) -> Event {
    let mut e = Event::new(EvK::Scalar, m, m);
    e.implicit = (true, false);
    e.comment = comment;
    e
}
