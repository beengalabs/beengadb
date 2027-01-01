//! Small writes that run together.
//!
//! `Db::small` runs a statement beside others if nothing about it is out of
//! the ordinary. Otherwise it changes nothing and gives None, and the
//! statement is run with the database to itself, as ever: that is where
//! waiting, refusing and every rarer rule are seen to.
//!
//! Three orders make it right:
//! - A row's lock is had from before it is looked at until the change is in
//!   the log, or until the transaction holds the row.
//! - A transaction holds a row before the row changes. So whoever finds a
//!   change not yet committed also finds whose it is.
//! - A COMMIT is in the log before its transaction lets go of its rows. So
//!   whatever is made of its changes comes after them there.
//!
//! Reads by id run beside them too (`Db::small_read`), so nothing may be in
//! the rows that others may not see yet, unless its transaction has a note of
//! what was there before:
//! - A change by itself is in the log before it is in the rows.
//! - A transaction has its note of a row before the row changes, also of
//!   those a COMMIT adds to. It ends, and all its notes are gone, at once.
//! - A read has the list of open transactions, which none can end meanwhile,
//!   from before it asks for their notes until it has its rows.

use super::*;
use crate::latch::{soon, Small};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::{Relaxed, SeqCst}};
use std::sync::{Mutex, MutexGuard};

/// Locks for rows, by table and id.
pub(super) struct RowTurns {
    rows: Vec<Mutex<()>>,
    /// Small writes made since the database was opened.
    made: AtomicU64,
    /// `made`, when it was last looked whether a checkpoint is due.
    looked: AtomicU64,
    /// One is, and waits for a moment with no transaction open.
    due: AtomicBool,
    /// While one is: a COMMIT left no transaction open.
    none_open: AtomicBool,
    /// Transactions that held something and ended beside others.
    ends: AtomicU64,
    /// Queries read beside small writes.
    read: AtomicU64,
    /// How often rows were changed, by table and 64 ids: begun, and done.
    begun: Vec<AtomicU64>,
    done: Vec<AtomicU64>,
}

/// More blocks of ids than this aren't watched: the read keeps writes out.
const BLOCKS: u64 = 32;
/// How often a read looks again at rows that changed under it, before it
/// keeps those who write out.
const AGAIN: usize = 3;

impl Default for RowTurns {
    fn default() -> Self {
        RowTurns { rows: (0..1024).map(|_| Mutex::new(())).collect(), made: AtomicU64::new(0), looked: AtomicU64::new(0), due: AtomicBool::new(false), none_open: AtomicBool::new(false), ends: AtomicU64::new(0), read: AtomicU64::new(0), begun: (0..1024).map(|_| AtomicU64::new(0)).collect(), done: (0..1024).map(|_| AtomicU64::new(0)).collect() }
    }
}

/// Whether a span of ids is short enough to watch.
fn watched((lo, hi): (u64, u64)) -> bool {
    (hi >> 6).saturating_sub(lo >> 6) < BLOCKS
}

fn had(m: &Mutex<()>) -> MutexGuard<'_, ()> {
    soon(|| m.try_lock().ok()).unwrap_or_else(|| m.lock().expect(crate::latch::HALFWAY))
}

impl RowTurns {
    fn at(&self, (tag, id): (u32, u64)) -> usize {
        ((id ^ ((tag as u64) << 40)).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 54) as usize
    }

    fn row(&self, row: (u32, u64)) -> MutexGuard<'_, ()> {
        had(&self.rows[self.at(row)])
    }

    /// Several rows' locks, taken in one order by everyone: no two wait for each other.
    fn all(&self, rows: impl Iterator<Item = (u32, u64)>) -> Vec<MutexGuard<'_, ()>> {
        let at: BTreeSet<usize> = rows.map(|r| self.at(r)).collect();
        at.into_iter().map(|i| had(&self.rows[i])).collect()
    }

    /// Rows are about to change. With `did` after: in between, no read that
    /// watches them (`seen`) trusts what it finds. One that notes in the same
    /// moment how the rows were, for every read to go by, may say both at once.
    fn will(&self, row: (u32, u64)) {
        self.begun[self.at((row.0, row.1 >> 6))].fetch_add(1, SeqCst);
    }

    fn did(&self, row: (u32, u64)) {
        self.done[self.at((row.0, row.1 >> 6))].fetch_add(1, SeqCst);
    }

    /// For a span of ids, a number that stays the same for as long as none of
    /// their rows is changed. None if one is being changed now, or if they are
    /// too many to say.
    fn seen(&self, tag: u32, (lo, hi): (u64, u64)) -> Option<u64> {
        if !watched((lo, hi)) {
            return None;
        }
        let (lo, hi) = (lo >> 6, hi >> 6);
        // Each only grows, and `done` follows `begun`: the same sum means the
        // same of each, and as `done` is asked first, that none was between.
        let sum = |of: &[AtomicU64]| (lo..=hi).map(|b| of[self.at((tag, b))].load(SeqCst)).sum::<u64>();
        let done = sum(&self.done);
        (sum(&self.begun) == done).then_some(done)
    }

    /// A transaction ended, and none is open.
    pub(super) fn none_are_open(&self) {
        if self.due.load(Relaxed) {
            self.none_open.store(true, Relaxed);
        }
    }

    pub(super) fn ends(&self) -> u64 {
        self.ends.load(Relaxed)
    }
}

