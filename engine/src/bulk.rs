//! Bulk changes kept as rules.
//!
//! `UPDATE member SET points = points + 10 WHERE league_id = 7` changes every
//! row of a league. Written row by row it costs as much as the league is big.
//! Here it is one rule: "under league 7, points + 10". Rows stay as they are
//! stored, and a row read gets the rules made since it was stored. Kept
//! totals and top lists are changed at once, by whoever makes the rule.
//!
//! `Rows` is the map of stored rows with its rules. Everything that reads a
//! row reads it through here, so no reader can see one without its rules.
//! A checkpoint writes the rules into the rows and forgets them: the page
//! file never holds one.

use crate::catalog::{Key, Row};
use crate::latch::Latch;
use crate::short::NumMap;
use crate::store::{picked, Base, Layered};
use crate::types::Value;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::ops::{Bound, RangeBounds};
use std::sync::Arc;

/// What a rule does to one stored value. Numbers are at the column's scale.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    Add(i128),
    Mul(i128),
    Set(Value),
}

/// How a rule's condition compares a stored value with a number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Is {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Is {
    pub const ALL: [Is; 6] = [Is::Eq, Is::Ne, Is::Lt, Is::Le, Is::Gt, Is::Ge];

    pub fn holds(self, o: Ordering) -> bool {
        match self {
            Is::Eq => o == Ordering::Equal,
            Is::Ne => o != Ordering::Equal,
            Is::Lt => o == Ordering::Less,
            Is::Le => o != Ordering::Greater,
            Is::Gt => o == Ordering::Greater,
            Is::Ge => o != Ordering::Less,
        }
    }
}

/// One bulk change, by the places of the values in the stored row.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Rule {
    /// Each place once. Every change reads the row as it was before the rule.
    pub sets: Vec<(usize, Change)>,
    /// All must hold, of the row as it was. NULL passes none.
    pub conds: Vec<(usize, Is, i128)>,
    /// ON UPDATE CURRENT_TIMESTAMP: given to a row that `sets` changed.
    pub stamps: Vec<(usize, Value)>,
}

/// A whole number or decimal, as the number stored.
pub fn number(v: &Value) -> Option<i128> {
    match v {
        Value::Int(n) => Some(*n as i128),
        Value::Dec { v, .. } => Some(*v),
        _ => None,
    }
}

/// `v` with another number in it, of the same kind and scale. None if it doesn't fit.
fn with_number(v: &Value, n: i128) -> Option<Value> {
    match v {
        Value::Int(_) => i64::try_from(n).ok().map(Value::Int),
        Value::Dec { s, .. } => Some(Value::Dec { v: n, s: *s }),
        _ => None,
    }
}

impl Change {
    /// What a value becomes, or None if it stays as it is. Err when the
    /// number is past what the engine counts in: the caller must have made
    /// sure of the column's range before it made the rule.
    pub fn of(&self, v: &Value) -> Result<Option<Value>, ()> {
        let new = match self {
            Change::Set(x) => return Ok((x != v).then(|| x.clone())),
            Change::Add(d) => number(v).map(|n| n.checked_add(*d)),
            Change::Mul(m) => number(v).map(|n| n.checked_mul(*m)),
        };
        let Some(new) = new else { return Ok(None) }; // NULL stays NULL
        let new = with_number(v, new.ok_or(())?).ok_or(())?;
        Ok((new != *v).then_some(new))
    }
}

impl Rule {
    pub fn passes(&self, row: &Row) -> bool {
        self.conds.iter().all(|(p, is, n)| number(&row[*p]).is_some_and(|x| is.holds(x.cmp(n))))
    }

    /// Change a row that is known to fit. Whether it changed.
    fn apply(&self, row: &mut Row) -> bool {
        if !self.passes(row) {
            return false;
        }
        let mut any = false;
        for (p, c) in &self.sets {
            if let Some(v) = c.of(&row[*p]).expect("a rule is made only when every row can take it") {
                row[*p] = v;
                any = true;
            }
        }
        if any {
            for (p, v) in &self.stamps {
                row[*p] = v.clone();
            }
        }
        any
    }
}

