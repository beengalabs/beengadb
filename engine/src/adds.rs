//! Additions that don't wait for each other.
//!
//! `UPDATE t SET n = n + 1 WHERE id = 7` gives the same row whichever of two
//! transactions goes first. So a transaction that only adds doesn't take the
//! row for itself: it keeps what it adds (`Owed`), and puts it into the row
//! when it commits. Any number of open transactions can add to one row.
//!
//! - Others read the row as it is committed, and don't wait.
//! - The transaction's own kept totals count what it owes (`State::owed`).
//!   Anything else it does that needs the row takes the row for itself first
//!   (`settle_adds`), and then holds it as any changed row is held. So a
//!   counter read back in the same transaction is no one else's.
//! - An addition is kept apart only if the row stays within its column's
//!   range, its CHECKs and the statement's WHERE whichever of the open
//!   transactions commit: they are asked of the least and the most it may
//!   come to. One that can't be sure of that runs the ordinary way, and waits.
//! - A change of any other kind waits for those adding, and no one new adds
//!   meanwhile (`Db::wants`): or it might wait for ever.
//!
//! The log is as it was: a COMMIT writes each row whole.

use super::small::{May, Who};
use super::*;
use crate::bulk::number;
use crate::query::{holds_between, RowsPlan, B};
use crate::types::Arith;

/// What a transaction adds to one row.
pub(super) struct Owed {
    key: Key,
    /// Place in the stored row, and how much, at the column's scale.
    by: Vec<(usize, i128)>,
    /// ON UPDATE CURRENT_TIMESTAMP: what the last of its statements gave.
    stamps: Vec<(usize, Value)>,
}

/// What a shape's UPDATE adds to one column.
pub(super) struct Term {
    minus: bool,
    by: B,
}

/// Whether what a transaction read meets rows added to, and not yet changed.
fn reads_meet_adds(r: &Set, owes: &Set) -> bool {
    !owes.is_empty() && (r.all || r.rows.meets(&owes.rows) || r.under.meets(&owes.under) || r.tables.meets(&owes.tables) || r.kept.meets(&owes.kept) || r.scans.iter().any(|s| owes.tables.contains(&s.tag)))
}

/// The same for what was written.
pub(super) fn writes_meet_adds(w: &Set, owes: &Set) -> bool {
    !owes.is_empty() && (writes_meet(w, owes) || w.ranges.iter().any(|(tag, scope, _)| State::range_written(*tag, scope, owes)))
}

/// A stored number with something added.
fn plus(v: &mut Value, by: i128, ty: &Type) -> bool {
    let Some(n) = number(v).and_then(|n| n.checked_add(by)).filter(|n| in_range(ty, *n)) else { return false };
    match v {
        Value::Int(x) => *x = n as i64,
        Value::Dec { v, .. } => *v = n,
        _ => return false,
    }
    true
}

impl Db {
    /// Keep additions apart until COMMIT (true, the default), or change rows
    /// at once and make others wait. For checks that compare the two.
    #[doc(hidden)]
    pub fn set_adds(&mut self, on: bool) {
        self.adds_on = on;
    }

    /// How many rows open transactions add to and haven't changed. For checks.
    #[doc(hidden)]
    pub fn owed(&self) -> usize {
        self.txns.values().map(|t| t.owed.len()).sum()
    }

    pub(super) fn owing(&self, conn: Conn) -> bool {
        self.txns.get(&conn).is_some_and(|t| !t.owed.is_empty())
    }

    /// Whether what a statement read meets what its own transaction owes.
    pub(super) fn reads_own(&self, conn: Conn, foot: Option<&Set>) -> bool {
        foot.is_some_and(|f| self.txns.get(&conn).is_some_and(|t| reads_meet_adds(f, &t.owes)))
    }

    /// The other transactions adding to what was read.
    pub(super) fn adding_to(&self, conn: Conn, read: &Set) -> Vec<Conn> {
        let mut on: Vec<Conn> = self.txns.iter().filter(|(c, t)| **c != conn && reads_meet_adds(read, &t.owes)).map(|(c, _)| *c).collect();
        on.sort_unstable();
        on
    }

    /// `conn` waits for the rows in `s` that others add to: no one new does.
    pub(super) fn want(&mut self, conn: Conn, s: &Set) {
        let rows: Vec<(u32, u64)> = s.rows.iter().filter(|r| self.txns.iter().any(|(c, t)| *c != conn && t.owes.rows.contains(r))).copied().collect();
        if !rows.is_empty() {
            self.wants.insert(conn, rows);
        }
    }