thread_local! {
    /// The last statement tried here wasn't run only because another has its
    /// row: the next of its shape may be.
    static BUSY: Cell<bool> = const { Cell::new(false) };
}

/// How many small writes are made between looks at whether a checkpoint is due.
const LOOK_EVERY: u64 = 1024;

/// A SELECT with all it needs of the database, from `Db::small_read`.
pub struct SmallRead {
    conn: Conn,
    until: Option<std::time::Instant>,
    kept: Arc<KeptPlan>,
    rows: query::Rows,
}

impl SmallRead {
    /// The answer, as of when it was read. `fill`: the same as then.
    pub fn finish(self, fill: &Fill) -> R<Output> {
        let _running = Running::start(self.conn, self.until.map(|u| u.saturating_duration_since(std::time::Instant::now())));
        let (Kept::Query(p), Some(Some(side))) = (&self.kept.what, self.kept.side.get()) else { unreachable!("read by it") };
        Ok(Output::Rows { columns: side.columns.clone(), rows: p.side_run(&fill.values, self.rows)? })
    }
}

/// Who runs a statement: the connection, whether it has a transaction open,
/// and whether it is to be noted as waiting if it has to.
#[derive(Clone, Copy)]
pub(super) struct Who {
    pub(super) conn: Conn,
    open: bool,
    waits: bool,
}

/// Whether a statement may go on beside others.
pub(super) enum May {
    Go,
    /// Not without the database to itself.
    Alone,
    /// It waits for these, and that is noted.
    Wait(Vec<Conn>),
}

/// Go on if it may; otherwise that is what came of the statement.
macro_rules! go {
    ($may:expr) => {
        match $may {
            May::Go => {}
            May::Alone => return None,
            May::Wait(on) => return Some(Err(Error::Blocked(on))),
        }
    };
}

/// One row put in, changed or taken out.
struct Turned<'a> {
    t: &'a Table,
    key: Key,
    old: Option<Row>,
    new: Option<Row>,
    /// The table's next id before it, for a row put in.
    next: Option<u64>,
}

fn changed(n: u64, matched: u64) -> Option<R<Output>> {
    Some(Ok(Output::Done { affected: n, last_id: None, matched }))
}

impl Db {
    /// Run it beside other small writes: for one who has the database with
    /// them (`turns::Turns::small`). None: nothing was changed, and it has to
    /// be run with the database to itself.
    pub fn small(&self, conn: Conn, stmt: &Stmt, fill: Option<&Fill>) -> Option<R<Output>> {
        self.small_as(conn, stmt, fill, false, self.zero_is_next)
    }

    /// `small`, where a statement that has to wait for others is noted as
    /// waiting and gives `Blocked`. The caller must count itself among those
    /// to wake before it asks: whom it waits for may end at once.
    pub fn small_or_wait(&self, conn: Conn, stmt: &Stmt, fill: Option<&Fill>) -> Option<R<Output>> {
        self.small_as(conn, stmt, fill, true, self.zero_is_next)
    }

    /// `small`, or `small_or_wait` if it `waits`, for a connection that says
    /// itself whether an id of 0 asks for the next one: beside others there
    /// is no saying it once for all (`set_zero_is_next`).
    pub fn small_for(&self, conn: Conn, stmt: &Stmt, fill: Option<&Fill>, waits: bool, zero_is_next: bool) -> Option<R<Output>> {
        self.small_as(conn, stmt, fill, waits, zero_is_next)
    }