type Made = (u64, Arc<Rule>);

/// The rules of one table that aren't in its stored rows yet.
#[derive(Clone, Debug, Default)]
struct Ruled {
    /// By the key of the row whose rows they change, and in the order made.
    /// The empty key is the whole table.
    scopes: NumMap<Key, Vec<Made>>,
    /// The lengths of the keys in `scopes`.
    lens: Vec<usize>,
    /// Every rule in the order made, for the indexes that haven't seen them.
    log: Vec<(u64, Key, Arc<Rule>)>,
    /// Rows stored since the first rule: the last rule each already has.
    /// A row not here was stored before all of them.
    has: NumMap<Key, u64>,
    /// For each stored place, the last rule that may change it.
    last: NumMap<usize, u64>,
}

impl Ruled {
    /// The rules for the rows under `owner`, oldest first.
    fn over(&self, owner: &[(u32, u64)]) -> Vec<&Made> {
        let mut out: Vec<&Made> = Vec::new();
        let mut lists = 0;
        for n in self.lens.iter().filter(|n| **n <= owner.len()) {
            if let Some(l) = self.scopes.get(&owner[..*n]) {
                out.extend(l);
                lists += 1;
            }
        }
        if lists > 1 {
            out.sort_unstable_by_key(|(s, _)| *s);
        }
        out
    }
}

/// A table's stored rows and the rules over them, from `Rows::lift`.
#[derive(Debug)]
pub struct Lifted {
    tag: u32,
    rows: Vec<(Key, Row)>,
    ruled: Ruled,
}

/// The stored rows, and the rules over them.
#[derive(Debug, Default)]
pub struct Rows {
    map: Latch<Layered<Key, Row>>,
    /// The last rule made. Rules are numbered from 1, for as long as the database is open.
    seq: u64,
    tables: NumMap<u32, Ruled>,
}

/// A walk's memory of the rules over the owner it is at: rows come owner by
/// owner, so they are looked up once for each owner and not for each row.
#[derive(Default)]
struct Here<'a> {
    owner: Key,
    tag: Option<u32>,
    ruled: Option<&'a Ruled>,
    rules: Vec<&'a Made>,
}

impl<'a> Here<'a> {
    fn at(&mut self, rows: &'a Rows, k: &Key) {
        let (tag, owner) = (k[k.len() - 1].0, &k[..k.len() - 1]);
        if self.tag == Some(tag) && *self.owner == *owner {
            return;
        }
        self.tag = Some(tag);
        self.owner.clear();
        self.owner.extend_from_slice(owner);
        self.ruled = rows.tables.get(&tag);
        self.rules = self.ruled.map(|r| r.over(owner)).unwrap_or_default();
    }

    /// The rules this row hasn't got.
    fn due(&self, k: &Key) -> &[&'a Made] {
        let Some(r) = self.ruled.filter(|_| !self.rules.is_empty()) else { return &[] };
        let has = if r.has.is_empty() { 0 } else { r.has.get(k).copied().unwrap_or(0) };
        &self.rules[self.rules.partition_point(|(s, _)| *s <= has)..]
    }

    fn settle<'r>(&mut self, rows: &'a Rows, k: &Key, raw: Cow<'r, Row>) -> Cow<'r, Row> {
        self.at(rows, k);
        let due = self.due(k);
        if due.is_empty() {
            return raw;
        }
        let mut row = raw.into_owned();
        for (_, r) in due {
            r.apply(&mut row);
        }
        Cow::Owned(row)
    }
}

impl Rows {
    /// Whether any rule is waiting to be written into the rows.
    pub fn ruled(&self) -> bool {
        !self.tables.is_empty()
    }

    pub fn ruled_table(&self, tag: u32) -> bool {
        self.tables.contains_key(&tag)
    }

    pub fn ruled_tables(&self) -> Vec<u32> {
        let mut t: Vec<u32> = self.tables.keys().copied().collect();
        t.sort_unstable();
        t
    }

