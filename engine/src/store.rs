//! An ordered map for the database's state: rows, ids, index entries and
//! kept totals. Entries changed since the last checkpoint are held in memory,
//! over an optional base of pages on disk. With no base it is a
//! sorted map in memory, as before.
//!
//! Reads give `Cow`: borrowed from memory, owned when read from a page.

use crate::latch::Latch;
use std::borrow::Cow;
use std::collections::btree_map;
use std::collections::BTreeMap;
use std::iter::Peekable;
use std::ops::{Bound, RangeBounds};
use std::sync::Arc;

/// What lies under the memory layer: entries saved at the last checkpoint.
pub trait Base<K, V>: Send + Sync {
    fn get(&self, k: &K) -> Option<V>;
    /// Entries in order from `lo` to `hi`.
    fn range<'a>(&'a self, lo: Bound<&K>, hi: Bound<&K>) -> Box<dyn Iterator<Item = (K, V)> + 'a>;
    /// The last entry in the range.
    fn last_in(&self, lo: Bound<&K>, hi: Bound<&K>) -> Option<(K, V)>;
    /// `get`, with `f` making the value given from the one held. For a reader
    /// that wants part of each value: a base that holds values in memory
    /// then copies only that part. `f` must keep what the reader will look at;
    /// a base may not call it and give the whole value.
    fn get_with(&self, k: &K, f: &dyn Fn(&V) -> V) -> Option<V> {
        let _ = f;
        self.get(k)
    }
    /// `range`, with `f` as in `get_with`.
    fn range_with<'a>(&'a self, lo: Bound<&K>, hi: Bound<&K>, f: &'a dyn Fn(&V) -> V) -> Box<dyn Iterator<Item = (K, V)> + 'a> {
        let _ = f;
        self.range(lo, hi)
    }
    /// Show each entry of the range to `f`, in order, where it lies: nothing
    /// is copied. `f` gives false to stop; false comes back if it did.
    fn for_each_in(&self, lo: Bound<&K>, hi: Bound<&K>, f: &mut dyn FnMut(&K, &V) -> bool) -> bool {
        for (k, v) in self.range(lo, hi) {
            if !f(&k, &v) {
                return false;
            }
        }
        true
    }
    /// Something to look up many keys with, best in order. It shows the value
    /// where it lies, and says whether there is one.
    fn finder<'a>(&'a self) -> Finder<'a, K, V> {
        Box::new(move |k, f| self.get(k).inspect(|v| f(v)).is_some())
    }
    /// Look many keys up: `f` is shown the value of each that is there, with
    /// the key's place in `keys`, in no order that can be relied on.
    fn each_of(&self, keys: &[K], f: &mut dyn FnMut(usize, &V)) {
        let mut find = self.finder();
        for (i, k) in keys.iter().enumerate() {
            find(k, &mut |v| f(i, v));
        }
    }
    fn len(&self) -> u64;
    /// The base as itself, for a checkpoint that keeps the blocks of a page
    /// file that didn't change. A base held in memory gives None.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }
    /// The same, to change what was put aside once no one else reads it.
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        None
    }
}

/// See `Base::finder`.
pub type Finder<'a, K, V> = Box<dyn FnMut(&K, &mut dyn FnMut(&V)) -> bool + 'a>;

pub struct Layered<K, V> {
    /// Changes over the base: Some is a value, None takes one away.
    mem: BTreeMap<K, Option<V>>,
    base: Option<Arc<dyn Base<K, V>>>,
    len: u64,
}

impl<K: Ord + Clone, V: Clone> Default for Layered<K, V> {
    fn default() -> Self {
        Layered { mem: BTreeMap::new(), base: None, len: 0 }
    }
}

impl<K: Ord + Clone + std::fmt::Debug, V: Clone + std::fmt::Debug> std::fmt::Debug for Layered<K, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<K: Ord + Clone, V: Clone + PartialEq> PartialEq for Layered<K, V> {
    fn eq(&self, o: &Self) -> bool {
        self.len == o.len && self.iter().zip(o.iter()).all(|(a, b)| a.0 == b.0 && a.1 == b.1)
    }
}