    fn small_as(&self, conn: Conn, stmt: &Stmt, fill: Option<&Fill>, waits: bool, zero_is_next: bool) -> Option<R<Output>> {
        if !Db::maybe_small(stmt) {
            return None;
        }
        BUSY.set(false);
        let (_small, _running) = (Small::start(), Running::start(conn, self.time_limit));
        if !self.plain_now(conn) {
            return None;
        }
        // Only this connection opens or ends its own.
        let open = self.txns.look(|o| o.contains_key(&conn));
        let w = Who { conn, open, waits };
        let r = match stmt {
            Stmt::Begin if !open => {
                self.txns.with(|o| o.insert(conn, Txn::default()));
                changed(0, 0)
            }
            Stmt::Commit => self.small_commit(conn, open),
            Stmt::Insert { table, cols, source: InsertSource::Values(rows), on_dup: None, ignore: false } if rows.len() == 1 => self.small_insert(w, table, cols.as_deref(), &rows[0], zero_is_next),
            Stmt::Update { .. } => self.small_update(w, fill),
            Stmt::Delete { .. } => self.small_delete(w, fill),
            _ => None,
        };
        if matches!(r, Some(Ok(_))) {
            self.rows_turn.made.fetch_add(1, Relaxed);
        }
        // It may have waited for someone until now.
        if r.as_ref().is_some_and(|r| !matches!(r, Err(Error::Blocked(_)))) && self.waits.look(|w| w.contains_key(&conn)) {
            self.waits.with(|w| w.remove(&conn));
        }
        r
    }

    /// Copy out what a plain SELECT by id, or by a span of ids, reads, beside
    /// small writes. It sees what is committed at one moment, and its own
    /// transaction's changes. None: read it with the database shared by reads.
    pub fn small_read(&self, conn: Conn, stmt: &Stmt, fill: &Fill) -> Option<SmallRead> {
        let Stmt::Select(q) = stmt else { return None };
        if !self.past_on || !self.keeping || !fill.shape.plannable || self.st.rows.ruled() || !self.st.open_rules.is_empty() {
            return None;
        }
        BUSY.set(false);
        let until = self.time_limit.map(|l| std::time::Instant::now() + l);
        let _small = Small::start();
        let kept = self.plans.read().unwrap_or_else(|e| e.into_inner()).get(&fill.shape.id).cloned()?;
        let Kept::Query(p) = &kept.what else { return None };
        if kept.defs != self.st.defs() {
            return None;
        }
        let side = kept.side.get_or_init(|| {
            p.side(&self.st).map(|mut s| {
                show_headers(q, &mut s.columns);
                s
            })
        });
        let tag = side.as_ref()?.tag;
        // The next to read it the ordinary way chooses a plan again.
        if kept.uses.fetch_add(1, Relaxed) >= KEPT_USES || self.waits.look(|w| w.contains_key(&conn)) {
            return None;
        }
        let span = p.side_span(&self.st, &fill.values)?;
        // What others changed and haven't committed, and then the rows: with
        // the open transactions kept as they are only for the first, unless
        // the rows go on changing.
        let mut tries = if watched(span) { 0 } else { AGAIN };
        let rows = loop {
            tries += 1;
            let (was, seen, kept_out) = self.side_past(conn, p, tag, span, tries > AGAIN)?;
            if let Some(rows) = kept_out {
                break rows?;
            }
            let Some(seen) = seen else { continue };
            let rows = p.side_rows(&self.st, span, &was, true);
            if self.rows_turn.seen(tag, span) == Some(seen) {
                break rows?;
            }
        };
        self.rows_turn.read.fetch_add(1, Relaxed);
        Some(SmallRead { conn, until, kept, rows })
    }

    /// What others changed of a span of ids and haven't committed, as it was,
    /// and how often the rows had changed then. `whole`: the rows too, with no
    /// transaction beginning to change one meanwhile.
    #[allow(clippy::type_complexity)]
    fn side_past(&self, conn: Conn, p: &query::Plan, tag: u32, span: (u64, u64), whole: bool) -> Option<(query::SideWas, Option<u64>, Option<Option<Vec<Vec<Value>>>>)> {
        self.txns.look(|o| {
            // It is open transactions that are in the way, not what is asked.
            BUSY.set(true);
            if o.get(&conn).is_some_and(|t| !t.owed.is_empty()) {
                return None;
            }
            let past = if span.0 == span.1 {
                let mut read = Set::default();
                read.rows.insert((tag, span.0));
                let on = self.blockers_in(o, conn, &read, &Set::default(), false);
                Db::past_in(on.iter().map(|c| &o[c]), &[tag], query::SIDE_MOST)
            } else {
                Db::past_in(o.iter().filter(|(c, _)| **c != conn).map(|(_, t)| t), &[tag], query::SIDE_MOST)
            }?;
            BUSY.set(false);
            let was = p.side_was(span, &past)?;
            let seen = self.rows_turn.seen(tag, span);
            let rows = whole.then(|| p.side_rows(&self.st, span, &was, false));
            Some((was, seen, rows))
        })
    }

