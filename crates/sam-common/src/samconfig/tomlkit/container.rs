//! The parse-time container rules of tomlkit 0.15.1 (`container.py`: `append`,
//! `_raw_append`, `_handle_dotted_key`, `_validate_table_candidate`,
//! `_validate_out_of_order_table`, `OutOfOrderTableProxy`; `items.py`:
//! `Table.is_super_table`, `Table.append` / `raw_append`; MIT, see `NOTICE`).
//!
//! Only the structure the rules look at is kept: which keys hold tables, arrays of
//! tables, or plain values, and the super-table / AoT-element / dotted flags. The
//! errors are tomlkit's `str(exc)` (`Key "x" already exists.`, `Redefinition of an
//! existing table`); the parser adds the position where upstream wraps them in a
//! `ParseError`.
// shortcut: `_replace_at`'s reordering of a dotted key turned into a header (#513/#524)
// and the proxy that `Table.is_super_table` builds through `__getitem__` are not
// modelled; no samconfig.toml shape seen so far depends on them.

use std::collections::HashMap;

type R<T = ()> = Result<T, String>;

/// A key as stored in a container body (`SingleKey`; `dotted` is `_dotted`).
#[derive(Clone, Debug)]
pub(super) struct K {
    pub name: String,
    pub dotted: bool,
}