impl<K: Ord + Clone, V: Clone> Clone for Layered<K, V> {
    /// A copy in memory: the base's entries are read into it.
    fn clone(&self) -> Self {
        let mut out = Layered::default();
        for (k, v) in self.iter() {
            out.mem.insert(k.into_owned(), Some(v.into_owned()));
        }
        out.len = out.mem.len() as u64;
        out
    }
}

impl<K: Ord + Clone, V: Clone> Layered<K, V> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, k: &K) -> Option<Cow<'_, V>> {
        match self.mem.get(k) {
            Some(Some(v)) => Some(Cow::Borrowed(v)),
            Some(None) => None,
            None => self.base.as_ref().and_then(|b| b.get(k)).map(Cow::Owned),
        }
    }

    /// `get`, where a value from the base is made by `f` (see `Base::get_with`).
    /// A value from memory is lent whole.
    pub fn get_with(&self, k: &K, f: &dyn Fn(&V) -> V) -> Option<Cow<'_, V>> {
        match self.mem.get(k) {
            Some(Some(v)) => Some(Cow::Borrowed(v)),
            Some(None) => None,
            None => self.base.as_ref().and_then(|b| b.get_with(k, f)).map(Cow::Owned),
        }
    }

    /// Show each entry memory has in the range to `f`, in order: None for one
    /// taken out of the base. `f` gives false to stop.
    pub fn each_above(&self, r: (Bound<K>, Bound<K>), f: &mut dyn FnMut(&K, Option<&V>) -> bool) {
        let _ = self.mem.range(r).all(|(k, v)| f(k, v.as_ref()));
    }

    /// See `Base::each_of`.
    pub fn each_of(&self, keys: &[K], f: &mut dyn FnMut(usize, &V)) {
        let Some(base) = &self.base else {
            return keys.iter().enumerate().for_each(|(i, k)| if let Some(Some(v)) = self.mem.get(k) { f(i, v) });
        };
        if self.mem.is_empty() {
            return base.each_of(keys, f);
        }
        let (mut below, mut at) = (Vec::with_capacity(keys.len()), Vec::with_capacity(keys.len()));
        for (i, k) in keys.iter().enumerate() {
            match self.mem.get(k) {
                Some(v) => if let Some(v) = v { f(i, v) },
                None => {
                    below.push(k.clone());
                    at.push(i);
                }
            }
        }
        base.each_of(&below, &mut |i, v| f(at[i], v));
    }

    /// See `Base::finder`.
    pub fn finder(&self) -> Finder<'_, K, V> {
        let mut below = self.base.as_ref().map(|b| b.finder());
        Box::new(move |k, f| match self.mem.get(k) {
            Some(v) => v.as_ref().inspect(|v| f(v)).is_some(),
            None => below.as_mut().is_some_and(|b| b(k, f)),
        })
    }

    pub fn contains_key(&self, k: &K) -> bool {
        self.get(k).is_some()
    }

    pub fn insert(&mut self, k: K, v: V) -> Option<V> {
        // Memory's entry stands over the base's, so the base is asked only
        // when memory has none.
        let old = match self.mem.entry(k) {
            btree_map::Entry::Occupied(mut e) => e.insert(Some(v)),
            btree_map::Entry::Vacant(e) => {
                let old = self.base.as_ref().and_then(|b| b.get(e.key()));
                e.insert(Some(v));
                old
            }
        };
        if old.is_none() {
            self.len += 1;
        }
        old
    }

    /// `insert`, where the key is copied only if memory doesn't have it.
    pub fn put(&mut self, k: &K, v: V) -> Option<V> {
        match self.mem.get_mut(k) {
            Some(e) => {
                let old = e.replace(v);
                if old.is_none() {
                    self.len += 1;
                }
                old
            }
            None => self.insert(k.clone(), v),
        }
    }

    /// `put` for a key that is there. The value it had is given only if memory
    /// has it: what is below isn't read.
    pub fn put_there(&mut self, k: &K, v: V) -> Option<V> {
        match self.mem.get_mut(k) {
            Some(e) => {
                debug_assert!(e.is_some(), "a key changed as there was taken out");
                e.replace(v)
            }
            None => {
                debug_assert!(self.get(k).is_some(), "a key changed as there isn't");
                self.mem.insert(k.clone(), Some(v));
                None
            }
        }
    }

    pub fn remove(&mut self, k: &K) -> Option<V> {
        let old = match self.base {
            None => self.mem.remove(k).flatten(),
            Some(_) => {
                let old = self.get(k).map(Cow::into_owned);
                if old.is_some() {
                    self.mem.insert(k.clone(), None);
                }
                old
            }
        };
        if old.is_some() {
            self.len -= 1;
        }
        old
    }

    /// Put in a key that isn't there. What is below isn't read to see: the
    /// caller must know. An index entry holds its row's id, and a row has one
    /// entry in an index, so whoever changes an index does. Reading the block
    /// each entry falls in made loading a table many times slower once its
    /// index was larger than the cache.
    pub fn insert_new(&mut self, k: K, v: V) {
        debug_assert!(self.get(&k).is_none(), "a key put in as new is there");
        if self.mem.insert(k, Some(v)).flatten().is_none() {
            self.len += 1;
        }
    }

    /// One held in memory, of entries sorted by key.
    pub fn sorted(all: Vec<(K, Option<V>)>) -> Self {
        debug_assert!(all.windows(2).all(|w| w[0].0 < w[1].0));
        Layered { len: all.len() as u64, mem: all.into_iter().collect(), base: None }
    }

    /// Take out a key that is there, as `insert_new` puts one in.
    pub fn remove_held(&mut self, k: K) {
        debug_assert!(self.get(&k).is_some(), "a key taken out as held isn't there");
        let gone = match self.base {
            None => self.mem.remove(&k).flatten().is_none(),
            Some(_) => matches!(self.mem.insert(k, None), Some(None)),
        };
        if !gone {
            self.len -= 1;
        }
    }

    /// Change the value at `k` in place, or put `make()` there first.
    pub fn update<T>(&mut self, k: &K, make: impl FnOnce() -> V, f: impl FnOnce(&mut V) -> T) -> T {
        if let Some(Some(v)) = self.mem.get_mut(k) {
            return f(v);
        }
        let mut v = self.get(k).map(Cow::into_owned).unwrap_or_else(make);
        let out = f(&mut v);
        self.insert(k.clone(), v);
        out
    }

    pub fn range<R: RangeBounds<K>>(&self, r: R) -> Iter<'_, K, V> {
        let lo = r.start_bound().cloned();
        let hi = r.end_bound().cloned();
        let mem = self.mem.range((lo.clone(), hi.clone())).peekable();
        let base = self.base.as_ref().map(|b| b.range(lo.as_ref(), hi.as_ref()).peekable());
        Iter { mem, base }
    }

    /// `range`, where values from the base are made by `f` (see `Base::get_with`).
    pub fn range_with<'a, R: RangeBounds<K>>(&'a self, r: R, f: &'a dyn Fn(&V) -> V) -> Iter<'a, K, V> {
        let lo = r.start_bound().cloned();
        let hi = r.end_bound().cloned();
        let mem = self.mem.range((lo.clone(), hi.clone())).peekable();
        let base = self.base.as_ref().map(|b| b.range_with(lo.as_ref(), hi.as_ref(), f).peekable());
        Iter { mem, base }
    }

    /// Show each entry of the range to `f`, in order, memory's over the
    /// base's, where it lies. `f` gives false to stop; false comes back if it did.
    pub fn for_each_in<R: RangeBounds<K>>(&self, r: R, f: &mut dyn FnMut(&K, &V) -> bool) -> bool {
        let lo = r.start_bound().cloned();
        let hi = r.end_bound().cloned();
        let mut mem = self.mem.range((lo.clone(), hi.clone())).peekable();
        let Some(base) = &self.base else {
            return mem.all(|(k, v)| f(k, v.as_ref().expect("memory alone holds no removals")));
        };
        let mut stopped = false;
        base.for_each_in(lo.as_ref(), hi.as_ref(), &mut |bk, bv| {
            // Memory's entries below this one, then this one unless memory has it too.
            while let Some(&(mk, mv)) = mem.peek() {
                match mk.cmp(bk) {
                    std::cmp::Ordering::Greater => break,
                    o => {
                        mem.next();
                        if let Some(v) = mv {
                            if !f(mk, v) {
                                stopped = true;
                                return false;
                            }
                        }
                        if o == std::cmp::Ordering::Equal {
                            return true;
                        }
                    }
                }
            }
            if !f(bk, bv) {
                stopped = true;
                return false;
            }
            true
        });
        if stopped {
            return false;
        }
        for (k, v) in mem {
            if let Some(v) = v {
                if !f(k, v) {
                    return false;
                }
            }
        }
        true
    }

    pub fn iter(&self) -> Iter<'_, K, V> {
        self.range::<(Bound<K>, Bound<K>)>((Bound::Unbounded, Bound::Unbounded))
    }

    pub fn keys(&self) -> impl Iterator<Item = Cow<'_, K>> {
        self.iter().map(|(k, _)| k)
    }

    pub fn values(&self) -> impl Iterator<Item = Cow<'_, V>> {
        self.iter().map(|(_, v)| v)
    }

    /// The last entry in a range.
    pub fn last_in<R: RangeBounds<K>>(&self, r: R) -> Option<(Cow<'_, K>, Cow<'_, V>)> {
        let lo = r.start_bound().cloned();
        let hi = r.end_bound().cloned();
        let Some(base) = &self.base else {
            return self.mem.range((lo, hi)).next_back().and_then(|(k, v)| v.as_ref().map(|v| (Cow::Borrowed(k), Cow::Borrowed(v))));
        };
        // From the top down: memory's last entry if it is at or above the
        // base's. A removal mark there is passed over; the base is asked again
        // only where the mark is over its own last entry. When the base's
        // entry is higher, memory holds nothing between it and the bound, so
        // the base's entry stands.
        let mut b = base.last_in(lo.as_ref(), hi.as_ref());
        for (mk, mv) in self.mem.range((lo.clone(), hi)).rev() {
            match &b {
                Some((bk, _)) if mk < bk => break,
                _ => {}
            }
            if let Some(v) = mv {
                return Some((Cow::Borrowed(mk), Cow::Borrowed(v)));
            }
            if b.as_ref().is_some_and(|(bk, _)| bk == mk) {
                b = base.last_in(lo.as_ref(), Bound::Excluded(mk));
            }
        }
        b.map(|(k, v)| (Cow::Owned(k), Cow::Owned(v)))
    }

    /// A map in memory of entries already in order, each key once.
    pub fn from_sorted(entries: Vec<(K, V)>) -> Self {
        let len = entries.len() as u64;
        let mem: BTreeMap<K, Option<V>> = entries.into_iter().map(|(k, v)| (k, Some(v))).collect();
        assert_eq!(mem.len() as u64, len, "a key given twice");
        Layered { mem, base: None, len }
    }

    /// Put a base under the memory layer, which must be empty.
    pub fn set_base(&mut self, base: Box<dyn Base<K, V>>) {
        assert!(self.mem.is_empty(), "a base goes under an empty layer");
        self.len = base.len();
        self.base = Some(base.into());
    }

    /// Put a new base under the map and drop the changes held in memory: the
    /// base must hold everything the map held, as a checkpoint's run does.
    pub fn rebase(&mut self, base: Box<dyn Base<K, V>>) {
        self.mem.clear();
        self.len = base.len();
        self.base = Some(base.into());
    }

    /// The changes since the base was set: what a checkpoint writes.
    pub fn changes(&self) -> impl Iterator<Item = (&K, &Option<V>)> {
        self.mem.iter()
    }

    pub fn changed(&self) -> usize {
        self.mem.len()
    }

    pub fn has_base(&self) -> bool {
        self.base.is_some()
    }

    /// The base under the map, as itself: see `Base::as_any`.
    pub fn base_any(&self) -> Option<&dyn std::any::Any> {
        self.base.as_ref()?.as_any()
    }
}