    /// How many queries were read beside small writes. For checks.
    #[doc(hidden)]
    pub fn small_reads(&self) -> u64 {
        self.rows_turn.read.load(Relaxed)
    }

    /// Whether the statement `small` or `small_read` gave None for on this
    /// thread may run so another time: it met a transaction, its own or another.
    pub fn was_busy() -> bool {
        BUSY.get()
    }

    /// Whether a statement is of a kind that may run as a small write.
    pub fn maybe_small(stmt: &Stmt) -> bool {
        matches!(stmt, Stmt::Begin | Stmt::Commit | Stmt::Insert { .. } | Stmt::Update { .. } | Stmt::Delete { .. })
    }

    /// Whether to look if a checkpoint is due: asked after each small write.
    /// Now and then; and while one is due that had to wait for the open
    /// transactions, each time a COMMIT leaves none.
    pub fn look_due(&self) -> bool {
        if !self.paging.as_ref().is_some_and(|p| p.every > 0) {
            return false;
        }
        let r = &self.rows_turn;
        let (made, looked) = (r.made.load(Relaxed), r.looked.load(Relaxed));
        if made.saturating_sub(looked) >= LOOK_EVERY {
            // One of those who see it looks.
            return r.looked.compare_exchange(looked, made, Relaxed, Relaxed).is_ok();
        }
        r.due.load(Relaxed) && r.none_open.load(Relaxed) && r.none_open.swap(false, Relaxed)
    }

    /// Write the automatic checkpoint, if one is due.
    pub fn look(&mut self) {
        self.maybe_checkpoint();
        // Not during a report: none can begin, and `fold` looks after it.
        let due = self.checkpoint_due();
        self.rows_turn.due.store(due, Relaxed);
    }

    /// How many statements ran as small writes. For checks.
    #[doc(hidden)]
    pub fn small_made(&self) -> u64 {
        self.rows_turn.made.load(Relaxed)
    }

    /// Nothing about the database, or this connection, that a small write
    /// doesn't know of. None of it changes while small writes run.
    fn plain_now(&self, conn: Conn) -> bool {
        !self.st.rows.ruled() && self.st.open_rules.is_empty() && self.st.tops.is_empty() && !self.wants.contains_key(&conn)
    }

    /// The same, for a table.
    fn plain_table(&self, t: &Table) -> bool {
        self.st.compiled.get(&t.tag).is_some_and(|c| c.sums.is_empty()) && self.st.indexes.get(&t.tag).is_some_and(|l| !l.iter().any(|ix| ix.unique))
    }

    /// What is kept for the shape of an UPDATE or a DELETE, if it may run by
    /// that. Its uses aren't counted: a row is found by its id whatever the
    /// table comes to hold, so there is nothing to choose again.
    fn small_kept(&self, f: &Fill) -> Option<Arc<KeptPlan>> {
        let k = self.plans.read().unwrap_or_else(|e| e.into_inner()).get(&f.shape.id).cloned()?;
        matches!(&k.what, Kept::Rows(p) if k.defs == self.st.defs() && p.runs_kept(&f.values)).then_some(k)
    }

    /// Whether a statement that finds a row by its id and writes it may, with
    /// that row's lock had: no other transaction is in the way, and this one's
    /// hasn't only added to it.
    ///
    /// If it has to wait, that is noted as `blocked` notes it, while no
    /// transaction can end: one that ends takes itself out of the notes after.
    fn small_free(&self, w: Who, row: (u32, u64), key: Option<&Key>, adds: bool) -> May {
        let (mut read, mut wrote) = (Set::default(), Set::default());
        read.rows.insert(row);
        key.into_iter().for_each(|k| wrote.wrote(k));
        self.txns.look(|o| {
            if w.open && o[&w.conn].owes.rows.contains(&row) {
                BUSY.set(true);
                return May::Alone;
            }
            let on = self.blockers_in(o, w.conn, &read, &wrote, adds);
            if on.is_empty() {
                return May::Go;
            }
            // For who wants it while others add to it, there is more to note.
            if on.iter().any(|c| o[c].owes.rows.contains(&row)) {
                BUSY.set(true);
                return May::Alone;
            }
            self.small_wait(w, on)
        })
    }