    /// It had its turn, or gave up: those it held back may go on.
    pub(super) fn had_turn(&mut self, conn: Conn) {
        if !self.wants.is_empty() && self.wants.remove(&conn).is_some() {
            self.ends += 1;
            self.ended(conn);
        }
    }

    /// What an UPDATE by id adds to each column it sets, if that is all it
    /// does and nothing else depends on those columns row by row.
    pub(super) fn terms(&self, t: &Table, meta: &Meta, p: &RowsPlan, to: &[usize]) -> Option<Vec<Term>> {
        let (_, srcs, conds, xs) = p.one_row()?;
        let links = t.also.len();
        let numeric = |j: usize| j >= links && matches!(t.columns[j - links].ty, Type::Int { .. } | Type::Decimal { .. });
        let is_number = |s: Option<&Src>| matches!(s, Some(Src::Col(j)) if numeric(*j));
        let c = self.st.compiled.get(&t.tag)?;
        // Also one that gets the time of the change without being named.
        let moves = |j: usize| to.contains(&j) || j >= links && t.columns[j - links].on_update.is_some();
        let fits = c.gens.is_empty()
            && c.sums.is_empty()
            && c.checks.iter().all(|(_, b)| holds_between(b, &|i| is_number(meta.vis.get(i).map(|v| &v.src))))
            && conds.iter().all(|b| holds_between(b, &|i| is_number(srcs.get(i))))
            && to.iter().enumerate().all(|(n, j)| numeric(*j) && !to[..n].contains(j))
            && !t.keys.iter().any(|k| key_place(t, k).is_none_or(moves))
            && !self.st.indexes[&t.tag].iter().any(|ix| ix.unique && ix.srcs.iter().any(|s| matches!(s, Src::Col(j) if moves(*j))));
        if !fits || xs.len() != to.len() {
            return None;
        }
        let itself = |b: &B, j: usize| matches!(b, B::Col(0, i) if srcs.get(*i) == Some(&Src::Col(j)));
        let fixed = |b: &B| matches!(b, B::Lit(_) | B::Param(_));
        xs.iter()
            .zip(to)
            .map(|(x, &j)| match x {
                B::Arith(Arith::Add, a, b) if itself(a, j) && fixed(b) => Some(Term { minus: false, by: (**b).clone() }),
                B::Arith(Arith::Add, a, b) if fixed(a) && itself(b, j) => Some(Term { minus: false, by: (**a).clone() }),
                B::Arith(Arith::Sub, a, b) if itself(a, j) && fixed(b) => Some(Term { minus: true, by: (**b).clone() }),
                _ => None,
            })
            .collect()
    }