/// For small writes and the reads beside them. The base may take long to look
/// at, and none of them changes it: they have the map only for what is in
/// memory, and go to the base with no one waiting for them.
impl<K: Ord + Clone + 'static, V: Clone + 'static> Latch<Layered<K, V>> {
    /// What lies under the map.
    pub fn below(&self) -> Option<&dyn Base<K, V>> {
        let p = self.look(|m| m.base.as_ref().map(Arc::as_ptr));
        // Only whoever has the map to itself, through `&mut Latch`, puts
        // another base in its place or changes this one: what small writes do
        // in `with` is to memory's entries. So it stays as long as `self` is lent.
        p.map(|p| unsafe { &*p })
    }

    /// `Layered::get`.
    pub fn find(&self, k: &K) -> Option<V> {
        match self.look(|m| m.mem.get(k).cloned()) {
            Some(v) => v,
            None => self.below()?.get(k),
        }
    }
}

/// Entries in order, memory's over the base's.
/// A map put aside while a checkpoint writes it, as what the map that took
/// its place stands on. Nothing changes it any more.
struct Under<K, V>(Arc<Layered<K, V>>);

impl<K: Ord + Clone + Send + Sync + 'static, V: Clone + Send + Sync + 'static> Base<K, V> for Under<K, V> {
    fn get(&self, k: &K) -> Option<V> {
        self.0.get(k).map(Cow::into_owned)
    }
    fn range<'a>(&'a self, lo: Bound<&K>, hi: Bound<&K>) -> Box<dyn Iterator<Item = (K, V)> + 'a> {
        Box::new(self.0.range((lo.cloned(), hi.cloned())).map(|(k, v)| (k.into_owned(), v.into_owned())))
    }
    fn last_in(&self, lo: Bound<&K>, hi: Bound<&K>) -> Option<(K, V)> {
        self.0.last_in((lo.cloned(), hi.cloned())).map(|(k, v)| (k.into_owned(), v.into_owned()))
    }
    fn get_with(&self, k: &K, f: &dyn Fn(&V) -> V) -> Option<V> {
        self.0.get_with(k, f).map(|v| picked(v, f))
    }
    fn range_with<'a>(&'a self, lo: Bound<&K>, hi: Bound<&K>, f: &'a dyn Fn(&V) -> V) -> Box<dyn Iterator<Item = (K, V)> + 'a> {
        Box::new(self.0.range_with((lo.cloned(), hi.cloned()), f).map(move |(k, v)| (k.into_owned(), picked(v, f))))
    }
    fn finder<'a>(&'a self) -> Finder<'a, K, V> {
        self.0.finder()
    }
    fn each_of(&self, keys: &[K], f: &mut dyn FnMut(usize, &V)) {
        self.0.each_of(keys, f)
    }
    fn for_each_in(&self, lo: Bound<&K>, hi: Bound<&K>, f: &mut dyn FnMut(&K, &V) -> bool) -> bool {
        self.0.for_each_in((lo.cloned(), hi.cloned()), f)
    }
    fn len(&self) -> u64 {
        self.0.len()
    }
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