    /// It has to wait for `on`. A deadlock is ended by the other way.
    pub(super) fn small_wait(&self, w: Who, on: Vec<Conn>) -> May {
        BUSY.set(true);
        if !w.waits {
            return May::Alone;
        }
        self.waits.with(|all| {
            if leads_back(all, w.conn, &on) {
                return May::Alone;
            }
            all.insert(w.conn, on.clone());
            May::Wait(on)
        })
    }

    fn small_update(&self, w: Who, fill: Option<&Fill>) -> Option<R<Output>> {
        let Who { conn, open, .. } = w;
        let f = fill.filter(|f| self.keeping && f.shape.plannable)?;
        let k = self.small_kept(f)?;
        let (Kept::Rows(p), Some(at)) = (&k.what, k.point.get()) else { return None };
        let t = &at.t;
        if !self.plain_table(t) || t.keys.iter().any(|k| key_place(t, k).is_none_or(|j| at.to.contains(&j))) {
            return None;
        }
        let Some(Value::Int(id)) = f.values.get(p.one_row()?.0) else { return None };
        let id = *id as u64;
        let _row = self.rows_turn.row((t.tag, id));
        let mut adds = false;
        if open || self.txns.look(|o| !o.is_empty()) {
            if let Some(a) = self.addition(conn, fill) {
                adds = true;
                let before = self.before_adding(conn, a.row());
                if !before.is_empty() {
                    // They have their turn with the database alone: not now.
                    go!(self.small_wait(w, before));
                }
                if open {
                    match self.small_add(w, a) {
                        Ok(true) => return changed(1, 1),
                        Ok(false) => {}
                        Err(may) => go!(may),
                    }
                }
            }
        }
        let key = self.st.ids[&t.tag].find(&id);
        // One that only adds isn't in the way of others who do.
        go!(self.small_free(w, (t.tag, id), key.as_ref(), adds));
        let Some(key) = key else { return changed(0, 0) };
        let old = self.st.rows.small_get(&key).expect("every id has its row");
        // Refused: by the other way, which says why.
        let Some(row) = self.new_row(p, at, &f.values, &key, &old).ok()? else { return changed(0, 0) };
        // Also one the UPDATE doesn't name: ON UPDATE CURRENT_TIMESTAMP, or one worked out from others.
        if t.keys.iter().any(|k| key_place(t, k).is_none_or(|j| row[j] != old[j])) {
            return None;
        }
        if row == old {
            if open {
                // Held, it is a row locked: others' reads go on.
                let mut same = Set::default();
                same.rows.insert((t.tag, id));
                self.txns.with(|o| o.hold(conn, |x| x.locked.extend(same)));
            }
            return changed(0, 1);
        }
        self.small_make(conn, open, Turned { t, key, old: Some(old), new: Some(row), next: None }).map_or_else(|e| e.map(Err), |()| changed(1, 1))
    }

    fn small_delete(&self, w: Who, fill: Option<&Fill>) -> Option<R<Output>> {
        let Who { conn, open, .. } = w;
        let f = fill.filter(|f| self.keeping && f.shape.plannable)?;
        let k = self.small_kept(f)?;
        let (Kept::Rows(p), Some(t)) = (&k.what, k.alone.get()) else { return None };
        if !self.plain_table(t) || !t.also.is_empty() || !t.keys.is_empty() {
            return None;
        }
        let Some(Value::Int(id)) = f.values.get(p.one_row()?.0) else { return None };
        let id = *id as u64;
        let _row = self.rows_turn.row((t.tag, id));
        let key = self.st.ids[&t.tag].find(&id);
        go!(self.small_free(w, (t.tag, id), key.as_ref(), false));
        let Some(key) = key else { return changed(0, 0) };
        let old = self.st.rows.small_get(&key).expect("every id has its row");
        if query::point_values(&self.st, p, &f.values, &key, &old).ok()?.is_none() {
            return changed(0, 0);
        }
        self.small_make(conn, open, Turned { t, key, old: Some(old), new: None, next: None }).map_or_else(|e| e.map(Err), |()| changed(1, 1))
    }