impl K {
    pub fn new(name: &str) -> Self {
        K {
            name: name.to_owned(),
            dotted: false,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum Item {
    /// A scalar, an array, or an inline table (none of them a `Table`).
    Value,
    Table(Tbl),
    Aot(Vec<Tbl>),
    /// `Null()`, left where `_replace_at` removed a fragment.
    Null,
}

#[derive(Clone, Debug)]
pub(super) struct Tbl {
    pub c: C,
    pub aot_elem: bool,
    /// `is_super_table` given at construction (`None`: computed).
    pub sup: Option<bool>,
}

impl Tbl {
    pub fn new(aot_elem: bool, sup: Option<bool>) -> Self {
        Tbl {
            c: C::default(),
            aot_elem,
            sup,
        }
    }

    /// `Table.is_super_table`.
    fn is_super(&self) -> bool {
        if let Some(s) = self.sup {
            return s;
        }
        if self.c.map.is_empty() {
            return false;
        }
        self.c.map.values().all(|idx| match idx {
            Idx::Many(_) => false,
            Idx::One(i) => {
                let (k, v) = &self.c.body[*i];
                matches!(v, Item::Table(_) | Item::Aot(_)) && !k.as_ref().is_some_and(|k| k.dotted)
            }
        })
    }

    /// `Table.raw_append(key, item)` (`validate=False`, then `self._value[key]`, which
    /// builds the out-of-order proxy).
    pub fn raw_append(&mut self, parts: &[String], item: Item) -> R {
        self.c.append_kv(parts, item, false)?;
        self.c.touch(&parts[0])
    }

    /// `Table.append(key, item)`.
    fn append(&mut self, k: K, item: Item) -> R {
        let name = k.name.clone();
        self.c.append(k, item, true)?;
        self.c.touch(&name)
    }
}

#[derive(Clone, Debug)]
enum Idx {
    One(usize),
    Many(Vec<usize>),
}

impl Idx {
    fn last(&self) -> usize {
        match self {
            Idx::One(i) => *i,
            Idx::Many(v) => *v.last().expect("non-empty"),
        }
    }
}

/// `Container(parsed=True)`.
#[derive(Clone, Debug, Default)]
pub(super) struct C {
    map: HashMap<String, Idx>,
    body: Vec<(Option<K>, Item)>,
    table_keys: Vec<String>,
    /// `_out_of_order_keys`, in insertion order.
    ooo: Vec<String>,
    validation_cache: HashMap<String, (usize, C)>,
}

fn already(name: &str) -> String {
    format!("Key \"{name}\" already exists.")
}

const REDEFINITION: &str = "Redefinition of an existing table";

impl C {
    /// `append(key, item)` for a parsed key: a dotted key goes through
    /// `_handle_dotted_key`.
    pub fn append_kv(&mut self, parts: &[String], item: Item, validate: bool) -> R {
        if parts.len() > 1 {
            return self.handle_dotted_key(parts, item);
        }
        self.append(K::new(&parts[0]), item, validate)
    }

    fn handle_dotted_key(&mut self, parts: &[String], item: Item) -> R {
        if matches!(item, Item::Table(_) | Item::Aot(_)) {
            return Err("Can't add a table to a dotted key".into());
        }
        // Built inside out: each table is fresh, so the appends upstream makes before
        // filling it cannot conflict.
        let n = parts.len();
        let mut inner = Tbl::new(false, Some(true));
        inner.append(K::new(&parts[n - 1]), item)?;
        for p in parts[1..n - 1].iter().rev() {
            let mut t = Tbl::new(false, Some(true));
            t.append(
                K {
                    name: p.clone(),
                    dotted: true,
                },
                Item::Table(inner),
            )?;
            inner = t;
        }
        self.append(
            K {
                name: parts[0].clone(),
                dotted: true,
            },
            Item::Table(inner),
            true,
        )
    }

    /// `key in self`: for an out-of-order key the proxy is built (and may raise) unless
    /// the validation cache covers every fragment.
    fn contains(&self, name: &str) -> R<bool> {
        match self.map.get(name) {
            None => Ok(false),
            Some(Idx::One(_)) => Ok(true),
            Some(Idx::Many(idx)) => {
                let validated = self.validation_cache.get(name).map_or(0, |c| c.0);
                if validated != idx.len() {
                    self.proxy(idx)?;
                }
                Ok(true)
            }
        }
    }

    /// `self._value[key]` after a table append: builds the proxy of an out-of-order key.
    fn touch(&self, name: &str) -> R {
        match self.map.get(name) {
            Some(Idx::Many(idx)) => self.proxy(idx),
            _ => Ok(()),
        }
    }

    /// `OutOfOrderTableProxy(self, idx)`.
    fn proxy(&self, idx: &[usize]) -> R {
        let mut internal = C::default();
        for &i in idx {
            if let Item::Table(t) = &self.body[i].1 {
                for (k, v) in &t.c.body {
                    let Some(k) = k else { continue };
                    if !internal.merge_aot_fragment(k, v) {
                        internal.raw_append(k.clone(), v.clone())?;
                    }
                }
            }
        }
        internal.validate_out_of_order_all()
    }

    /// `OutOfOrderTableProxy._merge_aot_fragment`: `true` when merged.
    fn merge_aot_fragment(&mut self, k: &K, v: &Item) -> bool {
        let Item::Aot(more) = v else { return false };
        let Some(Idx::One(i)) = self.map.get(&k.name) else {
            return false;
        };
        match &mut self.body[*i].1 {
            Item::Aot(existing) => {
                existing.extend(more.iter().cloned());
                true
            }
            _ => false,
        }
    }

    fn validate_out_of_order_all(&mut self) -> R {
        for k in self.ooo.clone() {
            self.validate_out_of_order(&k)?;
        }
        Ok(())
    }

    /// `_validate_out_of_order_table(key)` while parsing (resuming from the cache).
    fn validate_out_of_order(&mut self, name: &str) -> R {
        let Some(Idx::Many(idx)) = self.map.get(name).cloned() else {
            return Ok(());
        };
        let (mut validated, mut temp) = self
            .validation_cache
            .remove(name)
            .map_or((0, None), |(n, c)| (n, Some(c)));
        if validated > idx.len() {
            validated = 0;
            temp = None;
        }
        let temp = self.proxy_validate(&idx[validated..], temp)?;
        self.validation_cache
            .insert(name.to_owned(), (idx.len(), temp));
        Ok(())
    }

    /// `OutOfOrderTableProxy.validate`.
    fn proxy_validate(&self, indices: &[usize], temp: Option<C>) -> R<C> {
        let mut temp = temp.unwrap_or_default();
        for &i in indices {
            if let Item::Table(t) = &self.body[i].1 {
                for (k, v) in &t.c.body {
                    if let Some(k) = k {
                        temp.append(k.clone(), v.clone(), true)?;
                    }
                }
            }
        }
        temp.validate_out_of_order_all()?;
        Ok(temp)
    }

    /// `Container.append(key, item, validate)` for a single key.
    pub fn append(&mut self, k: K, item: Item, validate: bool) -> R {
        let mut item = item;
        if self.contains(&k.name)? {
            let idx = self.map[&k.name].clone();
            let last = idx.last();
            let (ck_dotted, ck_name) = {
                let ck = self.body[last].0.as_ref().expect("keyed");
                (ck.dotted, ck.name.clone())
            };
            match item {
                Item::Table(t) => {
                    if !matches!(self.body[last].1, Item::Table(_) | Item::Aot(_)) {
                        return Err(already(&k.name));
                    }
                    if t.aot_elem {
                        match &mut self.body[last].1 {
                            Item::Aot(v) => v.push(t),
                            Item::Table(cur) => {
                                let aot = Item::Aot(vec![cur.clone(), t]);
                                self.replace(&k.name, &idx, aot);
                            }
                            _ => unreachable!(),
                        }
                        return Ok(());
                    }
                    if let Item::Aot(v) = &mut self.body[last].1 {
                        if t.is_super() && !v.is_empty() {
                            let tail = v.last_mut().expect("non-empty");
                            for (kk, vv) in t.c.body {
                                if let Some(kk) = kk {
                                    tail.c.append(kk, vv, true)?;
                                }
                            }
                            return Ok(());
                        }
                        return Err(already(&k.name));
                    }
                    let Item::Table(cur) = &self.body[last].1 else {
                        unreachable!()
                    };
                    if cur.is_super() {
                        if t.is_super() {
                            if k.dotted || ck_dotted || self.table_keys.last() != Some(&ck_name) {
                                let name = k.name.clone();
                                self.raw_append(k, Item::Table(t))?;
                                if validate {
                                    self.validate_out_of_order(&name)?;
                                }
                                return Ok(());
                            }
                            let Item::Table(cur) = &mut self.body[last].1 else {
                                unreachable!()
                            };
                            for (kk, vv) in t.c.body {
                                if let Some(kk) = kk {
                                    cur.append(kk, vv)?;
                                }
                            }
                            return Ok(());
                        } else if ck_dotted {
                            return Err(REDEFINITION.into());
                        }
                        validate_table_candidate(cur, &t)?;
                    } else if !t.is_super() {
                        return Err(already(&k.name));
                    } else {
                        validate_table_candidate(cur, &t)?;
                    }
                    item = Item::Table(t);
                }
                Item::Aot(tables) => {
                    return match &mut self.body[last].1 {
                        Item::Aot(v) => {
                            v.extend(tables);
                            Ok(())
                        }
                        _ => Err(already(&k.name)),
                    };
                }
                _ => return Err(already(&k.name)),
            }
        }
        let name = k.name.clone();
        self.raw_append(k, item)?;
        if validate {
            self.validate_out_of_order(&name)?;
        }
        Ok(())
    }

    /// `_replace(key, key, value)`: the fragments after the first become `Null`.
    fn replace(&mut self, name: &str, idx: &Idx, value: Item) {
        self.validation_cache.clear();
        let first = match idx {
            Idx::One(i) => *i,
            Idx::Many(v) => {
                for &i in &v[1..] {
                    self.body[i] = (None, Item::Null);
                }
                v[0]
            }
        };
        self.body[first].1 = value;
        self.map.insert(name.to_owned(), Idx::One(first));
    }

    /// `_raw_append(key, item)`.
    fn raw_append(&mut self, k: K, item: Item) -> R {
        let n = self.body.len();
        match self.map.get_mut(&k.name) {
            Some(idx) => {
                if !matches!(self.body[idx.last()].1, Item::Table(_)) {
                    return Err(already(&k.name));
                }
                let mut all = match idx {
                    Idx::One(i) => vec![*i],
                    Idx::Many(v) => v.clone(),
                };
                all.push(n);
                *idx = Idx::Many(all);
                if !self.ooo.contains(&k.name) {
                    self.ooo.push(k.name.clone());
                }
            }
            None => {
                self.map.insert(k.name.clone(), Idx::One(n));
            }
        }
        if matches!(item, Item::Table(_)) {
            self.table_keys.push(k.name.clone());
        }
        self.body.push((Some(k), item));
        Ok(())
    }

    /// `validate_out_of_order_all` on the table a header just finished
    /// (`table.value._validate_out_of_order_table()`).
    pub fn finish(&mut self) -> R {
        self.validate_out_of_order_all()
    }
}

/// `_validate_table_candidate(current, candidate)`. Its two prefix checks for keys not
/// yet in `current` can never fire (a stored key is always a `SingleKey`), so only the
/// shared-key rules are kept.
fn validate_table_candidate(current: &Tbl, candidate: &Tbl) -> R {
    for (k, v) in &candidate.c.body {
        let Some(k) = k else { continue };
        let Some(idx) = current.c.map.get(&k.name) else {
            continue;
        };
        // `current.value.item(k)`: an out-of-order key is a proxy (neither Table nor AoT).
        let existing = match idx {
            Idx::One(i) => Some(&current.c.body[*i].1),
            Idx::Many(v) => {
                current.c.proxy(v)?;
                None
            }
        };
        let tabular = |i: Option<&Item>| matches!(i, Some(Item::Table(_) | Item::Aot(_)));
        if tabular(existing) != tabular(Some(v)) {
            return Err(already(&k.name));
        }
        if k.dotted {
            return Err(REDEFINITION.into());
        }
        if let (Some(Item::Table(e)), Item::Table(c)) = (existing, v) {
            if !e.is_super() && !c.is_super() {
                return Err(already(&k.name));
            }
            validate_table_candidate(e, c)?;
        }
    }
    Ok(())
}