    /// What the running UPDATE adds, if it is an addition that holds whatever
    /// becomes of the other open transactions. None: run it the ordinary way.
    pub(super) fn addition(&self, conn: Conn, fill: Option<&Fill>) -> Option<Owed> {
        let f = fill.filter(|f| self.adds_on && self.keeping && f.shape.plannable)?;
        let k = self.plans.read().unwrap_or_else(|e| e.into_inner()).get(&f.shape.id).cloned()?;
        let (Kept::Rows(p), Some(at)) = (&k.what, k.point.get()) else { return None };
        let terms = at.adds.as_ref()?;
        if k.defs != self.st.defs() || !p.runs_kept(&f.values) {
            return None;
        }
        let (t, links) = (&at.t, at.t.also.len());
        let ty = |j: usize| &t.columns[j - links].ty;
        let Some(Value::Int(id)) = f.values.get(p.one_row()?.0) else { return None };
        let key = self.st.ids[&t.tag].see(|m| m.get(&(*id as u64)).map(Cow::into_owned))?;
        let row = self.st.rows.see(&key)?;
        let mut by = Vec::with_capacity(terms.len());
        for (x, &j) in terms.iter().zip(&at.to) {
            let v = match &x.by {
                B::Lit(v) => v,
                B::Param(i) => f.values.get(*i)?,
                _ => return None,
            };
            let n = exact(v, ty(j)).filter(|n| *n != 0)?;
            number(&row[j])?;
            by.push((j, if x.minus { n.checked_neg()? } else { n }));
        }
        // The least and the most the row may come to, as the other open
        // transactions commit or don't; its own additions are in for certain.
        // With no other condition and no CHECK nothing but numbers is looked at.
        let only_id = p.only_id();
        let bare = only_id && self.st.compiled.get(&t.tag).is_some_and(|c| c.checks.is_empty() && c.gens.is_empty());
        let copy = || if bare { row.iter().map(|v| if number(v).is_some() { v.clone() } else { Value::Null }).collect() } else { Row::clone(&row) };
        let (mut lo, mut hi): (Row, Row) = (copy(), copy());
        let mut moved = false;
        let mut fits = true;
        let mut count = |c: Conn, x: &Txn| {
            for (j, n) in x.owed.iter().filter(|o| o.key == key).flat_map(|o| &o.by) {
                moved = true;
                let (l, h) = if c == conn { (*n, *n) } else { ((*n).min(0), (*n).max(0)) };
                fits = fits && plus(&mut lo[*j], l, ty(*j)) && plus(&mut hi[*j], h, ty(*j));
            }
        };
        let (tag, id) = *key.last()?;
        let mut touched = Sketch::NONE;
        touched.add(1, tag as u64, id);
        self.txns.see(|t| t.each_with(&touched, &Sketch::NONE, &mut count));
        if !fits {
            return None;
        }
        let passes = |r: &Row| only_id || p.row_passes(&self.st, &key, r, &f.values).unwrap_or(false);
        if !passes(&lo) || moved && !passes(&hi) {
            return None;
        }
        // With this addition. Without it, and all this transaction added, the
        // row stays within bounds already: the others made sure of that.
        for &(j, n) in &by {
            if !plus(&mut lo[j], n, ty(j)) || !plus(&mut hi[j], n, ty(j)) {
                return None;
            }
        }
        if self.finish_row(t, &key, &mut lo).is_err() || self.finish_row(t, &key, &mut hi).is_err() {
            return None;
        }
        let stamps = t.columns.iter().enumerate().filter_map(|(i, c)| c.on_update.map(|f| (links + i, now_value(&c.ty, f)))).filter(|(j, _)| !at.to.contains(j)).collect();
        Some(Owed { key, by, stamps })
    }

    /// The other connections that wait for the row to be free of additions,
    /// unless this transaction has it or adds to it already. For a small write.
    pub(super) fn before_adding(&self, conn: Conn, row: (u32, u64)) -> Vec<Conn> {
        let mut on: Vec<Conn> = self.wants.iter().filter(|(c, r)| **c != conn && r.contains(&row)).map(|(c, _)| *c).collect();
        if !on.is_empty() && self.txns.look(|o| o.get(&conn).is_some_and(|t| t.wrote.all || t.wrote.rows.contains(&row) || t.locked.rows.contains(&row) || t.owes.rows.contains(&row))) {
            on.clear();
        }
        on.sort_unstable();
        on
    }

    /// Keep an addition apart, for a transaction that doesn't have the row:
    /// true. False: change the row at once, as no other addition is in the way.
    pub(super) fn add(&mut self, conn: Conn, a: Owed, auto: bool) -> R<bool> {
        let row = *a.key.last().expect("a key");
        let mut w = Set::default();
        w.wrote(&a.key);
        let t = self.txns.get(&conn);
        let has = t.is_some_and(|t| t.wrote.all || t.wrote.rows.contains(&row) || reads_meet(&t.locked, &w));
        let adds = t.is_some_and(|t| t.owes.rows.contains(&row));
        if !has && !adds {
            let mut on: Vec<Conn> = self.wants.iter().filter(|(c, r)| **c != conn && r.contains(&row)).map(|(c, _)| *c).collect();
            if !on.is_empty() {
                on.sort_unstable();
                return Err(self.blocked(conn, on));
            }
        }
        let on = self.blockers_as(conn, &Set::default(), &w, true);
        if !on.is_empty() {
            return Err(self.blocked(conn, on));
        }
        if auto || has {
            return Ok(false);
        }
        owe(&mut self.st.owed, conn, &a);
        self.txns.keep_apart(conn, a, w);
        Ok(true)
    }