    fn small_insert(&self, w: Who, table: &str, cols: Option<&[String]>, values: &[Expr], zero_is_next: bool) -> Option<R<Output>> {
        let Who { conn, open, .. } = w;
        let t = self.st.tables.get(table)?;
        if t.parent.is_some() || !t.also.is_empty() || !t.keys.is_empty() || !self.plain_table(t) || values.is_empty() {
            return None;
        }
        let rows = [values.iter().map(|e| if let Expr::Lit(v) = e { Some(v.clone()) } else { None }).collect::<Option<Vec<Value>>>()?];
        let meta = self.st.tables.meta(t);
        let to = positions(t, &meta.vis, cols, &rows).ok()?;
        let [row] = rows;
        if to.len() != row.len() {
            return None;
        }
        let mut given: Vec<Option<Value>> = vec![None; meta.vis.len()];
        row.into_iter().zip(to).for_each(|(v, i)| given[i] = Some(v));
        let id = match &given[0] {
            None | Some(Value::Null) => None,
            Some(v) if zero_is_next && fit(v, &ID_TYPE).is_ok_and(|v| v == Value::Int(0)) => None,
            // A 0 that is meant is for the other way.
            Some(v) => Some(as_id(v, t.row_name()).ok().filter(|id| (1..i64::MAX as u64).contains(id))?),
        };
        // The row is made before an id is taken for it, so that none is lost if it is refused.
        let row = self.made_row(t, &meta.vis, &[(t.tag, id.unwrap_or(1))][..].into(), &given).ok()?;
        if id.is_none() && self.st.compiled.get(&t.tag).is_some_and(|c| !c.gens.is_empty() || !c.checks.is_empty()) {
            // They may look at the id.
            return None;
        }
        // One that gives no id takes the next, and never puts it back while a
        // row may be past it: a gap does no harm, a row written over does.
        let own = id.is_some();
        let next = |f: &mut dyn FnMut(&mut u64)| self.st.next_id.with(|m| f(m.get_mut(&t.tag).expect("a table's next id")));
        let mut before = 0;
        next(&mut |n| {
            before = *n;
            *n += u64::from(!own && *n < i64::MAX as u64);
        });
        let id = id.unwrap_or(before);
        if id >= i64::MAX as u64 {
            return None;
        }
        let _row = self.rows_turn.row((t.tag, id));
        if self.st.ids[&t.tag].find(&id).is_some() {
            return None;
        }
        let key: Key = [(t.tag, id)][..].into();
        // An id taken for a row that doesn't go in is given back, unless
        // another was taken since. No one else has this one while its lock is
        // held, and whoever is past it has moved the next id on, or will.
        let give_back = || next(&mut |n| if !own && *n == id + 1 { *n = id });
        let may = self.small_free(w, (t.tag, id), Some(&key), false);
        if !matches!(may, May::Go) {
            give_back();
        }
        go!(may);
        if let Err(e) = self.small_make(conn, open, Turned { t, key, old: None, new: Some(row), next: Some(before) }) {
            // Refused by the log, or for its size.
            give_back();
            return e.map(Err);
        }
        // With the row in: until then the next id says nothing of it, so there
        // is nothing to put back. Who takes this id meanwhile finds the row.
        if own {
            next(&mut |n| *n = (*n).max(id + 1));
        }
        let last_id = (!t.own_id()).then_some(id);
        if let Some(id) = last_id {
            self.last_ids.with(|m| m.insert(conn, id));
        }
        Some(Ok(Output::Done { affected: 1, last_id, matched: 1 }))
    }