/// The value a base gives: one from its pages has been through `f`, one from memory hasn't.
pub fn picked<V: Clone>(v: Cow<'_, V>, f: &dyn Fn(&V) -> V) -> V {
    match v {
        Cow::Borrowed(v) => f(v),
        Cow::Owned(v) => v,
    }
}

impl<K: Ord + Clone + Send + Sync + 'static, V: Clone + Send + Sync + 'static> Layered<K, V> {
    /// Put the map as it is aside, and go on as an empty layer over it.
    pub fn freeze(&mut self) -> Arc<Layered<K, V>> {
        let aside = Arc::new(std::mem::take(self));
        self.set_base(Box::new(Under(aside.clone())));
        aside
    }

    /// The map as it is now, for someone to read while this one goes on: what
    /// it holds is put aside, and both stand on that. `fold` undoes it.
    pub fn share(&mut self) -> Layered<K, V> {
        let over = |aside: Arc<Layered<K, V>>| {
            let mut m = Layered::default();
            m.set_base(Box::new(Under(aside)));
            m
        };
        if self.len == 0 && self.base.is_none() {
            return Layered::default();
        }
        // Nothing changed since it was last put aside: the same will do.
        if self.mem.is_empty() {
            if let Some(u) = self.base_any().and_then(|b| b.downcast_ref::<Under<K, V>>()) {
                return over(u.0.clone());
            }
        }
        over(self.freeze())
    }

