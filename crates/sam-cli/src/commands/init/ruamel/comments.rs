//! ruamel's comment plumbing, kept with Python's aliasing.
//!
//! ruamel moves comments around as Python lists that several owners (a token, the event
//! made from it, the composed node, a `CommentedMap`'s `ca`, the represented node) hold
//! by reference and mutate in place (`comment[0] = None`, `.append(end)`,
//! `nvc[0] = item_comment[2]`, `comment.column = indent - 1`, ...). The output depends on
//! those mutations, so they are mirrored with shared, interior-mutable values:
//!
//! * [`Ct`] is a `CommentToken` (value, column, `pre_done`);
//! * [`TokList`] is a Python list of comment tokens (a "pre" list, `ca.end`);
//! * [`CList`] is the comment list itself (`[post, pre]`, `[post, pre, end]`, the
//!   five-slot "empty value" variant, `ca.items[key]` with four slots, ...).

use std::cell::RefCell;
use std::rc::Rc;

#[derive(Debug)]
pub struct CommentToken {
    pub value: String,
    /// `start_mark.line` (scanner tokens only; inserted comments use 0).
    pub line: usize,
    /// `start_mark.column`; the emitter may set it to `indent - 1` (so `-1`).
    pub column: i64,
    /// The emitter's `pre_done` attribute (cleared by `reset()`).
    pub pre_done: bool,
    /// A plain Python `str` in the comment list, not a `CommentToken`: the comment after
    /// a block scalar indicator (`| # c`), which the scanner stores as text.
    pub raw: bool,
}

pub type Ct = Rc<RefCell<CommentToken>>;
pub type TokList = Rc<RefCell<Vec<Ct>>>;

pub fn ct(value: String, line: usize, column: i64) -> Ct {
    Rc::new(RefCell::new(CommentToken {
        value,
        line,
        column,
        pre_done: false,
        raw: false,
    }))
}

/// A plain `str` element (see [`CommentToken::raw`]).
pub fn raw_str(value: String) -> Ct {
    Rc::new(RefCell::new(CommentToken {
        value,
        line: 0,
        column: 0,
        pre_done: false,
        raw: true,
    }))
}

pub fn toklist(v: Vec<Ct>) -> TokList {
    Rc::new(RefCell::new(v))
}

/// One element of a comment list.
#[derive(Debug, Clone, Default)]
pub enum Slot {
    #[default]
    None,
    Tok(Ct),
    Toks(TokList),
}

impl Slot {
    /// Python truthiness.
    pub fn truthy(&self) -> bool {
        match self {
            Slot::None => false,
            Slot::Tok(_) => true,
            Slot::Toks(l) => !l.borrow().is_empty(),
        }
    }
    pub fn is_none(&self) -> bool {
        matches!(self, Slot::None)
    }
    pub fn tok(&self) -> Option<Ct> {
        match self {
            Slot::Tok(t) => Some(t.clone()),
            _ => None,
        }
    }
    pub fn toks(&self) -> Option<TokList> {
        match self {
            Slot::Toks(t) => Some(t.clone()),
            _ => None,
        }
    }
}

pub type CList = Rc<RefCell<Vec<Slot>>>;

pub fn clist(v: Vec<Slot>) -> CList {
    Rc::new(RefCell::new(v))
}

/// `comment[i]` (Python raises IndexError past the end; callers check lengths first).
pub fn get(c: &CList, i: usize) -> Slot {
    c.borrow().get(i).cloned().unwrap_or_default()
}

pub fn set(c: &CList, i: usize, v: Slot) {
    let mut b = c.borrow_mut();
    while b.len() <= i {
        b.push(Slot::None);
    }
    b[i] = v;
}

/// Python truthiness of an optional list (`if comment:`).
pub fn some(c: &Option<CList>) -> bool {
    c.as_ref().is_some_and(|c| !c.borrow().is_empty())
}

/// `comment[a:b]` (a new list).
pub fn slice(c: &CList, a: usize, b: Option<usize>) -> CList {
    let v = c.borrow();
    let b = b.unwrap_or(v.len()).min(v.len());
    clist(if a < b { v[a..b].to_vec() } else { Vec::new() })
}