    /// Make a change found to be free, with its row's lock had. In a
    /// transaction, that holds the row first; on its own, it goes into the
    /// log. An error: nothing was changed. It is the log's, or none if the row
    /// would take the database past its size limit: the other way says that.
    fn small_make(&self, conn: Conn, open: bool, c: Turned) -> std::result::Result<(), Option<Error>> {
        // More room is taken before anything is written, less is given back
        // after: at no moment is there less counted than there may come to be.
        let more = self.st.bytes.as_ref().map_or(0, |_| grown(&c.key, c.old.as_ref(), c.new.as_ref()));
        let counted = |n| self.st.bytes.iter().for_each(|b| b.add(n));
        // What a transaction took out is its own to use again, and no one else's.
        let net = if open && more != 0 { self.txns.look(|o| o[&conn].net) } else { 0 };
        let held = if open { held_for(net + more) - held_for(net) } else { 0 };
        if more > 0 && !self.st.bytes.as_ref().is_some_and(|b| b.claim(more, held, self.size_limit)) {
            // Another time there may be room.
            BUSY.set(true);
            return Err(None);
        }
        let op = match &c.new {
            Some(row) => Op::Put { key: c.key.clone(), row: row.clone() },
            None => Op::Del { key: c.key.clone() },
        };
        let row = *c.key.last().expect("a key");
        if open {
            let mut w = Set::default();
            w.wrote(&c.key);
            let undo = Undo::Row { key: c.key.clone(), old: c.old.clone(), next_id_before: c.next, base: None };
            self.txns.with(|o| {
                o.hold(conn, |x| x.wrote.extend(w));
                let x = o.get_mut(&conn).expect("open");
                x.ops.push(op);
                x.undo.push(undo);
                x.net += more;
                // Noted: a read that begins from here on goes by the note.
                self.rows_turn.will(row);
                self.rows_turn.did(row);
            });
            self.st.small_change(c.t, &c.key, c.old.as_ref(), c.new.as_ref(), Some(conn));
            self.st.bytes.iter().for_each(|b| b.hold(held));
            counted(more.min(0));
            return Ok(());
        }
        if let Some(log) = &self.log {
            if let Err(e) = log.commit(encode_ops(&[op])) {
                counted(-more.max(0));
                return Err(Some(Error::Log(e)));
            }
        }
        self.rows_turn.will(row);
        self.st.small_change(c.t, &c.key, c.old.as_ref(), c.new.as_ref(), None);
        self.rows_turn.did(row);
        counted(more.min(0));
        Ok(())
    }

    fn small_commit(&self, conn: Conn, open: bool) -> Option<R<Output>> {
        if !open {
            return changed(0, 0);
        }
        let (whole, owes, rows) = self.txns.look(|o| {
            let x = &o[&conn];
            (x.wrote.all || !x.wrote.ranges.is_empty(), (!x.owed.is_empty()).then(|| x.owes.set.clone()), x.owed.iter().map(Owed::row).collect::<Vec<_>>())
        });
        if whole {
            return None;
        }
        let _rows = self.rows_turn.all(rows.into_iter());
        if owes.is_some_and(|w| !self.blockers_as(conn, &Set::default(), &w, true).is_empty()) {
            return None;
        }
        // It stays among the open ones, with all it holds, until the log has it.
        let (owed, mut ops) = self.txns.with(|o| {
            let x = o.get_mut(&conn).expect("open");
            (std::mem::take(&mut x.owed), std::mem::take(&mut x.ops))
        });
        let net = self.txns.look(|o| o[&conn].net);
        let (own, mut made) = (ops.len(), Vec::with_capacity(owed.len()));
        for a in &owed {
            let t = self.st.table_of_tag(a.row().0).expect("its table").clone();
            let old = self.st.rows.small_get(a.key()).expect("no one took it away");
            let new = a.put_in(&t, old.clone());
            ops.push(Op::Put { key: a.key().clone(), row: new.clone() });
            made.push((t, a.key(), old, new));
        }
        if let (Some(log), false) = (&self.log, ops.is_empty()) {
            if log.commit(encode_ops(&ops)).is_err() {
                // As it was before: the other way asks the log again, and
                // takes the transaction back if it refuses again.
                ops.truncate(own);
                self.txns.with(|o| {
                    let x = o.get_mut(&conn).expect("open");
                    (x.owed, x.ops) = (owed, ops);
                });
                return None;
            }
        }
        if !made.is_empty() {
            let notes: Vec<Undo> = made.iter().map(|(_, key, old, _)| Undo::Row { key: (*key).clone(), old: Some(old.clone()), next_id_before: None, base: None }).collect();
            // It is by what a transaction holds that a read of one row finds its notes.
            let mut w = Set::default();
            made.iter().for_each(|(_, key, ..)| w.wrote(key));
            self.txns.with(|o| {
                o.hold(conn, |x| x.wrote.extend(w));
                o.get_mut(&conn).expect("open").undo.extend(notes);
                for a in &owed {
                    self.rows_turn.will(a.row());
                    self.rows_turn.did(a.row());
                }
            });
        }
        for (t, key, old, new) in &made {
            self.st.small_change(t, key, Some(old), Some(new), None);
            // As for a COMMIT that runs alone, its size is counted and not refused.
            if let Some(b) = &self.st.bytes {
                b.add(grown(key, Some(old), Some(new)));
            }
        }
        self.st.bytes.iter().for_each(|b| b.ended(net));
        let (x, none) = self.txns.with(|o| (o.remove(conn).expect("open"), o.is_empty()));
        if none {
            self.rows_turn.none_are_open();
        }
        // Whoever began to wait did so before any small write ran: with the
        // database alone. The server wakes them, seeing that one ended.
        if self.waits.look(|w| !w.is_empty()) {
            self.waits.with(|w| no_longer_waited_for(w, conn));
        }
        self.st.owed.with(|o| o.remove(&conn));
        let mine = self.st.deltas.with(|d| d.remove(&conn));
        if mine.is_some() {
            self.st.pending.with(|p| no_longer(p, mine));
        }
        if !x.wrote.is_empty() || !x.locked.is_empty() || !x.owes.is_empty() {
            self.rows_turn.ends.fetch_add(1, Relaxed);
        }
        changed(0, 0)
    }
}