    /// Put changes into the map put aside below, once no one else reads it,
    /// and stand where it stood when all are in. At most `budget` changes are
    /// moved, and taken off it. The map holds the same at every moment. True
    /// if there is more to move now.
    pub fn fold(&mut self, budget: &mut usize) -> bool {
        loop {
            let below = self.base.as_mut().and_then(Arc::get_mut).and_then(|b| b.as_any_mut()).and_then(|b| b.downcast_mut::<Under<K, V>>()).and_then(|u| Arc::get_mut(&mut u.0));
            let Some(below) = below else { return false };
            while *budget > 0 {
                let Some((k, v)) = self.mem.pop_first() else { break };
                match v {
                    Some(v) => drop(below.insert(k, v)),
                    None => drop(below.remove(&k)),
                }
                *budget -= 1;
            }
            if !self.mem.is_empty() {
                return true;
            }
            let below = std::mem::take(below);
            assert_eq!(below.len, self.len, "folding a map changed what it holds");
            *self = below;
        }
    }

    /// Which map put aside this one stands on, if it stands on one.
    pub fn stands_on(&self) -> Option<usize> {
        self.base_any()?.downcast_ref::<Under<K, V>>().map(|u| Arc::as_ptr(&u.0) as usize)
    }

    /// Stand on another base that holds the same as the one it stands on.
    pub fn land(&mut self, base: Box<dyn Base<K, V>>) {
        assert_eq!(self.base.as_ref().map(|b| b.len()), Some(base.len()), "what was written isn't what was put aside");
        self.base = Some(base.into());
    }
}

