//! The open transactions, and which of them may hold a thing.
//!
//! Every statement asks whether another transaction holds what it touches.
//! Asking each of them takes longer the more there are. Each has a sketch of
//! 512 bits for all it holds; kept here the other way round, for each bit,
//! the transactions that have it. A statement looks up the few bits of what
//! it touches, and asks only those found there.
//!
//! What a transaction changed and what it locked are looked up by different
//! things, so they are kept apart: a change goes by the table's bit for those
//! who locked by table, and nearly every transaction changed the same table.
//!
//! Those found may hold it: `Db::blockers_as` still looks. Those not found
//! don't, as a sketch has a bit for everything in the set.

use super::{Conn, NumMap, Sketch, Txn};

#[derive(Default)]
pub(super) struct Open {
    map: NumMap<Conn, Txn>,
    /// The connection at each place, with the bits it is under.
    at: Vec<Option<(Conn, [Sketch; 2])>>,
    free: Vec<usize>,
    /// For what is changed or added to, and for what is locked: for each of
    /// the 512 bits, `words` words with a bit for each place.
    bits: [Vec<u64>; 2],
    words: usize,
    /// How many changed a table's definition: they hold everything.
    whole: usize,
}

/// Reading goes straight to the map; what changes a transaction comes through here.
impl std::ops::Deref for Open {
    type Target = NumMap<Conn, Txn>;
    fn deref(&self) -> &NumMap<Conn, Txn> {
        &self.map
    }
}

fn each_bit(k: &Sketch, mut f: impl FnMut(usize)) {
    for (i, w) in k.0.iter().enumerate() {
        let mut w = *w;
        while w != 0 {
            f(i * 64 + w.trailing_zeros() as usize);
            w &= w - 1;
        }
    }
}

impl Txn {
    fn sketches(&self) -> [Sketch; 2] {
        let mut k = self.wrote.sketch;
        k.join(&self.owes.sketch);
        [k, self.locked.sketch]
    }
}

impl Open {
    pub(super) fn insert(&mut self, conn: Conn, mut t: Txn) {
        self.remove(conn);
        t.place = self.free.pop().unwrap_or_else(|| {
            self.at.push(None);
            self.at.len() - 1
        });
        if t.place / 64 >= self.words {
            // Room for twice as many: each bit's words are moved apart.
            let words = (self.words * 2).max(1);
            for had in &mut self.bits {
                let mut bits = vec![0; 512 * words];
                for b in 0..512 * usize::from(self.words > 0) {
                    bits[b * words..b * words + self.words].copy_from_slice(&had[b * self.words..(b + 1) * self.words]);
                }
                *had = bits;
            }
            self.words = words;
        }
        let k = t.sketches();
        self.at[t.place] = Some((conn, k));
        self.set(t.place, &k, true);
        self.whole += usize::from(t.wrote.all);
        self.map.insert(conn, t);
    }

    pub(super) fn remove(&mut self, conn: Conn) -> Option<Txn> {
        let t = self.map.remove(&conn)?;
        let (_, k) = self.at[t.place].take().expect("in its place");
        self.set(t.place, &k, false);
        self.free.push(t.place);
        self.whole -= usize::from(t.wrote.all);
        Some(t)
    }

    /// A transaction, to change its lists of changes. Not what it holds: that is `hold`.
    pub(super) fn get_mut(&mut self, conn: &Conn) -> Option<&mut Txn> {
        self.map.get_mut(conn)
    }

    pub(super) fn values_mut(&mut self) -> impl Iterator<Item = &mut Txn> {
        self.map.values_mut()
    }

    /// Change what a transaction holds.
    pub(super) fn hold(&mut self, conn: Conn, f: impl FnOnce(&mut Txn)) {
        let t = self.map.get_mut(&conn).expect("open");
        let whole = t.wrote.all;
        f(t);
        let (place, k, now) = (t.place, t.sketches(), t.wrote.all);
        self.whole = self.whole + usize::from(now) - usize::from(whole);
        let had = self.at[place].as_mut().expect("in its place");
        let new: [Sketch; 2] = std::array::from_fn(|n| Sketch(std::array::from_fn(|i| k[n].0[i] & !had.1[n].0[i])));
        had.1.iter_mut().zip(&k).for_each(|(h, k)| h.join(k));
        self.set(place, &new, true);
    }

    fn set(&mut self, place: usize, k: &[Sketch; 2], on: bool) {
        let (words, w, m) = (self.words, place / 64, 1u64 << (place % 64));
        for (bits, k) in self.bits.iter_mut().zip(k) {
            each_bit(k, |b| {
                let x = &mut bits[b * words + w];
                *x = if on { *x | m } else { *x & !m };
            });
        }
    }

    /// Whether a transaction that isn't `conn`'s changed a table's definition.
    pub(super) fn whole_but(&self, conn: Conn) -> bool {
        self.whole > usize::from(self.map.get(&conn).is_some_and(|t| t.wrote.all))
    }

    /// The transactions with any of these bits in what they changed or add
    /// to, or any of the others in what they locked; each once.
    pub(super) fn each_with(&self, changed: &Sketch, locked: &Sketch, mut f: impl FnMut(Conn, &Txn)) {
        for w in 0..self.words.min(self.at.len().div_ceil(64)) {
            let mut found = 0;
            each_bit(changed, |b| found |= self.bits[0][b * self.words + w]);
            each_bit(locked, |b| found |= self.bits[1][b * self.words + w]);
            while found != 0 {
                let (c, _) = self.at[w * 64 + found.trailing_zeros() as usize].as_ref().expect("in its place");
                f(*c, &self.map[c]);
                found &= found - 1;
            }
        }
    }
}