    /// The last rule made.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// How many rules one row can have waiting because of this place alone.
    pub fn rules_at(&self, tag: u32, scope: &Key) -> usize {
        self.tables.get(&tag).and_then(|r| r.scopes.get(scope)).map_or(0, |l| l.len())
    }

    /// The rules of a table made after `seq`, with the places they are over.
    pub fn since(&self, tag: u32, seq: u64) -> &[(u64, Key, Arc<Rule>)] {
        let Some(r) = self.tables.get(&tag) else { return &[] };
        &r.log[r.log.partition_point(|(s, ..)| *s <= seq)..]
    }

    /// The last rule of a table that may have changed the value at a place; 0 for none.
    pub fn last_touch(&self, tag: u32, place: usize) -> u64 {
        self.tables.get(&tag).and_then(|r| r.last.get(&place)).copied().unwrap_or(0)
    }

    /// The places a table's rules are over.
    pub fn places(&self, tag: u32) -> Vec<Key> {
        self.tables.get(&tag).map_or(Vec::new(), |r| r.scopes.keys().cloned().collect())
    }

    /// Make a rule over the rows of a table under one place. Whoever makes
    /// it has made sure that every row there can take it. Gives its number.
    pub fn rule(&mut self, tag: u32, scope: &Key, rule: Rule) -> u64 {
        self.seq += 1;
        let rule = Arc::new(rule);
        let r = self.tables.entry(tag).or_default();
        for p in rule.sets.iter().map(|(p, _)| *p).chain(rule.stamps.iter().map(|(p, _)| *p)) {
            r.last.insert(p, self.seq);
        }
        r.scopes.entry(scope.clone()).or_default().push((self.seq, rule.clone()));
        if !r.lens.contains(&scope.len()) {
            r.lens.push(scope.len());
        }
        r.log.push((self.seq, scope.clone(), rule));
        self.seq
    }

    /// Take back a rule. No stored row has it, and no index has seen it.
    pub fn unrule(&mut self, tag: u32, scope: &Key, seq: u64) {
        let Some(r) = self.tables.get_mut(&tag) else { return };
        r.log.retain(|(s, ..)| *s != seq);
        if let Some(l) = r.scopes.get_mut(scope) {
            l.retain(|(s, _)| *s != seq);
            if l.is_empty() {
                r.scopes.remove(scope);
            }
        }
        if r.scopes.is_empty() {
            self.tables.remove(&tag);
        }
    }

    /// A row as it was before the first of the rules `open` it is under, and
    /// the last rule it has like that. None if it is under none of them that
    /// it doesn't already have: then it is right as it is read.
    pub fn before(&self, k: &Key, open: &[u64]) -> Option<(Row, u64)> {
        let mut h = Here::default();
        h.at(self, k);
        let first = h.due(k).iter().map(|(s, _)| *s).find(|s| open.contains(s))?;
        Some((self.as_of(k, first - 1)?, first - 1))
    }

    /// Store a row from `before`.
    pub fn put_back(&mut self, k: &Key, row: Row, has: u64) {
        self.map.put(k, row);
        if let Some(r) = self.tables.get_mut(&k[k.len() - 1].0) {
            r.has.insert(k.clone(), has);
        }
    }

    /// Take a table's rules away with its rows as stored, to `lay` back later.
    pub fn lift(&mut self, tag: u32, keys: &[Key]) -> Option<Lifted> {
        let rows = keys.iter().filter_map(|k| Some((k.clone(), self.map.get(k)?.into_owned()))).collect();
        Some(Lifted { tag, rows, ruled: self.tables.remove(&tag)? })
    }

    pub fn lay(&mut self, l: Lifted) {
        for (k, row) in l.rows {
            self.map.put(&k, row);
        }
        self.tables.insert(l.tag, l.ruled);
    }

    /// The table's rules are all in its stored rows: forget them.
    pub fn forget(&mut self, tag: u32) {
        self.tables.remove(&tag);
    }