    /// `add`, for a small write in a transaction, which has this row's lock.
    /// Err: it has to wait, noted as `small_free` notes it.
    pub(super) fn small_add(&self, who: Who, a: Owed) -> Result<bool, May> {
        let conn = who.conn;
        let row = *a.key.last().expect("a key");
        let mut w = Set::default();
        w.wrote(&a.key);
        let has = self.txns.look(|o| {
            let on = self.blockers_in(o, conn, &Set::default(), &w, true);
            if !on.is_empty() {
                return Err(self.small_wait(who, on));
            }
            Ok(o.get(&conn).is_some_and(|t| t.wrote.all || t.wrote.rows.contains(&row) || reads_meet(&t.locked, &w)))
        })?;
        if has {
            return Ok(false);
        }
        self.st.owed.with(|o| owe(o, conn, &a));
        self.txns.with(|o| o.keep_apart(conn, a, w));
        Ok(true)
    }
}

impl Owed {
    pub(super) fn row(&self) -> (u32, u64) {
        *self.key.last().expect("a key")
    }

    /// The row with it put in.
    pub(super) fn put_in(&self, of: &Table, mut row: Row) -> Row {
        for &(j, n) in &self.by {
            assert!(plus(&mut row[j], n, &of.columns[j - of.also.len()].ty), "an addition past what was made sure of");
        }
        for (j, v) in &self.stamps {
            row[*j] = v.clone();
        }
        row
    }

    pub(super) fn key(&self) -> &Key {
        &self.key
    }
}

impl open::Open {
    /// Put an addition with those the transaction has, and `w`, its row, with those it adds to.
    fn keep_apart(&mut self, conn: Conn, a: Owed, w: Set) {
        self.hold(conn, |t| t.owes.extend(w));
        let t = self.get_mut(&conn).expect("open");
        match t.owed.iter_mut().find(|o| o.key == a.key) {
            None => t.owed.push(a),
            Some(o) => {
                for (j, n) in a.by {
                    match o.by.iter_mut().find(|(k, _)| *k == j) {
                        Some(x) => x.1 += n,
                        None => o.by.push((j, n)),
                    }
                }
                o.stamps = a.stamps;
            }
        }
    }
}

impl Db {
    /// Put what a transaction owes into the rows, which it then holds as it
    /// holds any row it changed. `stays`: it goes on after; otherwise it is
    /// committing. Blocked, with nothing changed, if another has one of them.
    pub(super) fn settle_adds(&mut self, conn: Conn, stays: bool) -> R<()> {
        if let Some(t) = self.settled(conn, stays)? {
            self.txns.insert(conn, t);
        }
        Ok(())
    }

    /// `settle_adds`, giving the transaction, which is then no longer among
    /// the open ones. None: it owed nothing, and is where it was.
    pub(super) fn settled(&mut self, conn: Conn, stays: bool) -> R<Option<Txn>> {
        if !self.owing(conn) {
            return Ok(None);
        }
        let on = self.blockers_as(conn, &Set::default(), &self.txns[&conn].owes, true);
        if !on.is_empty() {
            let rows = self.txns[&conn].owes.rows.iter().copied().collect();
            self.wants.insert(conn, rows);
            return Err(self.blocked(conn, on));
        }
        let mut t = self.txns.remove(conn).expect("open");
        let from = t.undo.len();
        self.st.owed.remove(&conn);
        self.st.recording = stays.then_some(conn);
        for o in std::mem::take(&mut t.owed) {
            let of = self.st.table_of_tag(o.key.last().expect("a key").0).expect("its table").clone();
            let row = Row::clone(&self.st.rows.get(&o.key).expect("no one took it away"));
            let row = o.put_in(&of, row);
            let key = o.key;
            let u = self.st.put_row(&key, &row, true).expect("a row changed where it was");
            t.undo.push(u);
            t.ops.push(Op::Put { key, row });
        }
        self.st.recording = None;
        if stays {
            t.owes = Hold::default();
            t.wrote.extend(self.writes_of(&t.undo[from..]));
        }
        Ok(Some(t))
    }
}

/// Count an addition in what its transaction owes the kept totals.
fn owe(owed: &mut NumMap<Conn, NumMap<(u32, Key), Delta>>, conn: Conn, a: &Owed) {
    let mine = owed.entry(conn).or_default();
    let wide = a.by.iter().map(|(j, _)| j + 1).max().unwrap_or(0);
    for n in 0..a.key.len() {
        let d = mine.entry((a.key.last().expect("a key").0, Key::from(&a.key[..n]))).or_default();
        if d.cols.len() < wide {
            d.cols.resize(wide, (0, Some(0)));
        }
        for (j, by) in &a.by {
            d.cols[*j].1 = d.cols[*j].1.and_then(|s| s.checked_add(*by));
        }
    }
}