pub struct Iter<'a, K, V> {
    mem: Peekable<btree_map::Range<'a, K, Option<V>>>,
    base: Option<Peekable<Box<dyn Iterator<Item = (K, V)> + 'a>>>,
}

impl<'a, K: Ord + Clone, V: Clone> Iterator for Iter<'a, K, V> {
    type Item = (Cow<'a, K>, Cow<'a, V>);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let Some(base) = self.base.as_mut() else {
                // Memory alone: every entry is a value.
                let (k, v) = self.mem.next()?;
                return Some((Cow::Borrowed(k), Cow::Borrowed(v.as_ref().expect("memory alone holds no removals"))));
            };
            let order = match (self.mem.peek(), base.peek()) {
                (None, None) => return None,
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some((mk, _)), Some((bk, _))) => (*mk).cmp(bk),
            };
            match order {
                std::cmp::Ordering::Greater => {
                    let (k, v) = base.next().unwrap();
                    return Some((Cow::Owned(k), Cow::Owned(v)));
                }
                o => {
                    if o == std::cmp::Ordering::Equal {
                        base.next();
                    }
                    let (k, v) = self.mem.next().unwrap();
                    if let Some(v) = v {
                        return Some((Cow::Borrowed(k), Cow::Borrowed(v)));
                    }
                }
            }
        }
    }
}