    /// The rules over one place are in its stored rows, and every index has
    /// seen every rule: forget those.
    pub fn forget_at(&mut self, tag: u32, scope: &Key) {
        let Some(r) = self.tables.get_mut(&tag) else { return };
        r.scopes.remove(scope);
        r.log.clear();
        if r.scopes.is_empty() {
            self.tables.remove(&tag);
        }
    }

    /// A row has every rule there is: `row` is it with them, or None if they left it as stored.
    pub fn store_settled(&mut self, k: Key, row: Option<Row>) {
        if let Some(row) = row {
            self.map.put(&k, row);
        }
        if let Some(r) = self.tables.get_mut(&k[k.len() - 1].0) {
            r.has.insert(k, self.seq);
        }
    }

    /// Show `f` each row of the range as it was once rule `seq` was made and
    /// as it is. `f` gives false to stop; false comes back if it did.
    pub fn for_each_since(&self, r: (Bound<Key>, Bound<Key>), seq: u64, f: &mut dyn FnMut(&Key, &Row, &Row) -> bool) -> bool {
        if self.tables.is_empty() {
            return self.map.for_each_in(r, &mut |k, v| f(k, v, v));
        }
        let (mut h, mut was, mut now) = (Here::default(), Row::new(), Row::new());
        self.map.for_each_in(r, &mut |k, v| {
            h.at(self, k);
            let due = h.due(k);
            if due.is_empty() {
                return f(k, v, v);
            }
            let (then, since) = due.split_at(due.partition_point(|(s, _)| *s <= seq));
            was.clone_from(v);
            for (_, r) in then {
                r.apply(&mut was);
            }
            if since.is_empty() {
                return f(k, &was, &was);
            }
            now.clone_from(&was);
            for (_, r) in since {
                r.apply(&mut now);
            }
            f(k, &was, &now)
        })
    }

    /// A row as it was once rule `seq` was made, if it was stored by then:
    /// what an index that has seen no later rule holds for it.
    pub fn as_of(&self, k: &Key, seq: u64) -> Option<Row> {
        let mut row = self.map.get(k)?.into_owned();
        let mut h = Here::default();
        h.at(self, k);
        for (_, r) in h.due(k).iter().take_while(|(s, _)| *s <= seq) {
            r.apply(&mut row);
        }
        Some(row)
    }