/// How many bytes more a changed row takes.
fn grown(key: &Key, old: Option<&Row>, new: Option<&Row>) -> i64 {
    let of = |r: Option<&Row>| r.map_or(0, |r| row_bytes(key, r));
    of(new) - of(old)
}

impl State {
    /// Put a row in, change it or take it out, for a small write: one whose
    /// links and unique values are none, or stay as they are. `whose`: the
    /// transaction it isn't committed with yet.
    fn small_change(&self, t: &Table, key: &Key, old: Option<&Row>, new: Option<&Row>, whose: Option<Conn>) {
        let id = key.last().expect("a key").1;
        match (old, new) {
            (Some(_), Some(new)) => self.rows.small_put(key, new.clone()),
            (None, Some(new)) => {
                self.rows.small_new(key, new.clone());
                self.ids[&t.tag].with(|m| m.insert_new(id, key.clone()));
            }
            (Some(_), None) => {
                self.ids[&t.tag].with(|m| m.remove_held(id));
                self.rows.small_gone(key);
            }
            (None, None) => return,
        }
        if let Some(new) = new {
            self.bounds.with(|b| widen(b, t.tag, new));
        }
        for ix in self.indexes.get(&t.tag).into_iter().flatten() {
            let (was, now) = (old.map(|r| ix.entry(key, r)), new.map(|r| ix.entry(key, r)));
            if was != now {
                ix.map.with(|m| {
                    if let Some(e) = was {
                        m.remove_held((e, id));
                    }
                    if let Some(e) = now {
                        m.insert_new((e, id), ());
                    }
                });
            }
        }
        if let Some(c) = whose {
            self.deltas.with(|d| not_yet(d.entry(c).or_default(), t.tag, key, old, new));
            self.pending.with(|p| not_yet(p, t.tag, key, old, new));
        }
        let mut k = (t.tag, Key::new());
        for n in 0..key.len() {
            k.1.extend_from_slice(&key[n.saturating_sub(1)..n]);
            self.kept.with(|m| {
                if m.update(&k, || Tally::none(t), |e| tally_row(t, e, old, new)) {
                    m.remove(&k);
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::shaped;

    /// An INSERT that has to wait gives back the id it took; not if another
    /// was taken since. It is stopped in between by its row's lock, had here.
    #[test]
    fn an_id_given_back_is_never_below_one_taken_since() {
        for taken in [false, true] {
            let mut d = Db::in_memory();
            d.execute_all("CREATE TABLE t (n INT NOT NULL); INSERT INTO t (n) VALUES (1)").unwrap();
            let tag = d.st.tables["t"].tag;
            // Who reads the whole table in a transaction keeps new rows out.
            d.run_as(1, Stmt::Begin, false).unwrap();
            d.run_as(1, crate::sql::parse("SELECT COUNT(*) FROM t WHERE n > 0").unwrap().remove(0), true).unwrap();
            let (d, next) = (&d, |f: &mut dyn FnMut(&mut u64)| d.st.next_id.with(|m| f(m.get_mut(&tag).unwrap())));
            let _small = Small::start();
            let row = d.rows_turn.row((tag, 2));
            std::thread::scope(|s| {
                let t = s.spawn(|| {
                    let i = shaped("INSERT INTO t (n) VALUES (2)").unwrap();
                    d.small_or_wait(2, &i.stmt, Some(&i.fill))
                });
                let (mut n, from) = (0, std::time::Instant::now());
                while n != 3 {
                    assert!(from.elapsed().as_secs() < 20, "it took no id: {n}");
                    next(&mut |x| n = *x);
                }
                if taken {
                    next(&mut |x| *x += 1);
                }
                drop(row);
                assert!(matches!(t.join().unwrap(), Some(Err(Error::Blocked(_)))));
            });
            let mut n = 0;
            next(&mut |x| n = *x);
            assert_eq!(n, if taken { 4 } else { 2 }, "taken since: {taken}");
        }
    }
}