    fn settled<'r>(&self, k: &Key, raw: Cow<'r, Row>) -> Cow<'r, Row> {
        if self.tables.is_empty() {
            return raw;
        }
        Here::default().settle(self, k, raw)
    }

    // ---- As a map of rows, each with its rules ----

    /// `get` for a small write, while there are no rules.
    pub(crate) fn small_get(&self, k: &Key) -> Option<Row> {
        debug_assert!(self.tables.is_empty());
        self.map.find(k)
    }

    /// For a small read, while there are no rules: show `f` each row changed
    /// since the last checkpoint, from one key to another, where it lies. None
    /// for one taken out. Writers wait meanwhile. `f` gives false to stop.
    pub(crate) fn small_above(&self, r: (Bound<Key>, Bound<Key>), f: &mut dyn FnMut(&Key, Option<&Row>) -> bool) {
        debug_assert!(self.tables.is_empty());
        self.map.look(|m| m.each_above(r, f));
    }

    /// The same, for the rows as the last checkpoint left them. No one waits.
    pub(crate) fn small_below(&self, r: (Bound<&Key>, Bound<&Key>), f: &mut dyn FnMut(&Key, &Row) -> bool) {
        debug_assert!(self.tables.is_empty());
        if let Some(b) = self.map.below() {
            b.for_each_in(r.0, r.1, f);
        }
    }

    /// `get`, for what small writes and others both run.
    pub(crate) fn see(&self, k: &Key) -> Option<Cow<'_, Row>> {
        if crate::latch::small() {
            self.small_get(k).map(Cow::Owned)
        } else {
            self.get(k)
        }
    }

    /// For a small write, while there are no rules: a row that isn't there put in.
    pub(crate) fn small_new(&self, k: &Key, v: Row) {
        self.map.with(|m| m.insert_new(k.clone(), v));
    }

    /// A row that isn't there put in, while there are no rules, by one who has the database alone.
    pub(crate) fn put_new(&mut self, k: Key, v: Row) {
        debug_assert!(self.tables.is_empty());
        self.map.insert_new(k, v);
    }

    /// For a small write, while there are no rules: a row that is there taken out.
    pub(crate) fn small_gone(&self, k: &Key) {
        self.map.with(|m| m.remove_held(k.clone()));
    }

    /// `put` for a small write, while there are no rules.
    pub(crate) fn small_put(&self, k: &Key, v: Row) {
        debug_assert!(self.tables.is_empty());
        // The old row is freed once others may go on.
        let old = self.map.with(|m| m.put_there(k, v));
        drop(old);
    }

    pub fn get(&self, k: &Key) -> Option<Cow<'_, Row>> {
        self.map.get(k).map(|r| self.settled(k, r))
    }

    /// `get`, where only the values `f` keeps are wanted. While there are
    /// rules the whole row is read: a rule may look at any of its values.
    pub fn get_with(&self, k: &Key, f: &dyn Fn(&Row) -> Row) -> Option<Cow<'_, Row>> {
        if self.tables.is_empty() {
            return self.map.get_with(k, f);
        }
        self.get(k)
    }

    /// See `Base::each_of`: each row with its rules.
    pub fn each_of(&self, keys: &[Key], f: &mut dyn FnMut(usize, &Row)) {
        if self.tables.is_empty() {
            return self.map.each_of(keys, f);
        }
        let mut find = self.finder();
        for (i, k) in keys.iter().enumerate() {
            find(k, &mut |v| f(i, v));
        }
    }

    /// See `Base::finder`: the row with its rules.
    pub fn finder(&self) -> crate::store::Finder<'_, Key, Row> {
        let mut find = self.map.finder();
        if self.tables.is_empty() {
            return find;
        }
        let mut h = Here::default();
        Box::new(move |k, f| {
            h.at(self, k);
            let due = h.due(k);
            find(k, &mut |v| {
                if due.is_empty() {
                    return f(v);
                }
                let mut row = v.clone();
                for (_, r) in due {
                    r.apply(&mut row);
                }
                f(&row)
            })
        })
    }

    /// Store a row as it now is: the rules there are have nothing to do with it.
    pub fn insert(&mut self, k: Key, v: Row) -> Option<Row> {
        self.put(&k, v)
    }

    pub fn put(&mut self, k: &Key, v: Row) -> Option<Row> {
        let tag = k[k.len() - 1].0;
        if !self.tables.contains_key(&tag) {
            return self.map.put(k, v);
        }
        let old = self.get(k).map(Cow::into_owned);
        self.map.put(k, v);
        self.tables.get_mut(&tag).expect("just seen").has.insert(k.clone(), self.seq);
        old
    }

    pub fn remove(&mut self, k: &Key) -> Option<Row> {
        let tag = k[k.len() - 1].0;
        if !self.tables.contains_key(&tag) {
            return self.map.remove(k);
        }
        let old = self.get(k).map(Cow::into_owned);
        self.map.remove(k);
        self.tables.get_mut(&tag).expect("just seen").has.remove(k);
        old
    }

    pub fn range<'a, R: RangeBounds<Key>>(&'a self, r: R) -> Box<dyn Iterator<Item = (Cow<'a, Key>, Cow<'a, Row>)> + 'a> {
        let it = self.map.range(r);
        if self.tables.is_empty() {
            return Box::new(it);
        }
        let mut h = Here::default();
        Box::new(it.map(move |(k, v)| {
            let v = h.settle(self, &k, v);
            (k, v)
        }))
    }

    /// `range`, with `f` as in `get_with`.
    pub fn range_with<'a, R: RangeBounds<Key>>(&'a self, r: R, f: &'a dyn Fn(&Row) -> Row) -> Box<dyn Iterator<Item = (Cow<'a, Key>, Cow<'a, Row>)> + 'a> {
        if self.tables.is_empty() {
            return Box::new(self.map.range_with(r, f));
        }
        self.range(r)
    }

    /// Show each row of the range to `f`, as `Layered::for_each_in` does.
    pub fn for_each_in<R: RangeBounds<Key>>(&self, r: R, f: &mut dyn FnMut(&Key, &Row) -> bool) -> bool {
        if self.tables.is_empty() {
            return self.map.for_each_in(r, f);
        }
        let (mut h, mut spare) = (Here::default(), Row::new());
        self.map.for_each_in(r, &mut |k, v| {
            h.at(self, k);
            let due = h.due(k);
            if due.is_empty() {
                return f(k, v);
            }
            spare.clone_from(v);
            for (_, r) in due {
                r.apply(&mut spare);
            }
            f(k, &spare)
        })
    }

    pub fn iter(&self) -> Box<dyn Iterator<Item = (Cow<'_, Key>, Cow<'_, Row>)> + '_> {
        self.range::<(Bound<Key>, Bound<Key>)>((Bound::Unbounded, Bound::Unbounded))
    }

    pub fn keys(&self) -> impl Iterator<Item = Cow<'_, Key>> {
        self.map.keys()
    }

    pub fn len(&self) -> u64 {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Entries changed in memory, a rule counting as one.
    pub fn changed(&self) -> usize {
        self.map.changed() + self.tables.values().map(|r| r.scopes.values().map(|l| l.len()).sum::<usize>()).sum::<usize>()
    }

    pub fn has_base(&self) -> bool {
        self.map.has_base()
    }

    /// Write the rows to a page file with their rules in them. `over` is
    /// where the rules lie: ranges of keys, in order and apart, each from its
    /// first key up to its second.
    pub fn save(&self, w: &mut crate::pages::PageWriter, over: &[(Key, Key)]) -> std::io::Result<()> {
        let due = |lo: Option<&Key>, hi: Option<&Key>| {
            let at = lo.map_or(0, |lo| over.partition_point(|(_, end)| end <= lo));
            over.get(at).is_some_and(|(start, _)| hi.is_none_or(|hi| start < hi))
        };
        let mut h = Here::default();
        w.run_over("rows", &self.map, &due, &mut |k, v| match h.settle(self, k, Cow::Borrowed(v)) {
            Cow::Owned(row) => Some(row),
            Cow::Borrowed(_) => None,
        })
    }

    /// Put the rows on what `save` wrote, which has every rule in it.
    pub fn rebase(&mut self, base: Box<dyn Base<Key, Row>>) {
        self.tables.clear();
        self.map.rebase(base);
    }
}

/// Rows put aside with their rules while a checkpoint writes them: what is
/// read from them has every rule in it.
struct Under(Arc<Rows>);

impl Base<Key, Row> for Under {
    fn get(&self, k: &Key) -> Option<Row> {
        self.0.get(k).map(Cow::into_owned)
    }
    fn range<'a>(&'a self, lo: Bound<&Key>, hi: Bound<&Key>) -> Box<dyn Iterator<Item = (Key, Row)> + 'a> {
        Box::new(self.0.range((lo.cloned(), hi.cloned())).map(|(k, v)| (k.into_owned(), v.into_owned())))
    }
    fn last_in(&self, lo: Bound<&Key>, hi: Bound<&Key>) -> Option<(Key, Row)> {
        let (k, v) = self.0.map.last_in((lo.cloned(), hi.cloned()))?;
        let v = self.0.settled(&k, v).into_owned();
        Some((k.into_owned(), v))
    }
    fn get_with(&self, k: &Key, f: &dyn Fn(&Row) -> Row) -> Option<Row> {
        self.0.get_with(k, f).map(|v| picked(v, f))
    }
    fn range_with<'a>(&'a self, lo: Bound<&Key>, hi: Bound<&Key>, f: &'a dyn Fn(&Row) -> Row) -> Box<dyn Iterator<Item = (Key, Row)> + 'a> {
        Box::new(self.0.range_with((lo.cloned(), hi.cloned()), f).map(move |(k, v)| (k.into_owned(), picked(v, f))))
    }
    fn finder<'a>(&'a self) -> crate::store::Finder<'a, Key, Row> {
        self.0.finder()
    }
    fn each_of(&self, keys: &[Key], f: &mut dyn FnMut(usize, &Row)) {
        self.0.each_of(keys, f)
    }
    fn for_each_in(&self, lo: Bound<&Key>, hi: Bound<&Key>, f: &mut dyn FnMut(&Key, &Row) -> bool) -> bool {
        self.0.for_each_in((lo.cloned(), hi.cloned()), f)
    }
    fn len(&self) -> u64 {
        self.0.len()
    }
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}

impl Rows {
    /// The rows as they are now with their rules, for someone to read while
    /// these go on (`Layered::share`).
    pub fn share(&mut self) -> Rows {
        Rows { map: self.map.share().into(), seq: self.seq, tables: self.tables.clone() }
    }

    /// `Layered::fold`. Rows are moved as they are stored: which rules each has stays beside them.
    pub fn fold(&mut self, budget: &mut usize) -> bool {
        self.map.fold(budget)
    }

    /// Rows stored since the first rule over them: what `share` has to copy.
    pub fn marked(&self) -> usize {
        self.tables.values().map(|r| r.has.len()).sum()
    }

    /// Put the rows and their rules aside, and go on with none of either over
    /// them. Every index must have seen every rule. Rules go on being numbered
    /// from where they were.
    pub fn freeze(&mut self) -> Arc<Rows> {
        let seq = self.seq;
        let mut aside = std::mem::take(self);
        aside.map.put_aside();
        let aside = Arc::new(aside);
        self.seq = seq;
        self.map.set_base(Box::new(Under(aside.clone())));
        aside
    }

    pub fn stands_on(&self) -> Option<usize> {
        self.map.base_any()?.downcast_ref::<Under>().map(|u| Arc::as_ptr(&u.0) as usize)
    }

    /// As `Layered::land`: what `save` wrote of the rows put aside has their rules in it.
    pub fn land(&mut self, base: Box<dyn Base<Key, Row>>) {
        self.map.land(base);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(n: i64, m: i64) -> Row {
        vec![Value::Int(n), Value::Int(m)]
    }

    fn key(a: u64, b: u64) -> Key {
        vec![(1, a), (2, b)].into()
    }

    fn add(p: usize, d: i128) -> Rule {
        Rule { sets: vec![(p, Change::Add(d))], ..Default::default() }
    }

    /// Every way of reading gives the same row.
    fn all_ways(r: &Rows, k: &Key) -> Row {
        let one = r.get(k).unwrap().into_owned();
        let blank = |x: &Row| x.clone();
        assert_eq!(r.get_with(k, &blank).unwrap().into_owned(), one);
        let find = |it: Box<dyn Iterator<Item = (Cow<'_, Key>, Cow<'_, Row>)> + '_>| it.filter(|(x, _)| **x == *k).map(|(_, v)| v.into_owned()).next().unwrap();
        assert_eq!(find(r.iter()), one);
        assert_eq!(find(r.range_with(.., &blank)), one);
        let mut seen = None;
        r.for_each_in(.., &mut |x, v| {
            if x == k {
                seen = Some(v.clone());
            }
            true
        });
        assert_eq!(seen.unwrap(), one);
        // One finder for every key there is, so what it remembers of the last is there.
        let mut find = r.finder();
        for (x, v) in r.iter() {
            let mut seen = None;
            assert!(find(&x, &mut |v| seen = Some(v.clone())) && seen.as_ref() == Some(&*v), "{x:?}");
        }
        one
    }

    #[test]
    fn a_row_gets_the_rules_made_after_it_was_stored_and_no_others() {
        let mut r = Rows::default();
        for a in 1..=2 {
            for b in 1..=2 {
                r.insert(key(a, a * 10 + b), row(1, 5));
            }
        }
        r.rule(2, &vec![(1, 1)].into(), add(0, 10));
        r.insert(key(1, 13), row(1, 5)); // stored after the first rule
        assert_eq!(r.put(&key(1, 12), row(100, 5)), Some(row(11, 5)), "the old row comes with its rules");
        r.rule(2, &vec![].into(), Rule { sets: vec![(0, Change::Mul(2))], ..Default::default() });
        r.rule(2, &vec![(1, 1)].into(), add(0, 1));
        assert_eq!(all_ways(&r, &key(1, 11)), row(23, 5)); // (1 + 10) * 2 + 1, in that order
        assert_eq!(all_ways(&r, &key(1, 12)), row(201, 5));
        assert_eq!(all_ways(&r, &key(1, 13)), row(3, 5));
        assert_eq!(all_ways(&r, &key(2, 21)), row(2, 5));
        assert_eq!(r.remove(&key(1, 11)), Some(row(23, 5)));
        r.insert(key(1, 11), row(7, 7));
        assert_eq!(all_ways(&r, &key(1, 11)), row(7, 7));
    }

    #[test]
    fn as_of_stops_at_a_rule() {
        let mut r = Rows::default();
        r.insert(key(1, 1), row(1, 0));
        let a = r.rule(2, &vec![].into(), add(0, 1));
        let b = r.rule(2, &vec![(1, 1)].into(), add(0, 10));
        assert_eq!([0, a, b].map(|s| r.as_of(&key(1, 1), s).unwrap()), [row(1, 0), row(2, 0), row(12, 0)]);
        r.put(&key(1, 1), row(50, 0));
        assert_eq!(r.as_of(&key(1, 1), 0).unwrap(), row(50, 0), "a row stored later has nothing to go back to");
        r.unrule(2, &vec![(1, 1)].into(), b);
        r.unrule(2, &vec![].into(), a);
        assert!(!r.ruled());
    }

    #[test]
    fn conditions_and_stamps_read_the_row_as_it_was() {
        let mut r = Rows::default();
        r.insert(key(1, 1), row(5, 0));
        r.insert(key(1, 2), row(4, 0));
        r.insert(key(1, 3), vec![Value::Null, Value::Int(0)]);
        r.rule(2, &vec![].into(), Rule { sets: vec![(0, Change::Add(-5))], conds: vec![(0, Is::Ge, 5)], stamps: vec![(1, Value::Int(9))] });
        assert_eq!(all_ways(&r, &key(1, 1)), row(0, 9));
        assert_eq!(all_ways(&r, &key(1, 2)), row(4, 0));
        assert_eq!(all_ways(&r, &key(1, 3)), vec![Value::Null, Value::Int(0)]);
        // A change that leaves the value as it was gives no stamp.
        r.rule(2, &vec![].into(), Rule { sets: vec![(0, Change::Set(Value::Int(4)))], conds: vec![], stamps: vec![(1, Value::Int(8))] });
        assert_eq!(all_ways(&r, &key(1, 1)), row(4, 8));
        assert_eq!(all_ways(&r, &key(1, 2)), row(4, 0));
    }

    /// Rows put aside give their rules by every way of reading; new rules
    /// go over them.
    #[test]
    fn rows_put_aside_have_their_rules() {
        let mut r = Rows::default();
        for b in 1..5 {
            r.insert(key(1, b), row(b as i64, 0));
        }
        r.rule(2, &vec![(1, 1)].into(), add(0, 10));
        let aside = r.freeze();
        assert_eq!((r.ruled(), r.seq(), r.stands_on()), (false, 1, Some(Arc::as_ptr(&aside) as usize)));
        assert_eq!(all_ways(&r, &key(1, 4)), row(14, 0));
        assert_eq!(r.map.last_in(..).unwrap().1.into_owned(), row(14, 0));
        assert_eq!(r.rule(2, &vec![(1, 1)].into(), add(0, 100)), 2);
        assert_eq!(all_ways(&r, &key(1, 4)), row(114, 0));
        assert_eq!(all_ways(&aside, &key(1, 4)), row(14, 0));
    }
}
