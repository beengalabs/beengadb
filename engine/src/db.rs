//! The database: tables, rows stored by owner, transactions, and the log.
//!
//! Every change is checked, applied in memory with a note of how to take it
//! back, and written to the log when its transaction commits. If the write
//! fails, the notes take every change back, so nothing that isn't in the log
//! is ever left in memory. Reopening reads the log and applies it again.
//!
//! Rows are in memory over pages on disk (`pages.rs`), with only the blocks in
//! use read in. Many transactions may be open; each holds what it touches.

use crate::bulk::{number, Change, Is, Rows, Rule};
use crate::latch::Latch;
use crate::store::Layered;
use crate::short::{Few, NumMap};
use crate::catalog::{Column, ForeignKey, Key, LinkKind, OnDelete, Reader, Row, Table, Writer};
use crate::log::{DbLog, Disk, Flush, Log, LogError, Mark, Medium, Recovery};
use crate::pages::{self, Codec, Opened, PageFile, PageWriter};
use std::borrow::Cow;
use std::ops::Bound;
use std::path::PathBuf;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;
use crate::query;
use crate::sql::{parse, AlterAction, ColDef, ColPlace, Expr, Fill, ForeignDef, From, IndexDef, InsertSource, Stmt};
use crate::types::{compare, describe, fit, rescale_exact, Entry, OrdVal, Type, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Debug)]
pub enum Error {
    /// The SQL couldn't be read.
    Parse(String),
    /// The statement was read and refused. Nothing changed.
    Refused(String),
    /// The log couldn't be written or read. Nothing changed.
    Log(LogError),
    /// The statement needs what these connections' open transactions hold.
    /// Nothing changed: run it again once one of them ends.
    Blocked(Vec<Conn>),
    /// Waiting would wait for ever: the connection's transaction was rolled back.
    Deadlock,
    /// The statement would take the database past its size limit. Nothing changed.
    Full(String),
    /// The statement ran past the time limit and was stopped. Nothing changed.
    TimedOut,
    /// Refused by a key, with MySQL's error number: 1062 a duplicate in a
    /// unique index or id, 1452 a link to a row that isn't there, 1451 a
    /// row other rows link to. Nothing changed.
    Key(u16, String),
    /// The statement needs an index that a bulk change hasn't reached yet
    ///. Nothing changed. `run` brings the table's indexes up to
    /// date and runs it again, so only a reader sharing the database sees this.
    Stale(u32),
    /// A stored procedure stopped, with MySQL's error number. The statements
    /// it had finished stay done.
    Routine(u16, String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Parse(m) | Error::Refused(m) | Error::Key(_, m) | Error::Routine(_, m) => write!(f, "{m}"),
            Error::Log(e) => write!(f, "{e}"),
            Error::Blocked(c) => write!(f, "the statement waits for the open transaction of connection {}", c.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(", ")),
            Error::Deadlock => write!(f, "Deadlock found when trying to get lock; try restarting transaction"),
            Error::Full(m) => write!(f, "{m}"),
            Error::Stale(_) => write!(f, "an index waits for a bulk change: run the statement with the database to itself"),
            Error::TimedOut => write!(f, "Query execution was interrupted, maximum statement execution time exceeded"),
        }
    }
}

/// How a unique index's refusal starts, as MySQL's does.
const DUPLICATE: &str = "Duplicate entry ";

/// About how many bytes a stored row takes: its key and its values.
pub(crate) fn row_bytes(key: &Key, row: &Row) -> i64 {
    12 * key.len() as i64 + row.iter().map(value_bytes).sum::<i64>()
}

fn value_bytes(v: &Value) -> i64 {
    match v {
        Value::Null | Value::Bool(_) => 1,
        Value::Date(_) => 4,
        Value::Int(_) | Value::Double(_) | Value::Ts(_) => 8,
        Value::Dec { .. } => 16,
        Value::Text(s) | Value::Json(s) => 4 + s.len() as i64,
    }
}

/// What the stored rows take, for the size limit. Small writes, which run
/// beside each other, count here too.
///
/// What an open transaction took out may come back with a ROLLBACK, so it is
/// `held`: no room for others until the COMMIT. The limit is for both together.
/// Held bytes are added before they are taken from `now`, and the other way
/// round, so that whoever reads `now` and then `held` never sees too little.
#[derive(Default)]
pub(crate) struct Stored {
    now: std::sync::atomic::AtomicI64,
    held: std::sync::atomic::AtomicI64,
}

/// What is held for a transaction that made the rows `net` bytes larger.
fn held_for(net: i64) -> i64 {
    (-net).max(0)
}

impl Stored {
    pub fn new(n: i64) -> Stored {
        Stored { now: n.into(), held: 0.into() }
    }

    pub fn now(&self) -> i64 {
        self.now.load(SeqCst)
    }

    /// What the limit is for.
    pub fn all(&self) -> i64 {
        let now = self.now();
        now + self.held.load(SeqCst)
    }

    /// For one who has the database alone.
    pub fn alone(&mut self) -> &mut i64 {
        self.now.get_mut()
    }

    pub fn add(&self, n: i64) {
        if n != 0 {
            self.now.fetch_add(n, SeqCst);
        }
    }

    pub fn hold(&self, n: i64) {
        if n != 0 {
            self.held.fetch_add(n, SeqCst);
        }
    }

    /// A transaction that made the rows `net` bytes larger ended.
    pub fn ended(&self, net: i64) {
        self.hold(-held_for(net));
    }

    /// Take `n` bytes before anything is written, if they fit; `held` is how
    /// many more are held after. However many ask at once, what is given
    /// never passes the limit.
    pub fn claim(&self, n: i64, held: i64, limit: Option<u64>) -> bool {
        let mut had = self.now();
        while n + held <= 0 || limit.is_none_or(|l| (had + self.held.load(SeqCst) + n + held).max(0) as u64 <= l) {
            match self.now.compare_exchange_weak(had, had + n, SeqCst, SeqCst) {
                Ok(_) => return true,
                Err(now) => had = now,
            }
        }
        false
    }
}

/// A connection, as the server numbers them. `Db::run` is connection 0.
pub type Conn = u64;

/// What a statement read, or what a transaction holds. Rows are
/// named by (table tag, id).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Set {
    /// Rows by table and id: read by id (found or not), or put or deleted.
    pub rows: Few<(u32, u64), 4>,
    /// Read: whether a row is there, and where, but none of its values: an
    /// addition to the row by another transaction (`adds.rs`) doesn't matter.
    pub there: Few<(u32, u64), 4>,
    /// Read: all the rows under this owner. Written: every owner above a row put or deleted.
    pub under: Few<(u32, u64), 4>,
    /// Read: the whole table. Written: a table with a row put or deleted.
    pub tables: Few<u32, 4>,
    /// Values of a unique index (tag, index name), checked or given or taken away.
    pub unique: BTreeSet<(u32, String, Entry)>,
    /// Counts of links to a row, checked or changed.
    pub refs: Few<(u32, u64), 4>,
    /// Totals of a place that a CHECK on totals watches, checked or changed.
    pub places: BTreeSet<(u32, Key)>,
    /// Kept totals of a table's rows under one owner, (table tag, owner):
    /// read by a query, or changed by a row put or deleted under it.
    pub kept: Few<(u32, (u32, u64)), 4>,
    /// Written: every row of a table under a place (all of them, for the
    /// empty key), by the bulk rule of this number.
    pub ranges: Vec<(u32, Key, u64)>,
    /// Everything: a change to a table's definition, an index or a top list.
    pub all: bool,
    /// Read only: tables read through an index or whole, each with the
    /// conditions every row it gave had to pass. It meets a write to the
    /// table only if the row written passes them, as it was or as it is.
    pub scans: Vec<ScanNote>,
}

/// A read of some of a table's rows: those that pass `filters`, which read
/// the row's values at the places of `srcs`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ScanNote {
    pub tag: u32,
    pub srcs: Arc<Vec<Src>>,
    pub filters: Vec<query::B>,
}

impl Set {
    /// For a footprint that is kept (SELECT ... FOR UPDATE): a table read
    /// in part is held whole, so no row can come into what was read.
    fn coarsen(&mut self) {
        for s in self.scans.drain(..) {
            self.tables.insert(s.tag);
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.all && self.ranges.is_empty() && self.scans.is_empty() && self.rows.is_empty() && self.there.is_empty() && self.under.is_empty() && self.tables.is_empty() && self.unique.is_empty() && self.refs.is_empty() && self.places.is_empty() && self.kept.is_empty()
    }

    fn extend(&mut self, o: Set) {
        self.rows.extend(o.rows);
        self.there.extend(o.there);
        self.under.extend(o.under);
        self.tables.extend(o.tables);
        self.unique.extend(o.unique);
        self.refs.extend(o.refs);
        self.places.extend(o.places);
        self.kept.extend(o.kept);
        self.ranges.extend(o.ranges);
        self.all |= o.all;
        self.scans.extend(o.scans);
    }

    /// A row put or deleted at this key.
    fn wrote(&mut self, key: &Key) {
        let (tag, id) = *key.last().unwrap();
        self.rows.insert((tag, id));
        self.tables.insert(tag);
        self.under.extend(key[..key.len() - 1].iter().copied());
        self.kept.extend(key[..key.len() - 1].iter().map(|o| (tag, *o)));
    }
}

/// A set in 512 bits, one or more for each thing in it. Two sets that meet
/// have a bit in common; two with none in common don't meet. So most open
/// transactions are ruled out without looking at what they hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sketch([u64; 8]);

impl Sketch {
    const NONE: Sketch = Sketch([0; 8]);
    const ALL: Sketch = Sketch([u64::MAX; 8]);

    fn add(&mut self, kind: u64, a: u64, b: u64) {
        let x = (kind ^ a.rotate_left(20)).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ b;
        let x = x.wrapping_mul(0xD6E8_FEB8_6659_FD93);
        let bit = (x ^ (x >> 32)).wrapping_mul(0xD6E8_FEB8_6659_FD93) >> 55;
        self.0[(bit >> 6) as usize] |= 1 << (bit & 63);
    }

    fn join(&mut self, o: &Sketch) {
        self.0.iter_mut().zip(&o.0).for_each(|(a, b)| *a |= b);
    }

    fn meets(&self, o: &Sketch) -> bool {
        self.0.iter().zip(&o.0).any(|(a, b)| a & b != 0)
    }
}

impl Set {
    /// What two transactions can't both change: rows and unique values.
    fn sketch_own(&self) -> Sketch {
        if self.all || !self.ranges.is_empty() {
            return Sketch::ALL;
        }
        let mut k = Sketch::NONE;
        self.rows.iter().for_each(|(t, i)| k.add(1, *t as u64, *i));
        // By the table alone: seldom more than a few, and any may meet.
        self.unique.iter().for_each(|(t, ..)| k.add(4, *t as u64, 0));
        k
    }

    /// Everything in it. A table read in part counts as the table.
    fn sketch(&self) -> Sketch {
        let mut k = self.sketch_own();
        self.there.iter().for_each(|(t, i)| k.add(1, *t as u64, *i));
        self.under.iter().for_each(|(t, i)| k.add(2, *t as u64, *i));
        self.tables.iter().chain(self.scans.iter().map(|s| &s.tag)).for_each(|t| k.add(3, *t as u64, 0));
        self.refs.iter().for_each(|(t, i)| k.add(5, *t as u64, *i));
        self.places.iter().for_each(|(t, _)| k.add(6, *t as u64, 0));
        self.kept.iter().for_each(|(t, (o, i))| k.add(7, (*t as u64) << 32 | *o as u64, *i));
        k
    }
}

/// What a transaction holds, with its sketch: only `extend` changes either.
struct Hold {
    set: Set,
    sketch: Sketch,
}

impl Default for Hold {
    fn default() -> Hold {
        Hold { set: Set::default(), sketch: Sketch::NONE }
    }
}

impl Hold {
    fn extend(&mut self, o: Set) {
        self.sketch.join(&o.sketch());
        self.set.extend(o);
    }
}

impl std::ops::Deref for Hold {
    type Target = Set;
    fn deref(&self) -> &Set {
        &self.set
    }
}

fn meet_b<T: Ord>(a: &BTreeSet<T>, b: &BTreeSet<T>) -> bool {
    let (s, l) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    s.iter().any(|x| l.contains(x))
}

/// Whether what was read meets what was written.
fn reads_meet(r: &Set, w: &Set) -> bool {
    reads_meet_but_scans(r, w) || r.scans.iter().any(|s| w.tables.contains(&s.tag))
}

/// `reads_meet`, leaving out the tables read in part: `Db::read_meets` looks at those row by row.
fn reads_meet_but_scans(r: &Set, w: &Set) -> bool {
    if w.all {
        return !r.is_empty();
    }
    if r.all {
        return !w.is_empty();
    }
    r.rows.meets(&w.rows) || r.there.meets(&w.rows) || r.under.meets(&w.under) || r.tables.meets(&w.tables) || meet_b(&r.unique, &w.unique) || r.refs.meets(&w.refs) || meet_b(&r.places, &w.places) || r.kept.meets(&w.kept)
}

/// Whether two sets of writes change the same row or unique value. Link
/// counts and totals are sums: two transactions may both add to them.
fn writes_meet(a: &Set, b: &Set) -> bool {
    if a.all || b.all {
        return !a.is_empty() && !b.is_empty();
    }
    a.rows.meets(&b.rows) || meet_b(&a.unique, &b.unique)
}

pub(crate) type R<T> = Result<T, Error>;

pub(crate) fn refuse<T>(m: impl Into<String>) -> R<T> {
    Err(Error::Refused(m.into()))
}

/// What a statement reads, writes, and whether it changes tables themselves.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Touch {
    pub read: Vec<String>,
    pub write: Vec<String>,
    pub schema: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OutCol {
    pub name: String,
    /// The column's type when the result is a plain column.
    pub ty: Option<Type>,
    /// The name as written, if not all in lower case.
    pub shown: Option<String>,
}

/// Headers as the query wrote them, and for `*` as the table declared them:
/// names here are kept in lower case, but MySQL shows them as written.
pub fn show_headers(q: &crate::sql::Query, columns: &mut [OutCol]) {
    let mut at = 0;
    for (inner, shown, _) in q.headers().into_iter().flatten() {
        if let Some(i) = (at..columns.len()).find(|&i| columns[i].name == inner) {
            columns[i].name = shown;
            columns[i].shown = None;
            at = i + 1;
        }
    }
    for c in columns {
        if let Some(s) = c.shown.take() {
            c.name = s;
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Output {
    Rows { columns: Vec<OutCol>, rows: Vec<Vec<Value>> },
    /// `affected` counts rows changed, as MySQL reports by default (an
    /// UPDATE that sets a row to what it was doesn't count, nor does an ON
    /// DUPLICATE KEY UPDATE that changes nothing). `matched` counts rows found
    /// to change (1 for each such row), what a client that asks for found rows gets.
    Done { affected: u64, last_id: Option<u64>, matched: u64 },
}

impl Output {
    pub fn rows(&self) -> &[Vec<Value>] {
        match self {
            Output::Rows { rows, .. } => rows,
            Output::Done { .. } => &[],
        }
    }
}

/// One change, as written to the log. Replaying these needs no checks.
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    Create(Table),
    /// Drops the table and every row in it.
    Drop(String),
    Put { key: Key, row: Row },
    Del { key: Key },
    /// A change to every row of the table `tag` under one place (all of
    /// them, for the empty key) that passes the rule's conditions.
    Bulk { tag: u32, scope: Key, rule: Rule },
    /// An index on columns of a table, by their visible names.
    Index { table: String, name: String, cols: Vec<String>, unique: bool },
    DropIndex { table: String, name: String },
    /// A top list: the rows of `on` in order of the total of `child`'s
    /// column `col` (or of how many rows, with no column) under each,
    /// largest first, over the whole table or within each row of `within`.
    Top { name: String, on: String, child: String, col: Option<String>, within: Option<String> },
    DropTop { name: String },
    /// The next id given in a table is at least `next` (ALTER TABLE ... AUTO_INCREMENT).
    NextId { table: String, next: u64 },
    /// A table's columns, defaults, CHECKs or comment changed (ALTER TABLE).
    /// Only while it holds no rows and no indexes of its own: ALTER TABLE
    /// takes its rows out first and puts them back after, reshaped.
    Redefine(Table),
    /// A table gets a new name; the `<name>_id` columns of the tables it owns
    /// and that link to it are renamed with it.
    Rename { from: String, to: String },
    /// A question asked in plain words, the SQL the model wrote and what came
    /// of it. Written to the log by itself, at once: a ROLLBACK doesn't take
    /// it back.
    Asked(Question),
    /// A stored procedure is kept (its CREATE PROCEDURE as written), or with
    /// no text, dropped.
    Routine { name: String, text: Option<String> },
}

/// One question asked with ASK, or a change confirmed with ASK CONFIRM.
#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    pub user: String,
    /// Microseconds since 1970, by the server's clock.
    pub at: u64,
    pub question: String,
    /// The model that wrote the SQL ("" for a confirmation).
    pub model: String,
    /// The SQL, or "" when the model wrote none.
    pub sql: String,
    /// What came of it: rows given, a change waiting for a yes, a refusal.
    pub outcome: String,
}

/// Kept totals of one table's rows under one place: the whole table (an
/// empty key) or one row of an owner (that row's key).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Tally {
    pub rows: u64,
    /// For each stored value (ALSO links, then columns): how many aren't
    /// NULL, and for whole numbers and decimals their sum, at the column's
    /// scale. The sum is None for other types, and once it is past what
    /// 128 bits hold; a place with no rows left starts again from nothing.
    pub cols: Vec<(u64, Option<i128>)>,
}

/// A top list, as `Op::Top` declares it, with its entries kept in order.
#[derive(Clone, Debug)]
pub(crate) struct Top {
    pub name: String,
    pub on: String,
    pub child: String,
    pub col: Option<String>,
    pub within: Option<String>,
    pub child_tag: u32,
    /// Levels above `on`: its rows' keys are this long, plus one.
    pub depth: usize,
    pub within_depth: Option<usize>,
    /// The stored place of the column summed; None counts rows.
    pub pos: Option<usize>,
    /// A sum went past 128 bits: the list can't be trusted, and isn't used.
    pub broken: bool,
    /// (the `within` row's id or 0, the total with NULL last, the `on` row's key).
    pub set: BTreeSet<(u64, std::cmp::Reverse<Option<i128>>, Key)>,
}

/// A value's part in a kept sum.
fn sum_part(v: &Value) -> Option<i128> {
    match v {
        Value::Int(i) => Some(*i as i128),
        Value::Dec { v, .. } => Some(*v),
        _ => None,
    }
}

/// Which stored values of a table's rows are summed: links and whole
/// numbers and decimals. Floating point isn't: its sum depends on the order
/// the values are added in.
fn summed(t: &Table) -> Vec<bool> {
    let mut v = vec![true; t.also.len()];
    v.extend(t.columns.iter().map(|c| matches!(c.ty, Type::Int { .. } | Type::Decimal { .. })));
    v
}

/// Count one value in or out of a column's kept total.
fn tally_value(c: &mut (u64, Option<i128>), v: &Value, add: bool) {
    if v.is_null() {
        return;
    }
    if add {
        c.0 += 1;
    } else {
        c.0 -= 1;
    }
    if let Some(s) = c.1 {
        c.1 = sum_part(v).and_then(|x| if add { s.checked_add(x) } else { s.checked_sub(x) });
    }
}

impl Tally {
    /// The totals of a place of `t` with no rows.
    fn none(t: &Table) -> Tally {
        Tally { rows: 0, cols: summed(t).into_iter().map(|s| (0, s.then_some(0))).collect() }
    }

    /// Add the totals of rows put in beside these.
    fn join(&mut self, o: &Tally) {
        self.rows += o.rows;
        for (c, o) in self.cols.iter_mut().zip(&o.cols) {
            c.0 += o.0;
            // A column with no value so far has a sum of 0, and one that isn't known stays so.
            c.1 = c.1.zip(o.1).and_then(|(a, b)| a.checked_add(b));
        }
    }

    fn count(&mut self, row: &Row, add: bool) {
        if add {
            self.rows += 1;
        } else {
            self.rows -= 1;
        }
        for (c, v) in self.cols.iter_mut().zip(row) {
            tally_value(c, v, add);
        }
    }
}

/// One row of a place was `old` and is now `new`: count that in its totals.
/// Whether it has no rows left.
fn tally_row(t: &Table, e: &mut Tally, old: Option<&Row>, new: Option<&Row>) -> bool {
    match (old, new) {
        // The only row there: its totals are its own values.
        (Some(_), Some(new)) if e.rows == 1 => {
            *e = Tally::none(t);
            e.count(new, true);
        }
        (Some(old), Some(new)) => {
            for (c, (o, n)) in e.cols.iter_mut().zip(old.iter().zip(new)) {
                if o != n {
                    tally_value(c, o, false);
                    tally_value(c, n, true);
                }
            }
        }
        (Some(old), None) => e.count(old, false),
        (None, Some(new)) => e.count(new, true),
        (None, None) => {}
    }
    e.rows == 0
}

/// Count a change to a row in the changes of every place it is under.
fn not_yet(places: &mut NumMap<(u32, Key), Delta>, tag: u32, key: &Key, old: Option<&Row>, new: Option<&Row>) {
    let mut k = (tag, Key::new());
    for n in 0..key.len() {
        k.1.extend_from_slice(&key[n.saturating_sub(1)..n]);
        if let Some(d) = places.get_mut(&k) {
            d.change_row(old, new);
        } else {
            places.entry(k.clone()).or_default().change_row(old, new);
        }
    }
}

/// Whether waiting for `on` leads back to `conn`.
fn leads_back(waits: &NumMap<Conn, Vec<Conn>>, conn: Conn, on: &[Conn]) -> bool {
    let mut todo: Vec<Conn> = on.to_vec();
    let mut seen = std::collections::HashSet::new();
    while let Some(c) = todo.pop() {
        if c == conn {
            return true;
        }
        if seen.insert(c) {
            todo.extend(waits.get(&c).into_iter().flatten().copied());
        }
    }
    false
}

/// No one waits for this connection's transaction any more: it ended.
fn no_longer_waited_for(waits: &mut NumMap<Conn, Vec<Conn>>, conn: Conn) {
    for w in waits.values_mut() {
        w.retain(|c| *c != conn);
    }
}

/// Take an ended transaction's changes out of the sum of them all.
fn no_longer(pending: &mut NumMap<(u32, Key), Delta>, mine: Option<NumMap<(u32, Key), Delta>>) {
    for (k, d) in mine.unwrap_or_default() {
        // While all changes under a place come to nothing together, it has
        // no entry: without these, the others' are left.
        match pending.entry(k) {
            std::collections::hash_map::Entry::Vacant(e) => {
                let mut p = Delta::default();
                p.plus(&d, -1);
                if !p.is_zero() {
                    e.insert(p);
                }
            }
            std::collections::hash_map::Entry::Occupied(mut e) => {
                e.get_mut().plus(&d, -1);
                if e.get().is_zero() {
                    e.remove();
                }
            }
        }
    }
}

/// A table's smallest and largest numbers, with a row put in.
fn widen(bounds: &mut NumMap<u32, Vec<Option<(i128, i128)>>>, tag: u32, row: &Row) {
    for (b, v) in bounds.get_mut(&tag).into_iter().flatten().zip(row) {
        if let Some(n) = number(v) {
            *b = Some(b.map_or((n, n), |(lo, hi)| (lo.min(n), hi.max(n))));
        }
    }
}

/// Which visible column each value of an INSERT's rows is for.
fn positions(t: &Table, vis: &[Vis], cols: Option<&[String]>, rows: &[Vec<Value>]) -> R<Vec<usize>> {
    Ok(match cols {
        None => {
            // As declared; the engine's own columns may be left out.
            let all = column_order(t, vis);
            let own: Vec<usize> = all.iter().copied().filter(|i| if t.order.is_empty() { *i != 0 } else { t.order.contains(&vis[*i].name) }).collect();
            let n = rows.iter().map(|r| r.len()).find(|n| *n > 0).unwrap_or(all.len());
            let with_id: Vec<usize> = if own.contains(&0) { own.clone() } else { std::iter::once(0).chain(own.iter().copied()).collect() };
            [with_id, own].into_iter().find(|v| v.len() == n).unwrap_or(all)
        }
        Some(names) => {
            let mut p = Vec::new();
            for n in names {
                let i = vis.iter().position(|v| &v.name == n).ok_or_else(|| Error::Refused(format!("{} has no column {n}", t.name)))?;
                if p.contains(&i) {
                    return refuse(format!("column {n} is named twice"));
                }
                p.push(i);
            }
            p
        }
    })
}

/// What a top list ranks a place by: None if it has no rows (it isn't in
/// the list), Some(None) for a NULL total, Err if the sum isn't known.
fn measure(tp: &Top, ty: Option<&Tally>) -> Result<Option<Option<i128>>, ()> {
    let Some(ty) = ty else { return Ok(None) };
    Ok(Some(match tp.pos {
        None => Some(ty.rows as i128),
        Some(p) => {
            let (n, s) = ty.cols[p];
            if n == 0 {
                None
            } else {
                Some(s.ok_or(())?)
            }
        }
    }))
}

/// An index: for each value of its columns, the ids of the rows that have it.
/// Indexes are built from the rows; only their definitions are in the log.
#[derive(Clone, Debug)]
pub(crate) struct Index {
    pub name: String,
    pub cols: Vec<String>,
    pub srcs: Vec<Src>,
    pub unique: bool,
    /// Made for an `ALSO` column, not by CREATE INDEX.
    pub implicit: bool,
    /// Entries: the indexed values then the row's id, so equal values sit
    /// together in id order.
    pub map: Latch<Layered<(Entry, u64), ()>>,
    /// The last bulk rule its entries show. One made since that touches its
    /// columns leaves it stale, until someone needs it (`State::fresh_index`).
    pub upto: u64,
}

impl Index {
    /// How many different sets of values there are.
    pub fn distinct(&self) -> usize {
        let mut n = 0;
        let mut last: Option<Entry> = None;
        for (e, _) in self.map.iter() {
            if last.as_ref() != Some(&e.0) {
                n += 1;
                last = Some(e.0.clone());
            }
        }
        n
    }

    /// The most rows that share one set of values.
    pub fn most_same(&self) -> u64 {
        let (mut most, mut run, mut last): (u64, u64, Option<Entry>) = (0, 0, None);
        for (e, _) in self.map.iter() {
            if last.as_ref() == Some(&e.0) {
                run += 1;
            } else {
                run = 1;
                last = Some(e.0.clone());
            }
            most = most.max(run);
        }
        most
    }

    /// The ids of the rows with these values, in order.
    pub fn same<'a>(&'a self, e: &[OrdVal]) -> impl Iterator<Item = u64> + 'a {
        let e = Entry::from(e.to_vec());
        self.map.range((e.clone(), 0)..=(e, u64::MAX)).map(|(k, _)| k.1)
    }

    fn entry(&self, key: &Key, row: &Row) -> Entry {
        self.srcs.iter().map(|s| OrdVal(read_src(*s, key, row))).collect()
    }

    /// Whether two rows with the same key have the same entry.
    fn same_entry(&self, a: &Row, b: &Row) -> bool {
        self.srcs.iter().all(|s| match *s {
            Src::Link(j) | Src::Col(j) => a[j] == b[j],
            Src::Id | Src::Owner(_) => true,
        })
    }
}

/// For each place, by stored column: how many more values aren't NULL, and
/// what is added to the sum.
type Places = Vec<(Key, Vec<(usize, i64, i128)>)>;

/// What a bulk change does, worked out before it is made.
#[derive(Default)]
struct Effect {
    /// Rows that pass the conditions, and those of them that change.
    matched: u64,
    changed: u64,
    /// Bytes the rows grow by.
    bytes: i64,
    /// For each place whose kept totals change: by stored place, how many
    /// more aren't NULL and what is added to the sum.
    places: Places,
    /// The smallest and largest number given to each place.
    given: Vec<(usize, i128, i128)>,
    /// The smallest and largest number each had before.
    taken: Vec<(usize, i128, i128)>,
    /// Worked out from the totals, with no look at the rows: `given` is empty.
    by_totals: bool,
    /// The rows that pass, with their new values, while they are few.
    few: Option<Vec<(u64, Vec<Value>)>>,
}

/// Whether a column can hold a number, given at the column's scale.
fn in_range(ty: &Type, n: i128) -> bool {
    widest(ty).is_some_and(|(lo, hi)| (lo..=hi).contains(&n))
}

/// The smallest and largest numbers a column can hold, at its scale.
fn widest(ty: &Type) -> Option<(i128, i128)> {
    match ty {
        Type::Int { .. } => ty.int_range().map(|(lo, hi)| (lo as i128, hi as i128)),
        Type::Decimal { p, .. } => 10i128.checked_pow(*p as u32).map(|m| (1 - m, m - 1)),
        _ => None,
    }
}

enum Undo {
    Asked,
    Routine { name: String, old: Option<Arc<crate::sql::Proc>> },
    /// `base`: when the row was under a rule not yet committed, how it was
    /// before that rule, and the last rule it had then.
    Row { key: Key, old: Option<Row>, next_id_before: Option<u64>, base: Option<Box<(Row, u64)>> },
    /// A bulk rule, and what it added to the kept totals.
    /// `was`: the smallest and largest number there was at each place it set, or beyond.
    Bulk { tag: u32, scope: Key, seq: u64, bytes: i64, places: Places, was: Vec<(usize, i128, i128)> },
    Created { name: String, next_tag_before: u32 },
    // The large ones are boxed: a transaction's list is mostly `Row`, and each place in it is as big as the biggest kind.
    Dropped { table: Arc<Table>, rows: Vec<(Key, Row)>, next_id: u64, indexes: Vec<Index>, refs: Vec<((u32, u64), u64)>, lifted: Option<Box<crate::bulk::Lifted>>, open: Vec<(Conn, u32, u64)> },
    IndexMade { tag: u32, name: String },
    IndexDropped { tag: u32, at: usize, index: Box<Index> },
    TopMade { name: String },
    TopDropped { at: usize, top: Box<Top> },
    NextId { tag: u32, before: u64 },
    /// `relinked`: the owner or links changed, so the ALSO indexes and the
    /// tables below were made again, and are again on undo.
    Redefined { old: Arc<Table>, kept: Vec<((u32, Key), Tally)>, compiled: Option<Box<query::Compiled>>, relinked: bool },
    Renamed { from: String, to: String },
}

/// What is worked out from a table's definition and those above it, kept
/// until any definition changes: its visible columns and the tables above it.
pub(crate) struct Meta {
    pub vis: Vec<Vis>,
    pub chain: Vec<String>,
    /// Whether a foreign key names this table's rows by a value a row holds,
    /// so a change to that value must be followed.
    pub followed: bool,
}

/// The tables by name, with what is worked out from them kept beside. Any
/// way of changing a definition goes through `DerefMut`, which forgets all
/// that was kept: there is no other way to reach the map to change it.
#[derive(Default)]
pub(crate) struct Tables {
    map: BTreeMap<String, Arc<Table>>,
    memo: std::sync::RwLock<HashMap<String, Arc<Meta>>>,
    /// How many times the map was reached to be changed.
    changes: u64,
}

impl std::ops::Deref for Tables {
    type Target = BTreeMap<String, Arc<Table>>;
    fn deref(&self) -> &BTreeMap<String, Arc<Table>> {
        &self.map
    }
}

impl std::ops::DerefMut for Tables {
    fn deref_mut(&mut self) -> &mut BTreeMap<String, Arc<Table>> {
        self.memo.get_mut().unwrap_or_else(|e| e.into_inner()).clear();
        self.changes += 1;
        &mut self.map
    }
}

impl Clone for Tables {
    fn clone(&self) -> Tables {
        Tables { map: self.map.clone(), memo: Default::default(), changes: self.changes }
    }
}

impl Tables {
    /// `visible` and `chain` for a table, kept from the last time if `t` is
    /// the table of that name here, or a copy the same as it. For any other
    /// (one being made or changed), worked out now and not kept.
    pub fn meta(&self, t: &Table) -> Arc<Meta> {
        let here = self.map.get(&t.name).is_some_and(|x| std::ptr::eq(&**x, t) || **x == *t);
        if here {
            if let Some(m) = self.memo.read().unwrap_or_else(|e| e.into_inner()).get(&t.name) {
                return Arc::clone(m);
            }
        }
        let m = Arc::new(Meta {
            vis: visible(&self.map, t),
            chain: chain(&self.map, t),
            followed: self.map.values().any(|x| x.keys.iter().any(|k| k.to == t.name && k.to_col != t.row_name())),
        });
        if here {
            self.memo.write().unwrap_or_else(|e| e.into_inner()).insert(t.name.clone(), Arc::clone(&m));
        }
        m
    }
}

#[derive(Default)]
pub(crate) struct State {
    /// What DATABASE() answers: the name the server knows this database by.
    pub name: Option<String>,
    /// Bytes the stored rows take, roughly, once a size limit asks for it.
    pub bytes: Option<Stored>,
    pub tables: Tables,
    by_tag: NumMap<u32, String>,
    next_tag: u32,
    pub rows: Rows,
    /// For a table whose values have all been seen: the smallest and largest
    /// number each stored place has held, or beyond. Never too narrow.
    bounds: Latch<NumMap<u32, Vec<Option<(i128, i128)>>>>,
    /// For each table: id to key.
    pub ids: NumMap<u32, Latch<Layered<u64, Key>>>,
    next_id: Latch<NumMap<u32, u64>>,
    /// How many `ALSO` links point at each (table tag, id).
    refs: Layered<(u32, u64), u64>,
    /// For each table: its indexes.
    pub indexes: NumMap<u32, Vec<Index>>,
    /// Kept totals, by (table tag, the key of the place: empty for the whole table).
    pub kept: Latch<Layered<(u32, Key), Tally>>,
    pub tops: Vec<Top>,
    /// Stored procedures by name, as they read.
    pub procs: BTreeMap<String, std::sync::Arc<crate::sql::Proc>>,
    /// Answer every query from rows, never from kept totals. For checks
    /// that compare the two.
    pub kept_off: bool,
    /// Each table's worked-out columns and CHECKs, bound.
    pub compiled: NumMap<u32, query::Compiled>,
    /// Places whose totals a CHECK on totals must look at when the statement ends.
    pub touched: Vec<(u32, Key)>,
    /// Every question asked with ASK, in order: the first is number 1.
    pub questions: Vec<Question>,
    /// Changes to kept totals not yet committed, by open transaction, and
    /// their sum: a read takes away other transactions' changes, so it sees
    /// what is committed and its own.
    pub deltas: Latch<NumMap<Conn, NumMap<(u32, Key), Delta>>>,
    pub pending: Latch<NumMap<(u32, Key), Delta>>,
    /// The transaction whose changes to kept totals are being recorded.
    pub recording: Option<Conn>,
    /// What each open transaction's additions not yet in the rows come to in
    /// the kept totals: its own reads add them (`adds.rs`).
    owed: Latch<NumMap<Conn, NumMap<(u32, Key), Delta>>>,
    /// Bulk rules made by transactions still open: whose, the table and the
    /// rule. They are never written into rows until they are committed.
    open_rules: Vec<(Conn, u32, u64)>,
    /// How many changes other than to rows were made or taken back: to
    /// tables, indexes, top lists and the rest. A plan kept for a
    /// statement's shape is for one value of this and of `tables.changes`.
    defs: u64,
}

/// What belongs to the statement that is running, not to the database. A
/// statement runs on one thread from start to end, and several reads may run
/// at once on different threads, so each thread has its own.
#[derive(Default)]
struct Ctx {
    /// When the running statement must stop, if there is a time limit.
    deadline: std::cell::Cell<Option<std::time::Instant>>,
    /// Rows looked at since the clock was last read.
    ticks: std::cell::Cell<u32>,
    /// What the running statement reads, while other transactions are open
    /// or it locks what it reads. None when nothing needs it.
    foot: std::cell::RefCell<Option<Set>>,
    /// The connection whose statement is running.
    reader: std::cell::Cell<Conn>,
}

thread_local! {
    static CTX: Ctx = Ctx::default();
}

/// Start noting what the running statement reads.
fn foot_start(s: Set) {
    CTX.with(|c| *c.foot.borrow_mut() = Some(s));
}

/// Stop noting, and give what was read.
fn foot_take() -> Option<Set> {
    CTX.with(|c| c.foot.borrow_mut().take())
}

/// A statement of `conn` runs on this thread until the guard goes: its
/// clock starts, and what ran here before comes back afterwards.
struct Running {
    deadline: Option<std::time::Instant>,
    ticks: u32,
    reader: Conn,
}

impl Running {
    fn start(conn: Conn, limit: Option<std::time::Duration>) -> Running {
        CTX.with(|c| Running {
            deadline: c.deadline.replace(limit.map(|l| std::time::Instant::now() + l)),
            ticks: c.ticks.replace(0),
            reader: c.reader.replace(conn),
        })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        CTX.with(|c| {
            c.deadline.set(self.deadline);
            c.ticks.set(self.ticks);
            c.reader.set(self.reader);
        });
    }
}

/// A change to one place's kept totals: rows, and for each stored value
/// how many aren't NULL and their sum (None once not known).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Delta {
    pub rows: i64,
    pub cols: Vec<(i64, Option<i128>)>,
}

impl Delta {
    fn add_row(&mut self, row: &Row, add: bool) {
        let sign = if add { 1 } else { -1 };
        self.rows += sign;
        if self.cols.len() < row.len() {
            self.cols.resize(row.len(), (0, Some(0)));
        }
        for (c, v) in self.cols.iter_mut().zip(row) {
            if v.is_null() {
                continue;
            }
            c.0 += sign;
            c.1 = match (c.1, sum_part(v)) {
                (Some(s), Some(x)) => if add { s.checked_add(x) } else { s.checked_sub(x) },
                (s, None) => s,
                (None, _) => None,
            };
        }
    }

    /// One row that was `old` and is now `new`.
    fn change_row(&mut self, old: Option<&Row>, new: Option<&Row>) {
        let (Some(o), Some(n)) = (old, new) else {
            if let Some(r) = old.or(new) {
                self.add_row(r, new.is_some());
            }
            return;
        };
        if self.cols.len() < n.len() {
            self.cols.resize(n.len(), (0, Some(0)));
        }
        for (c, (o, n)) in self.cols.iter_mut().zip(o.iter().zip(n)).filter(|(_, (o, n))| o != n) {
            for (v, sign) in [(o, -1), (n, 1)] {
                if v.is_null() {
                    continue;
                }
                c.0 += sign;
                if let (Some(s), Some(x)) = (c.1, sum_part(v)) {
                    c.1 = if sign > 0 { s.checked_add(x) } else { s.checked_sub(x) };
                }
            }
        }
    }

    fn plus(&mut self, o: &Delta, sign: i64) {
        self.rows += sign * o.rows;
        if self.cols.len() < o.cols.len() {
            self.cols.resize(o.cols.len(), (0, Some(0)));
        }
        for (c, x) in self.cols.iter_mut().zip(&o.cols) {
            c.0 += sign * x.0;
            c.1 = match (c.1, x.1) {
                (Some(a), Some(b)) => if sign > 0 { a.checked_add(b) } else { a.checked_sub(b) },
                _ => None,
            };
        }
    }

    fn is_zero(&self) -> bool {
        self.rows == 0 && self.cols.iter().all(|c| c.0 == 0 && c.1 == Some(0))
    }
}

impl Codec for Tally {
    fn put(&self, w: &mut Writer) {
        w.u64(self.rows);
        self.cols.put(w);
    }
    fn take(r: &mut Reader) -> Option<Self> {
        Some(Tally { rows: r.u64()?, cols: Codec::take(r)? })
    }
}

/// Two index entries of the same values, not just equal in sort order: an
/// whole number 3 and a decimal 3.0 are different entries.
/// A page file that can't be used goes aside, under its name with
/// ".set-aside" added, replacing any earlier one. Gives the note to show.
fn set_aside(path: &std::path::Path, why: &str) -> String {
    let mut aside = path.as_os_str().to_owned();
    aside.push(".set-aside");
    let moved = std::fs::rename(path, PathBuf::from(&aside));
    let _ = std::fs::remove_file(pages::suspect_mark(path));
    match moved {
        Ok(()) => format!("the page file wasn't used ({why}); it was moved to {} and the whole log replayed", PathBuf::from(aside).display()),
        Err(e) => format!("the page file wasn't used ({why}), and couldn't be moved aside ({e}); the whole log was replayed"),
    }
}

impl State {
    /// A transaction ended: its changes to kept totals are no longer pending.
    fn forget(&mut self, conn: Conn) {
        self.open_rules.retain(|(c, ..)| *c != conn);
        self.owed.remove(&conn);
        let mine = self.deltas.remove(&conn);
        no_longer(&mut self.pending, mine);
    }

    /// The kept totals of a place as the running statement's connection
    /// sees them: what is committed and its own changes. Err if other
    /// transactions' changes can't be taken away (a sum no longer known).
    pub(crate) fn seen_tally(&self, tag: u32, place: &Key) -> Result<Option<Tally>, ()> {
        let k = (tag, place.clone());
        let mut t = self.tally_without_others(&k)?;
        if let (Some(t), Some(d)) = (&mut t, self.owed.get(&CTX.with(|c| c.reader.get())).and_then(|m| m.get(&k))) {
            for (c, (_, by)) in t.cols.iter_mut().zip(&d.cols) {
                if let Some(s) = c.1 {
                    c.1 = Some(by.and_then(|by| s.checked_add(by)).ok_or(())?);
                }
            }
        }
        Ok(t)
    }

    fn tally_without_others(&self, k: &(u32, Key)) -> Result<Option<Tally>, ()> {
        let raw = self.kept.get(k).map(|t| t.into_owned());
        let Some(all) = self.pending.get(k) else { return Ok(raw) };
        let mut others = all.clone();
        if let Some(mine) = self.deltas.get(&CTX.with(|c| c.reader.get())).and_then(|m| m.get(k)) {
            others.plus(mine, -1);
        }
        if others.is_zero() {
            return Ok(raw);
        }
        let n = others.cols.len().max(raw.as_ref().map_or(0, |t| t.cols.len()));
        let mut t = raw.unwrap_or(Tally { rows: 0, cols: vec![(0, Some(0)); n] });
        let rows = t.rows as i64 - others.rows;
        if rows < 0 {
            return Err(());
        }
        if rows == 0 {
            return Ok(None);
        }
        t.rows = rows as u64;
        for (i, c) in t.cols.iter_mut().enumerate() {
            let (dn, ds) = others.cols.get(i).copied().unwrap_or((0, Some(0)));
            let count = c.0 as i64 - dn;
            if count < 0 {
                return Err(());
            }
            c.0 = count as u64;
            c.1 = match (c.1, ds) {
                (None, _) => None,
                (Some(a), Some(b)) => Some(a.checked_sub(b).ok_or(())?),
                (Some(_), None) => return Err(()),
            };
        }
        Ok(Some(t))
    }

    /// Note something the running statement reads, if reads are being noted.
    pub(crate) fn note(&self, f: impl FnOnce(&mut Set)) {
        CTX.with(|c| {
            if let Some(s) = c.foot.borrow_mut().as_mut() {
                f(s);
            }
        });
    }

    /// The state as it is now, to be read while this one goes on.
    /// Top lists aren't in it: a query one answers is quick, and any other
    /// way of answering it gives the same.
    fn share(&mut self) -> State {
        let one = |ix: &mut Index| Index { name: ix.name.clone(), cols: ix.cols.clone(), srcs: ix.srcs.clone(), unique: ix.unique, implicit: ix.implicit, map: ix.map.share().into(), upto: ix.upto };
        State {
            name: self.name.clone(),
            tables: self.tables.clone(),
            by_tag: self.by_tag.clone(),
            next_tag: self.next_tag,
            rows: self.rows.share(),
            bounds: self.bounds.clone(),
            ids: self.ids.iter_mut().map(|(t, m)| (*t, m.share().into())).collect(),
            next_id: self.next_id.clone(),
            refs: self.refs.share(),
            indexes: self.indexes.iter_mut().map(|(t, l)| (*t, l.iter_mut().map(one).collect())).collect(),
            kept: self.kept.share().into(),
            kept_off: self.kept_off,
            compiled: self.compiled.clone(),
            deltas: self.deltas.clone(),
            pending: self.pending.clone(),
            open_rules: self.open_rules.clone(),
            defs: self.defs,
            ..State::default()
        }
    }

    /// Bring back together what `share` put apart, `budget` changes at most.
    /// True if there is more to do now.
    fn fold(&mut self, mut budget: usize) -> bool {
        let b = &mut budget;
        let mut more = self.rows.fold(b) | self.kept.fold(b) | self.refs.fold(b);
        for m in self.ids.values_mut() {
            more |= m.fold(b);
        }
        for ix in self.indexes.values_mut().flatten() {
            more |= ix.map.fold(b);
        }
        more
    }

    /// Put every sorted map aside as it is now, for a checkpoint to write,
    /// and go on over them. No transaction may be open.
    fn freeze(&mut self, mark: &Mark) -> Saved {
        // The indexes are written as they are, so they come up to date first;
        // the rows get their rules as they are written.
        for tag in self.rows.ruled_tables() {
            self.settle_indexes(tag);
        }
        let (blob, entries, ranges) = (self.catalog(mark), self.entries(), self.ruled_ranges());
        let mut tags: Vec<u32> = self.ids.keys().copied().collect();
        tags.sort_unstable();
        let mut indexes = Vec::new();
        for tag in &tags {
            for (i, ix) in self.indexes.get_mut(tag).into_iter().flatten().enumerate() {
                indexes.push((format!("ix/{tag}/{i}"), ix.map.freeze()));
            }
        }
        let ids = tags.iter().map(|t| (format!("ids/{t}"), self.ids.get_mut(t).expect("a table").freeze())).collect();
        Saved { rows: self.rows.freeze(), ranges, kept: self.kept.freeze(), refs: self.refs.freeze(), ids, indexes, blob, transactions: mark.entries, entries }
    }

    /// Put each map that stands on one put aside on what was written of it.
    /// `undo`: what open transactions keep to take themselves back, which can
    /// hold an index dropped since. A map that is gone is passed over.
    fn land<'a>(&mut self, s: &Saved, o: &mut Opened, undo: impl Iterator<Item = &'a mut Undo>) -> std::io::Result<()> {
        if self.rows.stands_on() == Some(Arc::as_ptr(&s.rows) as usize) {
            self.rows.land(Box::new(o.take("rows")?));
        }
        if self.kept.stands_on() == Some(Arc::as_ptr(&s.kept) as usize) {
            self.kept.land(Box::new(o.take("kept")?));
        }
        if self.refs.stands_on() == Some(Arc::as_ptr(&s.refs) as usize) {
            self.refs.land(Box::new(o.take("refs")?));
        }
        let names: HashMap<usize, &str> = s.ids.iter().map(|(n, m)| (Arc::as_ptr(m) as usize, &**n)).chain(s.indexes.iter().map(|(n, m)| (Arc::as_ptr(m) as usize, &**n))).collect();
        for ids in self.ids.values_mut() {
            if let Some(n) = ids.stands_on().and_then(|p| names.get(&p)) {
                ids.land(Box::new(o.take(n)?));
            }
        }
        let kept_back = undo.flat_map(|u| match u {
            Undo::Dropped { indexes, .. } => indexes.iter_mut().collect::<Vec<_>>(),
            Undo::IndexDropped { index, .. } => vec![&mut **index],
            _ => Vec::new(),
        });
        for ix in self.indexes.values_mut().flatten().chain(kept_back) {
            if let Some(n) = ix.map.stands_on().and_then(|p| names.get(&p)) {
                ix.map.land(Box::new(o.take(n)?));
            }
        }
        Ok(())
    }

    /// Put each map on its run from a page file just opened.
    fn rebase_all(&mut self, o: &mut Opened) -> std::io::Result<()> {
        self.rows.rebase(Box::new(o.take("rows")?));
        self.kept.rebase(Box::new(o.take("kept")?));
        self.refs.rebase(Box::new(o.take("refs")?));
        let mut tags: Vec<u32> = self.ids.keys().copied().collect();
        tags.sort();
        for tag in tags {
            let run = o.take(&format!("ids/{tag}"))?;
            self.ids.get_mut(&tag).expect("a table").rebase(Box::new(run));
            for (i, ix) in self.indexes.get_mut(&tag).into_iter().flatten().enumerate() {
                ix.map.rebase(Box::new(o.take(&format!("ix/{tag}/{i}"))?));
            }
        }
        let left = o.left();
        if !left.is_empty() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("the page file has runs the catalog doesn't name: {}", left.join(", "))));
        }
        let held: u64 = self.ids.values().map(|m| m.len()).sum();
        if held != self.rows.len() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("the page file holds {} rows and {held} ids", self.rows.len())));
        }
        Ok(())
    }

    /// Entries changed in memory since the last checkpoint.
    fn changed(&self) -> u64 {
        let mut n = self.rows.changed() + self.kept.changed() + self.refs.changed();
        n += self.ids.values().map(|m| m.changed()).sum::<usize>();
        n += self.indexes.values().flatten().map(|i| i.map.changed()).sum::<usize>();
        n as u64
    }

    /// Entries in every map.
    fn entries(&self) -> u64 {
        self.rows.len() + self.kept.len() + self.refs.len() + self.ids.values().map(|m| m.len()).sum::<u64>() + self.indexes.values().flatten().map(|i| i.map.len()).sum::<u64>()
    }

    /// What a page file keeps beside its runs: the log mark it stands for,
    /// the tables, their indexes and top lists, and the questions asked.
    fn catalog(&self, mark: &Mark) -> Vec<u8> {
        let mut w = Writer(Vec::new());
        // 2: tables with their link names; 3: and time defaults; 4: and names as declared; 5: and
        // foreign keys on ordinary columns; 6: to any unique column.
        w.u32(7);
        w.u64(mark.entries);
        w.u64(mark.len);
        w.0.extend(mark.head);
        w.u32(mark.hint.len() as u32);
        w.0.extend(&mark.hint);
        w.u32(self.next_tag);
        w.u32(self.tables.len() as u32);
        for t in self.tables.values() {
            w.table(t);
            w.u64(self.next_id[&t.tag]);
            let ixs = &self.indexes[&t.tag];
            w.u32(ixs.len() as u32);
            for ix in ixs {
                w.str(&ix.name);
                w.u32(ix.cols.len() as u32);
                for c in &ix.cols {
                    w.str(c);
                }
                w.u8(ix.unique as u8);
                w.u8(ix.implicit as u8);
            }
        }
        w.u32(self.tops.len() as u32);
        for tp in &self.tops {
            w.str(&tp.name);
            w.str(&tp.on);
            w.str(&tp.child);
            w.opt_str(&tp.col);
            w.opt_str(&tp.within);
        }
        let mut qs: Vec<Op> = self.questions.iter().cloned().map(Op::Asked).collect();
        qs.extend(self.procs.values().map(|p| Op::Routine { name: p.name.clone(), text: Some(p.text.clone()) }));
        let q = encode_ops(&qs);
        w.u32(q.len() as u32);
        w.0.extend(q);
        w.0
    }

    /// The state a page file holds, and the log mark it stands for.
    fn load(o: &mut Opened) -> Result<(State, Mark), String> {
        let blob = std::mem::take(&mut o.tail);
        let mut r = Reader::new(&blob);
        let short = || "the page file's catalog can't be read".to_string();
        let table_ver = match r.u32().ok_or_else(short)? {
            1 => 2,
            2 => 3,
            3 => 4,
            4 => 5,
            5 => 6,
            6 => 7,
            7 => 8,
            _ => return Err("the page file's catalog is of a version this build doesn't read".into()),
        };
        let entries = r.u64().ok_or_else(short)?;
        let len = r.u64().ok_or_else(short)?;
        let mut head = [0u8; 32];
        for b in &mut head {
            *b = r.u8().ok_or_else(short)?;
        }
        let hl = r.u32().ok_or_else(short)? as usize;
        let hint: Vec<u8> = (0..hl).map(|_| r.u8()).collect::<Option<_>>().ok_or_else(short)?;
        let mark = Mark { entries, len, head, hint };
        let mut st = State { next_tag: r.u32().ok_or_else(short)?, ..Default::default() };
        let nt = r.u32().ok_or_else(short)?;
        let mut defs = Vec::new();
        for _ in 0..nt {
            let t = r.table(table_ver).ok_or_else(short)?;
            let next_id = r.u64().ok_or_else(short)?;
            let ni = r.u32().ok_or_else(short)?;
            let mut ixs = Vec::new();
            for _ in 0..ni {
                let name = r.str().ok_or_else(short)?;
                let nc = r.u32().ok_or_else(short)?;
                let cols: Vec<String> = (0..nc).map(|_| r.str()).collect::<Option<_>>().ok_or_else(short)?;
                let unique = r.u8().ok_or_else(short)? == 1;
                let implicit = r.u8().ok_or_else(short)? == 1;
                ixs.push((name, cols, unique, implicit));
            }
            if st.by_tag.insert(t.tag, t.name.clone()).is_some() || st.tables.contains_key(&t.name) || t.tag >= st.next_tag {
                return Err(format!("table {} is in the page file twice or out of place", t.name));
            }
            st.next_id.insert(t.tag, next_id);
            st.ids.insert(t.tag, Layered::new().into());
            defs.push((t.clone(), ixs));
            st.tables.insert(t.name.clone(), Arc::new(t));
        }
        for (t, ixs) in defs {
            let c = query::compile(&st, &t).map_err(|e| format!("table {}: {e}", t.name))?;
            st.compiled.insert(t.tag, c);
            let vis_kept = st.tables.meta(&t);
            let vis = &vis_kept.vis;
            let mut list = Vec::new();
            for (name, cols, unique, implicit) in ixs {
                let srcs = cols.iter().map(|c| vis.iter().find(|v| &v.name == c).map(|v| v.src)).collect::<Option<Vec<_>>>().ok_or_else(|| format!("index {name} names a column {} doesn't have", t.name))?;
                list.push(Index { name, cols, srcs, unique, implicit, map: Layered::new().into(), upto: 0 });
            }
            st.indexes.insert(t.tag, list);
        }
        let ntops = r.u32().ok_or_else(short)?;
        let mut tops = Vec::new();
        for _ in 0..ntops {
            tops.push((r.str().ok_or_else(short)?, r.str().ok_or_else(short)?, r.str().ok_or_else(short)?, r.opt_str().ok_or_else(short)?, r.opt_str().ok_or_else(short)?));
        }
        let ql = r.u32().ok_or_else(short)? as usize;
        let qb: Vec<u8> = (0..ql).map(|_| r.u8()).collect::<Option<_>>().ok_or_else(short)?;
        if !r.done() {
            return Err(short());
        }
        for op in decode_ops(&qb).ok_or_else(short)? {
            match op {
                Op::Asked(q) => st.questions.push(q),
                op @ Op::Routine { .. } => {
                    st.apply(&op)?;
                }
                _ => return Err(short()),
            }
        }
        st.rebase_all(o).map_err(|e| e.to_string())?;
        for (name, on, child, col, within) in tops {
            let tp = st.build_top(&name, &on, &child, col.as_deref(), within.as_deref())?;
            st.tops.push(tp);
        }
        Ok((st, mark))
    }

    pub fn table_of_tag(&self, tag: u32) -> Option<&Arc<Table>> {
        self.tables.get(self.by_tag.get(&tag)?)
    }

    /// Every row of one table, and whether they come in id order. Rows on
    /// pages are stored by owner and ids don't follow owners, so looking up
    /// each id's row reads a block for nearly every row. When rows are on
    /// pages and the table is at least a sixteenth of what is stored under
    /// its top table, they are read in key order instead, each block once,
    /// and come in key order. Otherwise they come by id.
    pub(crate) fn table_rows(&self, tag: u32) -> (bool, Box<dyn Iterator<Item = (Cow<'_, Key>, Cow<'_, Row>)> + '_>) {
        self.table_rows_with(tag, None)
    }

    /// `table_rows`, where a row copied out of the page file is made by `f`:
    /// it keeps the values the reader will look at.
    #[allow(clippy::type_complexity)]
    pub(crate) fn table_rows_with<'a>(&'a self, tag: u32, f: Option<&'a dyn Fn(&Row) -> Row>) -> (bool, Box<dyn Iterator<Item = (Cow<'a, Key>, Cow<'a, Row>)> + 'a>) {
        let by_id = || -> Box<dyn Iterator<Item = (Cow<'a, Key>, Cow<'a, Row>)> + 'a> {
            Box::new(self.ids[&tag].values().map(move |k| {
                let row = match f {
                    Some(f) => self.rows.get_with(&k, f),
                    None => self.rows.get(&k),
                };
                (k, row.expect("every id has its row"))
            }))
        };
        let Some((lo, hi, depth)) = self.table_span(tag) else { return (true, by_id()) };
        let rows = match f {
            Some(f) => self.rows.range_with((lo, hi), f),
            None => self.rows.range((lo, hi)),
        };
        (false, Box::new(rows.filter(move |(k, _)| k.len() == depth && k[depth - 1].0 == tag)))
    }

    /// Where a table's rows lie when reading them in key order is the way to
    /// read them all: the range of keys under its top table, and the length
    /// of its own keys. None: read them one by one, by id.
    pub(crate) fn table_span(&self, tag: u32) -> Option<(Bound<Key>, Bound<Key>, usize)> {
        if !self.rows.has_base() {
            return None;
        }
        let top = |t: &Table| chain(&self.tables, t).first().map_or(t.tag, |n| self.tables[n].tag);
        let t = self.table_of_tag(tag)?;
        let (root, depth) = (top(t), chain(&self.tables, t).len() + 1);
        let under: u64 = self.tables.values().filter(|x| top(x) == root).map(|x| self.ids.get(&x.tag).map_or(0, |m| m.len())).sum();
        if under > self.ids[&tag].len().saturating_mul(16) {
            return None;
        }
        let lo = Bound::Included(Key::from([(root, 0u64)]));
        let hi = match root.checked_add(1) {
            Some(r) => Bound::Excluded(Key::from([(r, 0u64)])),
            None => Bound::Unbounded,
        };
        Some((lo, hi, depth))
    }

    /// Whether a table is in no other: its rows' keys are their ids.
    pub(crate) fn in_no_other(&self, tag: u32) -> bool {
        self.table_of_tag(tag).is_some_and(|t| t.parent.is_none())
    }

    /// Whether a table's rows lie one after another in id order: it's in no
    /// other table, and no table is in it.
    pub(crate) fn lies_alone(&self, tag: u32) -> bool {
        self.table_of_tag(tag).is_some_and(|t| t.parent.is_none() && self.tables.values().all(|x| x.parent.as_ref() != Some(&t.name)))
    }

    /// What each stale index of a table holds for a row, before the row is
    /// stored anew or removed. Empty when no index is stale.
    fn stale_entries(&self, tag: u32, key: &Key) -> Vec<Option<Entry>> {
        if !self.rows.ruled_table(tag) {
            return Vec::new();
        }
        self.indexes[&tag].iter().map(|ix| self.stale(tag, ix).then(|| self.rows.as_of(key, ix.upto).map(|r| ix.entry(key, &r))).flatten()).collect()
    }

    /// Take a row out of its table's indexes. `held` is from `stale_entries`.
    fn unindex(&mut self, tag: u32, key: &Key, row: &Row, held: Vec<Option<Entry>>) {
        self.tally(tag, key, row, false);
        let id = key.last().unwrap().1;
        let mut held = held.into_iter();
        for ix in self.indexes.get_mut(&tag).into_iter().flatten() {
            let e = held.next().flatten().unwrap_or_else(|| ix.entry(key, row));
            ix.map.remove_held((e, id));
        }
    }

    /// Whether a row would break a unique index, as a message.
    fn unique_clash(&self, tag: u32, key: &Key, row: &Row) -> Option<String> {
        let id = key.last().unwrap().1;
        for ix in self.indexes.get(&tag).into_iter().flatten().filter(|i| i.unique) {
            let e = ix.entry(key, row);
            if e.iter().any(|v| v.0.is_null()) {
                continue; // like MySQL, NULLs never clash
            }
            self.note(|s| {
                s.unique.insert((tag, ix.name.clone(), e.clone()));
            });
            if let Some(other) = ix.same(&e).find(|x| *x != id) {
                let shown: Vec<String> = e.iter().map(|v| v.0.to_string()).collect();
                let table = self.by_tag.get(&tag).cloned().unwrap_or_default();
                let shown_name = self.tables.get(&table).map_or(ix.name.as_str(), |t| shown_index(t, &ix.name));
                return Some(format!("{DUPLICATE}'{}' for key '{table}.{}' (row {other} has it; the index is unique)", shown.join("-"), shown_name));
            }
        }
        None
    }

    /// The row a new row would clash with in a unique index, if any.
    fn unique_owner(&self, tag: u32, key: &Key, row: &Row) -> Option<u64> {
        for ix in self.indexes.get(&tag).into_iter().flatten().filter(|i| i.unique) {
            let e = ix.entry(key, row);
            if e.iter().any(|v| v.0.is_null()) {
                continue;
            }
            self.note(|s| {
                s.unique.insert((tag, ix.name.clone(), e.clone()));
            });
            if let Some(other) = ix.same(&e).next() {
                return Some(other);
            }
        }
        None
    }

    fn reindex(&mut self, tag: u32, key: &Key, row: &Row) {
        self.tally(tag, key, row, true);
        let id = key.last().unwrap().1;
        for ix in self.indexes.get_mut(&tag).into_iter().flatten() {
            let e = ix.entry(key, row);
            ix.map.insert_new((e, id), ());
        }
    }

    /// Count a row in (or out of) the kept totals of every place it sits
    /// under, and move the top lists those totals rank.
    fn tally(&mut self, tag: u32, key: &Key, row: &Row, add: bool) {
        if add {
            self.tally_change(tag, key, None, Some(row));
        } else {
            self.tally_change(tag, key, Some(row), None);
        }
    }

    /// `tally` for one row that was `old` and is now `new`, at the same key:
    /// each place is looked up once.
    fn tally_change(&mut self, tag: u32, key: &Key, old: Option<&Row>, new: Option<&Row>) {
        let Some(t) = self.table_of_tag(tag).cloned() else { return };
        if key.len() >= 2 && self.compiled.get(&tag).is_some_and(|c| !c.sums.is_empty()) {
            self.touched.push((tag, Key::from(&key[..key.len() - 1])));
        }
        // The places above the row, from the whole table down.
        let mut k = (tag, Key::new());
        if let Some(c) = self.recording {
            not_yet(self.deltas.entry(c).or_default(), tag, key, old, new);
            not_yet(&mut self.pending, tag, key, old, new);
        }
        for n in 0..key.len() {
            k.1.extend_from_slice(&key[n.saturating_sub(1)..n]);
            self.at_place(&t, &k, |e| tally_row(&t, e, old, new));
        }
    }

    /// Change the kept totals of one place (`k`: the table, and the key of
    /// the place) with `f`, which says whether they are to go, and move the
    /// place in the top lists they rank.
    fn at_place(&mut self, t: &Table, k: &(u32, Key), f: impl FnOnce(&mut Tally) -> bool) {
        let (tag, n) = (k.0, k.1.len());
        let tops: Vec<usize> = (0..self.tops.len()).filter(|i| self.tops[*i].child_tag == tag && self.tops[*i].depth + 1 == n && !self.tops[*i].broken).collect();
        let before: Vec<_> = tops.iter().map(|i| measure(&self.tops[*i], self.kept.get(k).as_deref())).collect();
        if self.kept.update(k, || Tally::none(t), f) {
            self.kept.remove(k);
        }
        for (i, old) in tops.into_iter().zip(before) {
            let new = measure(&self.tops[i], self.kept.get(k).as_deref());
            let tp = &mut self.tops[i];
            let group = tp.within_depth.map_or(0, |w| k.1[w].1);
            match (old, new) {
                (Ok(old), Ok(new)) if old == new => {}
                (Ok(old), Ok(new)) => {
                    if let Some(m) = old {
                        tp.set.remove(&(group, std::cmp::Reverse(m), k.1.clone()));
                    }
                    if let Some(m) = new {
                        tp.set.insert((group, std::cmp::Reverse(m), k.1.clone()));
                    }
                }
                _ => {
                    tp.broken = true;
                    tp.set.clear();
                }
            }
        }
    }

    // ---- Bulk rules ----

    /// Whether a bulk rule has changed values this index holds since it was last right.
    fn stale(&self, tag: u32, ix: &Index) -> bool {
        ix.srcs.iter().any(|s| matches!(*s, Src::Link(p) | Src::Col(p) if self.rows.last_touch(tag, p) > ix.upto))
    }

    /// An index about to be read: refused if it is stale, for whoever runs
    /// the statement to bring it up to date first.
    pub(crate) fn fresh_index(&self, tag: u32, ix: &Index) -> R<()> {
        if self.rows.ruled_table(tag) && self.stale(tag, ix) {
            return Err(Error::Stale(tag));
        }
        Ok(())
    }

    /// Show `f` every row of a table under one place, or all of them for the
    /// empty key, as it was once rule `seq` was made and as it is.
    fn each_row(&self, t: &Table, scope: &Key, seq: u64, f: &mut dyn FnMut(&Key, &Row, &Row) -> bool) {
        let depth = self.tables.meta(t).chain.len() + 1;
        let mut mine = |k: &Key, was: &Row, now: &Row| k.len() != depth || k[depth - 1].0 != t.tag || f(k, was, now);
        if scope.is_empty() {
            match self.table_span(t.tag) {
                Some((lo, hi, _)) => {
                    self.rows.for_each_since((lo, hi), seq, &mut mine);
                }
                None => {
                    for k in self.ids[&t.tag].values() {
                        if !self.rows.for_each_since((Bound::Included(k.clone().into_owned()), Bound::Included(k.into_owned())), seq, &mut mine) {
                            break;
                        }
                    }
                }
            }
            return;
        }
        // Everything under a row is stored right after it.
        self.rows.for_each_since((Bound::Included(scope.clone()), Bound::Unbounded), seq, &mut |k, was, now| k.starts_with(scope) && mine(k, was, now));
    }

    /// Places with none of them under another.
    fn topmost(mut places: Vec<Key>) -> Vec<Key> {
        places.sort();
        places.dedup();
        let mut out: Vec<Key> = Vec::new();
        for p in places {
            if !out.last().is_some_and(|l| p.starts_with(l)) {
                out.push(p);
            }
        }
        out
    }

    /// Bring a table's indexes up to date with every bulk rule.
    pub(crate) fn settle_indexes(&mut self, tag: u32) {
        if !self.rows.ruled_table(tag) {
            return;
        }
        let t = self.table_of_tag(tag).expect("a table with rules").clone();
        for i in 0..self.indexes[&tag].len() {
            let ix = &self.indexes[&tag][i];
            let places = if self.stale(tag, ix) { State::topmost(self.rows.since(tag, ix.upto).iter().map(|(_, k, _)| k.clone()).collect()) } else { Vec::new() };
            let under: u64 = places.iter().map(|k| self.kept.get(&(tag, k.clone())).map_or(0, |ty| ty.rows)).sum();
            if under * 4 > self.ids[&tag].len() {
                // Much of it moves: made anew in one go, which is many times quicker.
                let mut all = Vec::with_capacity(self.ids[&tag].len() as usize);
                self.each_row(&t, &Key::new(), u64::MAX, &mut |k, _, now| {
                    all.push(((ix.entry(k, now), k.last().unwrap().1), ()));
                    true
                });
                all.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                self.indexes.get_mut(&tag).unwrap()[i].map = Layered::from_sorted(all).into();
            } else if !places.is_empty() {
                let mut moved = Vec::new();
                for scope in places {
                    self.each_row(&t, &scope, ix.upto, &mut |k, was, now| {
                        if !ix.same_entry(was, now) {
                            moved.push((ix.entry(k, was), ix.entry(k, now), k.last().unwrap().1));
                        }
                        true
                    });
                }
                let map = &mut self.indexes.get_mut(&tag).unwrap()[i].map;
                for (was, now, id) in moved {
                    map.remove_held((was, id));
                    map.insert_new((now, id), ());
                }
            }
            self.indexes.get_mut(&tag).unwrap()[i].upto = self.rows.seq();
        }
    }

    /// Whether a transaction still open has made a rule over the table.
    fn has_open_rule(&self, tag: u32) -> bool {
        self.open_rules.iter().any(|(_, t, _)| *t == tag)
    }

    /// For a row about to be changed: `Undo::Row`'s `base`.
    fn base_of(&self, key: &Key) -> Option<Box<(Row, u64)>> {
        if self.open_rules.is_empty() {
            return None;
        }
        // Another transaction's rules too: a statement that has to wait for
        // it is found out only after it has changed rows, and is taken back.
        let tag = key.last()?.0;
        let open: Vec<u64> = self.open_rules.iter().filter(|(_, t, _)| *t == tag).map(|(.., s)| *s).collect();
        self.rows.before(key, &open).map(Box::new)
    }

    /// Whether the change of a bulk rule to every row of a table under
    /// `scope` meets what was read. Of a row read by its id, with `seq`, only
    /// if that rule changed it.
    fn range_read(&self, tag: u32, scope: &Key, seq: Option<u64>, r: &Set) -> bool {
        if r.all || r.tables.contains(&tag) {
            return true;
        }
        let Some(t) = self.table_of_tag(tag) else { return false };
        let above: Vec<u32> = self.tables.meta(t).chain.iter().map(|n| self.tables[n].tag).collect();
        // Rows under an owner: it is on the way to the place, or under it.
        let owner = |o: &(u32, u64)| above.contains(&o.0) && (scope.contains(o) || self.ids[&o.0].get(&o.1).is_some_and(|k| k.starts_with(scope)));
        r.under.iter().any(owner)
            || r.kept.iter().any(|(t, o)| *t == tag && owner(o))
            || r.rows.iter().chain(r.there.iter()).filter(|(t, _)| *t == tag).any(|(_, id)| {
                self.ids[&tag].get(id).is_some_and(|k| k.starts_with(scope) && seq.is_none_or(|s| self.rows.as_of(&k, s - 1) != self.rows.as_of(&k, s)))
            })
    }

    /// Whether it meets rows that were written.
    fn range_written(tag: u32, scope: &Key, w: &Set) -> bool {
        w.all
            || match scope.last() {
                None => w.tables.contains(&tag),
                Some(o) => w.kept.contains(&(tag, *o)),
            }
            || w.ranges.iter().any(|(t, s, _)| *t == tag && (s.starts_with(scope) || scope.starts_with(s)))
    }

    /// Write a table's bulk rules into its rows and indexes, and forget them.
    fn settle(&mut self, tag: u32) {
        if self.rows.ruled_table(tag) {
            assert!(!self.has_open_rule(tag), "a rule not yet committed is not for the rows");
            self.settle_indexes(tag);
            for scope in State::topmost(self.rows.places(tag)) {
                self.settle_rows(tag, &scope);
            }
            self.rows.forget(tag);
        }
    }

    /// Write the rules over one place into the rows under it, with any other
    /// rules those rows are due, and forget them.
    fn settle_at(&mut self, tag: u32, scope: &Key) {
        assert!(!self.has_open_rule(tag), "a rule not yet committed is not for the rows");
        self.settle_indexes(tag);
        self.settle_rows(tag, scope);
        self.rows.forget_at(tag, scope);
    }

    fn settle_rows(&mut self, tag: u32, scope: &Key) {
        let t = self.table_of_tag(tag).expect("a table with rules").clone();
        let mut now = Vec::new();
        self.each_row(&t, scope, 0, &mut |k, was, row| {
            now.push((k.clone(), (was != row).then(|| row.clone())));
            true
        });
        for (k, row) in now {
            self.rows.store_settled(k, row);
        }
    }

    /// Where rows with rules lie, as `Rows::save` takes it.
    fn ruled_ranges(&self) -> Vec<(Key, Key)> {
        let mut places = Vec::new();
        for tag in self.rows.ruled_tables() {
            let t = self.table_of_tag(tag).expect("a table with rules");
            let root = chain(&self.tables, t).first().map_or(tag, |n| self.tables[n].tag);
            // The whole table: all that is under its top table.
            places.extend(self.rows.places(tag).into_iter().map(|p| if p.is_empty() { Key::from([(root, 0)]) } else { p }));
        }
        let mut out: Vec<(Key, Key)> = Vec::new();
        places.sort();
        for p in places {
            let mut end = p.clone();
            let last = end.last_mut().expect("not empty");
            // (tag, 0) is no row's: ids start at 1. It stands for every row of its table.
            *last = if last.1 == 0 { (last.0 + 1, 0) } else { last.1.checked_add(1).map_or((last.0 + 1, 0), |id| (last.0, id)) };
            if out.last().is_none_or(|(_, e)| *e <= p) {
                out.push((p, end));
            }
        }
        out
    }

    /// Widen a table's bounds to a row stored in it, if they are kept.
    fn widen(&mut self, tag: u32, row: &Row) {
        widen(&mut self.bounds, tag, row);
    }

    /// Whether every value at a place stays in its column's range with `by`
    /// added. Unknown bounds, or ones that say no, are first worked out from
    /// the rows.
    fn all_can_take(&mut self, t: &Table, p: usize, by: i128) -> R<bool> {
        let ty = &t.columns[p - t.also.len()].ty;
        for again in [false, true] {
            if again || !self.bounds.contains_key(&t.tag) {
                let mut seen = vec![None; t.also.len() + t.columns.len()];
                let mut late = Ok(());
                self.each_row(t, &Key::new(), u64::MAX, &mut |_, _, row| {
                    late = self.tick();
                    for (b, v) in seen.iter_mut().zip(row) {
                        if let Some(n) = number(v) {
                            *b = Some(b.map_or((n, n), |(lo, hi): (i128, i128)| (lo.min(n), hi.max(n))));
                        }
                    }
                    late.is_ok()
                });
                late?;
                self.bounds.insert(t.tag, seen);
            }
            let Some((lo, hi)) = self.bounds[&t.tag][p] else { return Ok(true) };
            if [lo, hi].iter().all(|n| n.checked_add(by).is_some_and(|n| in_range(ty, n))) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// What a rule does to the kept totals, worked out from the totals
    /// alone: for one that adds, with no condition. None if that can't be.
    fn effect_known(&self, t: &Table, scope: &Key, rule: &Rule) -> Option<Effect> {
        if !rule.conds.is_empty() || !rule.stamps.is_empty() {
            return None;
        }
        let adds: Vec<(usize, i128)> = rule.sets.iter().map(|(p, c)| match c {
            Change::Add(d) if *d != 0 => Some((*p, *d)),
            _ => None,
        }).collect::<Option<_>>()?;
        let mut e = Effect { by_totals: true, ..Default::default() };
        let top = (t.tag, scope.clone());
        for (k, ty) in self.kept.range(top.clone()..) {
            if k.0 != t.tag || !k.1.starts_with(scope) {
                break;
            }
            let by = adds.iter().map(|(p, d)| {
                let (n, sum) = ty.cols[*p];
                sum.and_then(|_| d.checked_mul(n as i128)).map(|s| (*p, 0, s))
            }).collect::<Option<Vec<_>>>()?;
            if k.1 == *scope {
                // With several columns, a row changes if any of them isn't NULL: known only if none is.
                if adds.len() > 1 && adds.iter().any(|(p, _)| ty.cols[*p].0 != ty.rows) {
                    return None;
                }
                (e.matched, e.changed) = (ty.rows, ty.cols[adds[0].0].0);
                for n in 0..scope.len() {
                    e.places.push((Key::from(&scope[..n]), by.clone()));
                }
            }
            e.places.push((k.into_owned().1, by));
        }
        Some(e)
    }

    /// The same, by looking at each row under the place. None if a row can't
    /// take the change. While no more than `few` rows pass the conditions,
    /// they are given with their new values, for changing one by one.
    fn effect_by_rows(&self, t: &Table, scope: &Key, rule: &Rule, few: usize) -> R<Option<Effect>> {
        type Sums = Vec<(usize, i64, i128)>;
        let mut e = Effect { few: Some(Vec::new()), ..Default::default() };
        let blank: Sums = rule.sets.iter().map(|(p, _)| *p).chain(rule.stamps.iter().map(|(p, _)| *p)).map(|p| (p, 0, 0)).collect();
        let mut at: HashMap<Key, Sums> = HashMap::new();
        let mut given = vec![None; rule.sets.len()];
        let mut taken = given.clone();
        // The owner the walk is at, and its sums so far.
        let mut here: (Key, Sums) = (Key::new(), blank.clone());
        let mut failed: Result<(), Option<Error>> = Ok(());
        let shift = |s: &mut (usize, i64, i128), was: &Value, now: &Value| {
            s.1 += was.is_null() as i64 - now.is_null() as i64;
            s.2 += number(now).unwrap_or(0) - number(was).unwrap_or(0);
        };
        let gather = |at: &mut HashMap<Key, Sums>, here: &(Key, Sums)| {
            for n in 0..=here.0.len() {
                match at.get_mut(&here.0[..n]) {
                    Some(l) => l.iter_mut().zip(&here.1).for_each(|(a, b)| {
                        a.1 += b.1;
                        a.2 += b.2;
                    }),
                    None => {
                        at.insert(Key::from(&here.0[..n]), here.1.clone());
                    }
                }
            }
        };
        self.each_row(t, scope, u64::MAX, &mut |k, _, row| {
            if let Err(x) = self.tick() {
                failed = Err(Some(x));
                return false;
            }
            if !rule.passes(row) {
                return true;
            }
            e.matched += 1;
            let owner = &k[..k.len() - 1];
            if *here.0 != *owner {
                if here.1 != blank {
                    gather(&mut at, &here);
                }
                here.0.clear();
                here.0.extend_from_slice(owner);
                here.1.clone_from(&blank);
            }
            let mut any = false;
            let mut vals = (e.matched <= few as u64).then(Vec::new);
            for (i, (p, c)) in rule.sets.iter().enumerate() {
                let new = match c.of(&row[*p]) {
                    Ok(Some(v)) if *p < t.also.len() || matches!(c, Change::Set(_)) || number(&v).is_some_and(|n| in_range(&t.columns[*p - t.also.len()].ty, n)) => Some(v),
                    Ok(None) => None,
                    _ => {
                        failed = Err(None);
                        return false;
                    }
                };
                if let Some(v) = &new {
                    any = true;
                    for (g, v) in [(&mut given[i], v), (&mut taken[i], &row[*p])] {
                        if let Some(n) = number(v) {
                            *g = Some(g.map_or((n, n), |(lo, hi): (i128, i128)| (lo.min(n), hi.max(n))));
                        }
                    }
                    shift(&mut here.1[i], &row[*p], v);
                    e.bytes += value_bytes(v) - value_bytes(&row[*p]);
                }
                if let Some(l) = &mut vals {
                    l.push(new.unwrap_or_else(|| row[*p].clone()));
                }
            }
            if any {
                e.changed += 1;
                for (i, (p, v)) in rule.stamps.iter().enumerate() {
                    shift(&mut here.1[rule.sets.len() + i], &row[*p], v);
                    e.bytes += value_bytes(v) - value_bytes(&row[*p]);
                }
            }
            match (vals, &mut e.few) {
                (Some(v), Some(l)) => l.push((k[k.len() - 1].1, v)),
                _ => e.few = None,
            }
            true
        });
        match failed {
            Err(Some(x)) => return Err(x),
            Err(None) => return Ok(None),
            Ok(()) => {}
        }
        if here.1 != blank {
            gather(&mut at, &here);
        }
        e.places = at.into_iter().collect();
        let by_place = |l: Vec<Option<(i128, i128)>>| rule.sets.iter().zip(l).filter_map(|((p, _), g)| g.map(|(lo, hi)| (*p, lo, hi))).collect();
        (e.given, e.taken) = (by_place(given), by_place(taken));
        Ok(Some(e))
    }

    /// Make a bulk rule, and change the kept totals and top lists as `e` says.
    fn bulk(&mut self, tag: u32, scope: &Key, rule: Rule, e: Effect) -> Undo {
        let t = self.table_of_tag(tag).expect("a table").clone();
        let was = match self.bounds.get(&tag).filter(|_| e.by_totals) {
            Some(b) => rule.sets.iter().filter_map(|(p, _)| b[*p].map(|(lo, hi)| (*p, lo, hi))).collect(),
            None => e.taken,
        };
        if let Some(b) = self.bounds.get_mut(&tag) {
            let mut widen = |p: usize, lo: i128, hi: i128| b[p] = Some(b[p].map_or((lo, hi), |(l, h)| (l.min(lo), h.max(hi))));
            for (p, lo, hi) in &e.given {
                widen(*p, *lo, *hi);
            }
            if e.by_totals {
                // Which values were changed isn't known: any may have been.
                for (p, c) in &rule.sets {
                    if let (Change::Add(d), Some((lo, hi))) = (c, self.bounds[&tag][*p]) {
                        self.bounds.get_mut(&tag).expect("just seen")[*p] = Some((lo.min(lo.saturating_add(*d)), hi.max(hi.saturating_add(*d))));
                    }
                }
            }
        }
        self.tally_places(&t, &e.places, 1);
        if let Some(b) = self.bytes.as_mut() {
            *b.alone() += e.bytes;
        }
        let seq = self.rows.rule(tag, scope, rule);
        if let Some(c) = self.recording {
            self.open_rules.push((c, tag, seq));
        }
        Undo::Bulk { tag, scope: scope.clone(), seq, bytes: e.bytes, places: e.places, was }
    }

    /// Store a row as `Rows::before` gave it, and have each index hold for it
    /// what an index holds that has seen the rules it has.
    fn put_back(&mut self, t: &Table, key: &Key, (row, has): (Row, u64)) {
        let id = key.last().unwrap().1;
        let now = self.rows.get(key).expect("a row just stored").into_owned();
        self.rows.put_back(key, row, has);
        for i in 0..self.indexes[&t.tag].len() {
            let ix = &self.indexes[&t.tag][i];
            let (was, holds) = (ix.entry(key, &now), ix.entry(key, &self.rows.as_of(key, ix.upto).expect("a row")));
            if was != holds {
                let map = &mut self.indexes.get_mut(&t.tag).unwrap()[i].map;
                map.remove_held((was, id));
                map.insert_new((holds, id), ());
            }
        }
    }

    /// Add what a rule does to the kept totals, or take it away (`sign` -1),
    /// as `tally_change` does for a row.
    fn tally_places(&mut self, t: &Table, places: &Places, sign: i64) {
        let width = t.also.len() + t.columns.len();
        for (place, by) in places {
            let k = (t.tag, place.clone());
            if let Some(c) = self.recording {
                let mut d = Delta { rows: 0, cols: vec![(0, Some(0)); width] };
                for (p, n, sum) in by {
                    d.cols[*p] = (*n, Some(*sum));
                }
                self.deltas.entry(c).or_default().entry(k.clone()).or_default().plus(&d, sign);
                self.pending.entry(k.clone()).or_default().plus(&d, sign);
            }
            self.at_place(t, &k, |ty| {
                for (p, n, sum) in by {
                    let c = &mut ty.cols[*p];
                    c.0 = (c.0 as i64 + sign * n) as u64;
                    c.1 = c.1.and_then(|s| s.checked_add(sign as i128 * sum));
                }
                false
            });
        }
    }

    /// Whether every sum a rule changes stays within what can be kept, so
    /// that taking the rule back gives the totals there were.
    fn sums_fit(&self, tag: u32, places: &Places) -> bool {
        places.iter().all(|(place, by)| {
            self.kept.get(&(tag, place.clone())).is_none_or(|ty| by.iter().all(|(p, _, sum)| ty.cols[*p].1.is_none_or(|s| s.checked_add(*sum).is_some())))
        })
    }

    /// A top list built from the kept totals there are, or why it can't be.
    fn build_top(&self, name: &str, on: &str, child: &str, col: Option<&str>, within: Option<&str>) -> Result<Top, String> {
        let ct = self.tables.get(child).ok_or_else(|| format!("there's no table {child}"))?;
        let ot = self.tables.get(on).ok_or_else(|| format!("there's no table {on}"))?;
        let above_kept = self.tables.meta(ct);
        let above = &above_kept.chain;
        let depth = above.iter().position(|a| a == on).ok_or_else(|| format!("{child} isn't IN {on}, at any level: a top list ranks rows by what they own"))?;
        let within_depth = match within {
            None => None,
            Some(w) => Some(chain(&self.tables, ot).iter().position(|a| a == w).ok_or_else(|| format!("{on} isn't IN {w}, at any level"))?),
        };
        let pos = match col {
            None => None,
            Some(c) => {
                let at = ct.columns.iter().position(|x| x.name == c).ok_or_else(|| format!("{child} has no column {c}"))?;
                if !matches!(ct.columns[at].ty, Type::Int { .. } | Type::Decimal { .. }) {
                    return Err(format!("{child}.{c} is {}: a top list adds whole numbers or decimals", ct.columns[at].ty.sql_name()));
                }
                Some(ct.also.len() + at)
            }
        };
        let mut tp = Top { name: name.to_string(), on: on.to_string(), child: child.to_string(), col: col.map(str::to_string), within: within.map(str::to_string), child_tag: ct.tag, depth, within_depth, pos, broken: false, set: BTreeSet::new() };
        let on_tag = ot.tag;
        for (tk, ty) in self.kept.range((ct.tag, Key::new())..(ct.tag + 1, Key::new())) {
            let k = &tk.1;
            if k.len() != depth + 1 || k[depth].0 != on_tag {
                continue;
            }
            match measure(&tp, Some(&ty)) {
                Ok(Some(m)) => {
                    let group = within_depth.map_or(0, |w| k[w].1);
                    tp.set.insert((group, std::cmp::Reverse(m), k.clone()));
                }
                Ok(None) => {}
                Err(()) => {
                    tp.broken = true;
                    tp.set.clear();
                    break;
                }
            }
        }
        Ok(tp)
    }

    /// An index built from the rows there are, or why it can't be.
    fn build_index(&self, t: &Table, name: &str, cols: &[String], unique: bool, implicit: bool) -> Result<Index, String> {
        let vis_kept = self.tables.meta(t);
        let vis = &vis_kept.vis;
        let mut srcs = Vec::new();
        for c in cols {
            let v = vis.iter().find(|v| &v.name == c).ok_or_else(|| format!("{} has no column {c}", t.name))?;
            if v.src == Src::Id {
                return Err("id is indexed already".into());
            }
            if v.ty == Type::Json {
                return Err(format!("column {c} is JSON, which can't be indexed: index a column worked out from it, such as x VARCHAR(50) AS ({c}->>'$.name')"));
            }
            srcs.push(v.src);
        }
        let mut ix = Index { name: name.to_string(), cols: cols.to_vec(), srcs, unique, implicit, map: Layered::new().into(), upto: self.rows.seq() };
        // Sorted first and put in as one: put in one by one, each would be looked for.
        let one = |key: &Key, row: &Row| ((ix.entry(key, row), key.last().expect("a key").1), Some(()));
        // With no owner, and nothing owned by it, its rows lie together: no need to look each up by its id.
        let mut all: Vec<((Entry, u64), Option<()>)> = if t.parent.is_none() && !self.tables.values().any(|x| x.parent.as_deref() == Some(&t.name)) {
            self.rows.range(Key::from(&[(t.tag, 0)][..])..=Key::from(&[(t.tag, u64::MAX)][..])).map(|(k, r)| one(&k, &r)).collect()
        } else {
            self.table_rows(t.tag).1.map(|(k, r)| one(&k, &r)).collect()
        };
        all.sort_unstable();
        if !unique || all.windows(2).all(|w| w[0].0.0 != w[1].0.0 || w[0].0.0.iter().any(|v| v.0.is_null())) {
            ix.map = Layered::sorted(all).into();
            return Ok(ix);
        }
        // Some values are there twice: the first row that repeats any is the one told of.
        for (key, row) in self.table_rows(t.tag).1 {
            let e = ix.entry(&key, &row);
            if unique && ix.same(&e).next().is_some() && !e.iter().any(|v| v.0.is_null()) {
                let shown: Vec<String> = e.iter().map(|v| describe(&v.0)).collect();
                return Err(format!("index {name} can't be unique: {} is in more than one row", shown.join(", ")));
            }
            ix.map.insert((e, key.last().unwrap().1), ());
        }
        Ok(ix)
    }

    /// The rows a row names by their row numbers, with its ALSO links and
    /// foreign keys, where the table named is there. These are counted.
    fn links(&self, t: &Table, row: &Row) -> Vec<(u32, u64)> {
        let also = t.also.iter().enumerate();
        let keys = t.keys.iter().filter(|k| self.by_row(k)).filter_map(|k| Some((key_place(t, k)?, &k.to)));
        also.chain(keys)
            .filter_map(|(i, a)| match (row.get(i), self.tables.get(a)) {
                (Some(Value::Int(id)), Some(at)) => Some((at.tag, *id as u64)),
                _ => None,
            })
            .collect()
    }

    /// The counts of links to a table's rows, taken out.
    fn take_refs(&mut self, tag: u32) -> Vec<((u32, u64), u64)> {
        let v: Vec<((u32, u64), u64)> = self.refs.range((tag, 0)..=(tag, u64::MAX)).map(|(k, n)| (k.into_owned(), n.into_owned())).collect();
        for (k, _) in &v {
            self.refs.remove(k);
        }
        v
    }

    /// Whether a foreign key names rows by the number the engine gives them.
    /// Others name them by the value of a column with a unique index.
    fn by_row(&self, k: &ForeignKey) -> bool {
        self.tables.get(&k.to).is_some_and(|t| k.to_col == t.row_name())
    }

    /// The row of `to` with this value in a column: through an index that
    /// starts with it, or by reading the table.
    fn holding(&self, to: &Table, col: &str, v: &Value) -> Option<u64> {
        let i = to.columns.iter().position(|c| c.name == col)?;
        let want = OrdVal(fit(v, &to.columns[i].ty).ok().filter(|v| !v.is_null())?);
        let place = Src::Col(to.also.len() + i);
        let ix = self.indexes[&to.tag].iter().filter(|ix| ix.srcs[0] == place).min_by_key(|ix| (!ix.unique, ix.srcs.len()));
        let found = match ix {
            Some(ix) => ix.map.range((Entry::One(want.clone()), 0)..).next().filter(|(e, _)| e.0[0] == want).map(|(e, _)| e.1),
            None => self.table_rows(to.tag).1.find(|(k, r)| OrdVal(read_src(place, k, r)) == want).map(|(k, _)| k.last().unwrap().1),
        };
        self.note(|s| match (found, ix) {
            (Some(id), _) => {
                s.rows.insert((to.tag, id));
            }
            // It isn't there: whoever gives or takes that value meets this.
            (None, Some(ix)) if ix.unique && ix.srcs.len() == 1 => {
                s.unique.insert((to.tag, ix.name.clone(), Entry::One(want.clone())));
            }
            _ => {
                s.tables.insert(to.tag);
            }
        });
        found
    }

    /// The value of a row that a foreign key to its table names it by.
    fn value_named(&self, tag: u32, k: &ForeignKey, row: &Row) -> Value {
        self.table_of_tag(tag)
            .and_then(|t| t.columns.iter().position(|c| c.name == k.to_col).map(|i| row[t.also.len() + i].clone()))
            .unwrap_or(Value::Null)
    }

    /// Every row a row names, by number or by value.
    fn named(&self, t: &Table, row: &Row) -> Vec<(u32, u64)> {
        let mut out = self.links(t, row);
        for k in t.keys.iter().filter(|k| !self.by_row(k)) {
            if let (Some(p), Some(to)) = (key_place(t, k), self.tables.get(&k.to)) {
                if !row[p].is_null() {
                    out.extend(self.holding(to, &k.to_col, &row[p]).map(|id| (to.tag, id)));
                }
            }
        }
        out
    }

    /// Rows of `t` whose foreign key `k` holds a value, through an index
    /// that starts with the column if there is one.
    fn naming(&self, t: &Table, k: &ForeignKey, v: &Value) -> Vec<Key> {
        let Some(place) = key_place(t, k) else { return Vec::new() };
        let Some(want) = fit(v, &t.columns[place - t.also.len()].ty).ok().filter(|v| !v.is_null()).map(OrdVal) else { return Vec::new() };
        if let Some(ix) = self.indexes[&t.tag].iter().find(|ix| ix.srcs[0] == Src::Col(place)) {
            return ix
                .map
                .range((Entry::One(want.clone()), 0)..)
                .map(|(e, _)| e.into_owned())
                .take_while(|(e, _)| e[0] == want)
                .filter_map(|(_, r)| self.ids[&t.tag].get(&r).map(|k| k.into_owned()))
                .collect();
        }
        self.table_rows(t.tag).1.filter(|(_, r)| OrdVal(r[place].clone()) == want).map(|(k, _)| k.into_owned()).collect()
    }

    fn add_refs(&mut self, t: &Table, row: &Row, by: i64) {
        for l in self.links(t, row) {
            let n = self.refs.update(&l, || 0, |e| {
                *e = (*e as i64 + by) as u64;
                *e
            });
            if n == 0 {
                self.refs.remove(&l);
            }
        }
    }

    /// The table and every table below it, IN it at any depth.
    fn below(&self, name: &str) -> Vec<String> {
        self.tables.values().filter(|x| x.name == name || chain(&self.tables, x).iter().any(|a| a == name)).map(|x| x.name.clone()).collect()
    }

    /// After a table's owner or links change, while it and what is below it
    /// are empty: its ALSO indexes made again, and it and the tables below
    /// compiled again.
    fn relink(&mut self, name: &str) -> Result<(), String> {
        let t = self.tables[name].clone();
        let mut ixs = Vec::new();
        for i in 0..t.also.len() {
            let col = t.also_col(i);
            ixs.push(self.build_index(&t, &col, &[col.clone()], false, true)?);
        }
        self.indexes.insert(t.tag, ixs);
        for b in self.below(name) {
            let bt = self.tables[&b].clone();
            let c = query::compile(self, &bt).map_err(|e| format!("{b}: {e}"))?;
            self.compiled.insert(bt.tag, c);
        }
        Ok(())
    }

    /// Every name of a table changed to another: the table, owners, links,
    /// the `<name>_id` columns indexes name, and top lists.
    fn rename(&mut self, from: &str, to: &str) {
        let mut t = self.tables.remove(from).expect("checked");
        Arc::make_mut(&mut t).name = to.to_string();
        self.by_tag.insert(t.tag, to.to_string());
        self.tables.insert(to.to_string(), t);
        let (old_col, new_col) = (format!("{from}_id"), format!("{to}_id"));
        // Where a link's column takes its name from the table, what names the column follows.
        for t in self.tables.values_mut() {
            let owner = t.parent.as_deref() == Some(from) && t.owner_name.is_none();
            let link = t.also.iter().enumerate().any(|(i, a)| a == from && t.also_names.get(i).cloned().flatten().is_none());
            if owner || link {
                let t = Arc::make_mut(t);
                t.order.iter_mut().filter(|c| **c == old_col).for_each(|c| *c = new_col.clone());
                t.fks.iter_mut().filter(|(_, c)| *c == old_col).for_each(|(_, c)| *c = new_col.clone());
            }
        }
        // A column of a table's own with that name is left as it is.
        let own: BTreeSet<u32> = self.tables.values().filter(|t| t.columns.iter().any(|c| c.name == old_col)).map(|t| t.tag).collect();
        for t in self.tables.values_mut().map(Arc::make_mut) {
            if t.parent.as_deref() == Some(from) {
                t.parent = Some(to.to_string());
            }
            for a in t.also.iter_mut().filter(|a| a.as_str() == from) {
                *a = to.to_string();
            }
            for k in t.keys.iter_mut().filter(|k| k.to == from) {
                k.to = to.to_string();
            }
        }
        for (tag, list) in self.indexes.iter_mut() {
            if own.contains(tag) {
                continue;
            }
            for ix in list.iter_mut() {
                for c in ix.cols.iter_mut().filter(|c| **c == old_col) {
                    *c = new_col.clone();
                }
                if ix.implicit && ix.name == old_col {
                    ix.name = new_col.clone();
                }
            }
        }
        for tp in self.tops.iter_mut() {
            for n in [&mut tp.on, &mut tp.child] {
                if n == from {
                    *n = to.to_string();
                }
            }
            if tp.within.as_deref() == Some(from) {
                tp.within = Some(to.to_string());
            }
        }
    }

    /// What a kept plan was made for: moves whenever anything but rows
    /// changes. (Whether kept totals answer a query is settled when its plan
    /// runs, so turning them off or on needs no new plan.)
    pub(crate) fn defs(&self) -> (u64, u64) {
        (self.defs, self.tables.changes)
    }

    /// Store a row. `there`: it was just found at this key, and this is it changed.
    fn put_row(&mut self, key: &Key, row: &Row, there: bool) -> Result<Undo, String> {
        debug_assert!(!there || self.ids[&key.last().expect("a key").0].get(&key.last().expect("a key").1).is_some_and(|k| *k == *key));
        let (tag, id) = *key.last().ok_or("an empty key")?;
        let t = self.table_of_tag(tag).ok_or("a row of a table that doesn't exist")?.clone();
        if !there && (row.len() != t.also.len() + t.columns.len() || key.len() != self.tables.meta(&t).chain.len() + 1) {
            return Err(format!("a row of the wrong shape for {}", t.name));
        }
        self.note(|s| {
            s.rows.insert((tag, id));
        });
        let had_id = there || match self.ids[&tag].get(&id) {
            Some(k) if *k != *key => return Err(format!("id {id} of {} is already used", t.name)),
            k => k.is_some(),
        };
        if let Some(m) = self.unique_clash(tag, key, row) {
            return Err(m);
        }
        let held = self.stale_entries(tag, key);
        let base = self.base_of(key);
        let old = self.rows.put(key, row.clone());
        self.widen(tag, row);
        self.count(key, row, 1);
        if let Some(o) = &old {
            self.count(key, o, -1);
        }
        // A row changed in place touches only what changed: an entry
        // taken out and put back the same would still mark its block
        // as changed, and a checkpoint would write it again.
        match &old {
            Some(o) => {
                if self.links(&t, o) != self.links(&t, row) {
                    self.add_refs(&t, o, -1);
                    self.add_refs(&t, row, 1);
                }
                self.tally_change(tag, key, Some(o), Some(row));
                let mut held = held.into_iter();
                for ix in self.indexes.get_mut(&tag).into_iter().flatten() {
                    let held = held.next().flatten();
                    if held.is_some() || !ix.same_entry(o, row) {
                        let (was, now) = (held.unwrap_or_else(|| ix.entry(key, o)), ix.entry(key, row));
                        if was != now {
                            ix.map.remove_held((was, id));
                            ix.map.insert_new((now, id), ());
                        }
                    }
                }
            }
            None => {
                self.add_refs(&t, row, 1);
                self.reindex(tag, key, row);
            }
        }
        if !had_id {
            self.ids.get_mut(&tag).unwrap().insert(id, key.clone());
        }
        let n = self.next_id.get_mut(&tag).unwrap();
        let before = *n;
        *n = (*n).max(id + 1);
        Ok(Undo::Row { key: key.clone(), old, next_id_before: Some(before), base })
    }

    fn apply(&mut self, op: &Op) -> Result<Undo, String> {
        if !matches!(op, Op::Put { .. } | Op::Del { .. } | Op::Bulk { .. }) {
            self.defs += 1;
        }
        match op {
            Op::Create(t) => {
                if self.tables.contains_key(&t.name) || self.by_tag.contains_key(&t.tag) {
                    return Err(format!("table {} already exists", t.name));
                }
                let before = self.next_tag;
                self.next_tag = self.next_tag.max(t.tag + 1);
                self.by_tag.insert(t.tag, t.name.clone());
                self.ids.insert(t.tag, Layered::new().into());
                self.next_id.insert(t.tag, 1);
                self.bounds.insert(t.tag, vec![None; t.also.len() + t.columns.len()]);
                self.tables.insert(t.name.clone(), Arc::new(t.clone()));
                match query::compile(self, t) {
                    Ok(c) => {
                        self.compiled.insert(t.tag, c);
                    }
                    Err(e) => {
                        self.tables.remove(&t.name);
                        self.by_tag.remove(&t.tag);
                        self.ids.remove(&t.tag);
                        self.next_id.remove(&t.tag);
                        self.next_tag = before;
                        return Err(e.to_string());
                    }
                }
                // Every ALSO column gets an index, as MySQL gives a foreign key one.
                let mut ixs = Vec::new();
                for i in 0..t.also.len() {
                    let col = t.also_col(i);
                    ixs.push(self.build_index(t, &col, &[col.clone()], false, true)?);
                }
                self.indexes.insert(t.tag, ixs);
                // Rows already there may name rows this table will have.
                let early: Vec<Arc<Table>> = self.tables.values().filter(|x| x.tag != t.tag && x.keys.iter().any(|k| k.to == t.name)).cloned().collect();
                for x in early {
                    let rows: Vec<Row> = self.table_rows(x.tag).1.map(|(_, r)| r.into_owned()).collect();
                    for r in rows {
                        for l in self.links(&x, &r).into_iter().filter(|l| l.0 == t.tag) {
                            self.refs.update(&l, || 0, |e| {
                                *e += 1;
                                *e
                            });
                        }
                    }
                }
                Ok(Undo::Created { name: t.name.clone(), next_tag_before: before })
            }
            Op::Drop(name) => {
                if let Some(tp) = self.tops.iter().find(|tp| &tp.child == name || &tp.on == name || tp.within.as_ref() == Some(name)) {
                    return Err(format!("top list {} uses {name}: drop it first", tp.name));
                }
                let table = self.tables.get(name).ok_or_else(|| format!("no table {name}"))?.clone();
                let tag = table.tag;
                // A rule of this transaction's own goes with the table, to come back with it.
                let mut lifted = None;
                let mut open = Vec::new();
                if self.has_open_rule(tag) {
                    self.settle_indexes(tag);
                    let keys: Vec<Key> = self.ids[&tag].values().map(|k| k.into_owned()).collect();
                    let now: Vec<Row> = keys.iter().map(|k| self.rows.get(k).expect("a row with an id").into_owned()).collect();
                    lifted = self.rows.lift(tag, &keys).map(Box::new);
                    for (k, row) in keys.into_iter().zip(now) {
                        self.rows.insert(k, row);
                    }
                    open = self.open_rules.iter().filter(|(_, t, _)| *t == tag).copied().collect();
                    self.open_rules.retain(|(_, t, _)| *t != tag);
                } else {
                    self.settle(tag);
                }
                self.bounds.remove(&tag);
                // Rows elsewhere may still name its rows, with key checks off.
                let refs = self.take_refs(tag);
                self.tables.remove(name);
                self.compiled.remove(&tag);
                let gone: Vec<(u32, Key)> = self.kept.range((tag, Key::new())..(tag + 1, Key::new())).map(|(k, _)| k.into_owned()).collect();
                for k in gone {
                    self.kept.remove(&k);
                }
                self.by_tag.remove(&table.tag);
                let ids = self.ids.remove(&table.tag).unwrap_or_default();
                let mut rows = Vec::with_capacity(ids.len() as usize);
                for key in ids.values() {
                    let key = key.into_owned();
                    let row = self.rows.remove(&key).ok_or("a row is missing")?;
                    self.count(&key, &row, -1);
                    self.add_refs(&table, &row, -1);
                    rows.push((key, row));
                }
                let next_id = self.next_id.remove(&table.tag).unwrap_or(1);
                let indexes = self.indexes.remove(&table.tag).unwrap_or_default();
                Ok(Undo::Dropped { table, rows, next_id, indexes, refs, lifted, open })
            }
            Op::Put { key, row } => self.put_row(key, row, false),
            Op::Del { key } => {
                let (tag, id) = *key.last().ok_or("an empty key")?;
                let t = self.table_of_tag(tag).ok_or("a row of a table that doesn't exist")?.clone();
                let held = self.stale_entries(tag, key);
                let base = self.base_of(key);
                let old = self.rows.remove(key).ok_or("deleting a row that isn't there")?;
                self.count(key, &old, -1);
                self.add_refs(&t, &old, -1);
                self.unindex(tag, key, &old, held);
                self.ids.get_mut(&tag).unwrap().remove(&id);
                Ok(Undo::Row { key: key.clone(), old: Some(old), next_id_before: None, base })
            }
            Op::Bulk { tag, scope, rule } => {
                let t = self.table_of_tag(*tag).ok_or("a bulk change of a table that doesn't exist")?.clone();
                let effect = match self.effect_known(&t, scope, rule) {
                    Some(e) => e,
                    None => self.effect_by_rows(&t, scope, rule, 0).map_err(|e| e.to_string())?.ok_or("a bulk change that its rows can't take")?,
                };
                Ok(self.bulk(*tag, scope, rule.clone(), effect))
            }
            Op::Index { table, name, cols, unique } => {
                let t = self.tables.get(table).ok_or_else(|| format!("no table {table}"))?.clone();
                if self.indexes[&t.tag].iter().any(|i| &i.name == name) || name == "primary" {
                    return Err(format!("{table} already has an index {name}"));
                }
                if cols.is_empty() || cols.len() > 16 {
                    return Err("an index takes 1 to 16 columns".into());
                }
                let ix = self.build_index(&t, name, cols, *unique, false)?;
                self.indexes.get_mut(&t.tag).unwrap().push(ix);
                Ok(Undo::IndexMade { tag: t.tag, name: name.clone() })
            }
            Op::DropIndex { table, name } => {
                let t = self.tables.get(table).ok_or_else(|| format!("no table {table}"))?;
                let tag = t.tag;
                // Taken back, it must be as good as it was: it can't be brought up to date while it is out.
                self.settle_indexes(tag);
                let list = self.indexes.get_mut(&tag).unwrap();
                let at = list.iter().position(|i| &i.name == name).ok_or_else(|| format!("{table} has no index {name}"))?;
                if list[at].implicit {
                    return Err(format!("index {name} comes with the ALSO link and goes with it"));
                }
                let index = list.remove(at);
                Ok(Undo::IndexDropped { tag, at, index: Box::new(index) })
            }
            Op::Top { name, on, child, col, within } => {
                if self.tops.iter().any(|t| &t.name == name) {
                    return Err(format!("there's already a top list {name}"));
                }
                let tp = self.build_top(name, on, child, col.as_deref(), within.as_deref())?;
                self.tops.push(tp);
                Ok(Undo::TopMade { name: name.clone() })
            }
            Op::DropTop { name } => {
                let at = self.tops.iter().position(|t| &t.name == name).ok_or_else(|| format!("there's no top list {name}"))?;
                let top = self.tops.remove(at);
                Ok(Undo::TopDropped { at, top: Box::new(top) })
            }
            Op::Asked(q) => {
                self.questions.push(q.clone());
                Ok(Undo::Asked)
            }
            Op::Routine { name, text } => {
                let old = match text {
                    Some(t) => self.procs.insert(name.clone(), std::sync::Arc::new(crate::sql::parse_procedure(t).map_err(|m| format!("procedure {name}: {m}"))?)),
                    None => self.procs.remove(name),
                };
                Ok(Undo::Routine { name: name.clone(), old })
            }
            Op::Redefine(t) => {
                let name = self.by_tag.get(&t.tag).cloned().ok_or("redefining a table that doesn't exist")?;
                if name != t.name {
                    return Err("a table keeps its name when redefined".into());
                }
                if !self.ids[&t.tag].is_empty() || self.indexes[&t.tag].iter().any(|i| !i.implicit) {
                    return Err(format!("{name} is redefined only with no rows and no indexes of its own"));
                }
                self.settle(t.tag);
                self.bounds.remove(&t.tag);
                let was = &self.tables[&name];
                let relinked = was.also != t.also || was.parent != t.parent || was.owner_name != t.owner_name || was.also_names != t.also_names;
                if relinked {
                    // A new owner or links changes the keys of the rows here and
                    // below, and what tables below see: all of them must be empty.
                    let below = self.below(&name);
                    if let Some(x) = below.iter().find(|x| !self.ids[&self.tables[*x].tag].is_empty()) {
                        return Err(format!("{x} has rows: a table's owner and links change only while it and the tables IN it are empty"));
                    }
                    if let Some(tp) = self.tops.iter().find(|tp| below.iter().any(|b| *b == tp.child || *b == tp.on || tp.within.as_ref() == Some(b))) {
                        return Err(format!("top list {} uses {}: drop it first", tp.name, tp.child));
                    }
                    if let Some(p) = &t.parent {
                        if !self.tables.contains_key(p) {
                            return Err(format!("there's no table {p}"));
                        }
                        if below.contains(p) {
                            return Err(format!("{name} can't be IN {p}: {p} is IN {name}"));
                        }
                    }
                    if let Some(a) = t.also.iter().find(|a| !self.tables.contains_key(*a)) {
                        return Err(format!("there's no table {a}"));
                    }
                }
                let old = self.tables.insert(name.clone(), Arc::new(t.clone())).expect("there");
                let tag = t.tag;
                let kept: Vec<((u32, Key), Tally)> = self.kept.range((tag, Key::new())..(tag + 1, Key::new())).map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
                for (k, _) in &kept {
                    self.kept.remove(k);
                }
                let compiled = self.compiled.remove(&tag);
                match query::compile(self, t) {
                    Ok(c) => {
                        self.compiled.insert(tag, c);
                    }
                    Err(e) => {
                        self.undo(Undo::Redefined { old, kept, compiled: compiled.map(Box::new), relinked: false });
                        return Err(e.to_string());
                    }
                }
                if relinked {
                    if let Err(e) = self.relink(&name) {
                        self.undo(Undo::Redefined { old, kept, compiled: compiled.map(Box::new), relinked: true });
                        return Err(e);
                    }
                }
                Ok(Undo::Redefined { old, kept, compiled: compiled.map(Box::new), relinked })
            }
            Op::Rename { from, to } => {
                if self.tables.contains_key(to) {
                    return Err(format!("table {to} already exists"));
                }
                if !self.tables.contains_key(from) {
                    return Err(format!("there's no table {from}"));
                }
                if let Some(x) = self.tables.values().find(|x| x.keys.iter().any(|k| &k.to == to)) {
                    return Err(format!("{} has a foreign key waiting for a table named {to}: make that table, or drop the key first", x.name));
                }
                self.rename(from, to);
                let mut broken = None;
                let tags: Vec<(u32, Arc<Table>)> = self.tables.values().map(|t| (t.tag, t.clone())).collect();
                for (tag, t) in &tags {
                    match query::compile(self, t) {
                        Ok(c) => {
                            self.compiled.insert(*tag, c);
                        }
                        Err(e) => {
                            broken = Some(format!("{}: {e}", t.name));
                            break;
                        }
                    }
                }
                if let Some(m) = broken {
                    self.undo(Undo::Renamed { from: from.clone(), to: to.clone() });
                    return Err(format!("renaming {from} renames its {from}_id columns, and {m}"));
                }
                Ok(Undo::Renamed { from: from.clone(), to: to.clone() })
            }
            Op::NextId { table, next } => {
                let tag = self.tables.get(table).ok_or_else(|| format!("no table {table}"))?.tag;
                let n = self.next_id.get_mut(&tag).unwrap();
                let before = *n;
                // Only ever raised: an id already given is never given again.
                *n = before.max(*next);
                Ok(Undo::NextId { tag, before })
            }
        }
    }

    /// Adds or takes away a row's bytes, when they are being counted.
    fn count(&mut self, key: &Key, row: &Row, sign: i64) {
        if let Some(b) = self.bytes.as_mut() {
            *b.alone() += sign * row_bytes(key, row);
        }
    }

    /// Called for each row a statement looks at: past the deadline, the
    /// statement stops. The clock is read once every 1,024 rows.
    pub(crate) fn tick(&self) -> R<()> {
        CTX.with(|c| {
            let n = c.ticks.get().wrapping_add(1);
            c.ticks.set(n);
            if n % 1024 == 0 {
                if let Some(d) = c.deadline.get() {
                    if std::time::Instant::now() >= d {
                        return Err(Error::TimedOut);
                    }
                }
            }
            Ok(())
        })
    }

    /// The first id after every row a table has.
    fn after_last(&self, tag: u32) -> u64 {
        self.ids[&tag].last_in(..).map_or(1, |(id, _)| *id + 1)
    }

    /// The id for a new row that is given none. The next id is always past
    /// every row; if it ever weren't, the row there must not be written over.
    fn free_id(&self, tag: u32) -> u64 {
        let next = self.next_id[&tag];
        if self.ids[&tag].contains_key(&next) { self.after_last(tag) } else { next }
    }

    /// Take a change back. An id taken is given back only if no one has
    /// taken a later one since: another transaction may have.
    /// Take changes back, the last first.
    fn undo_all(&mut self, undo: Vec<Undo>) {
        // The next ids there were. Looked at once at the end: at each row it
        // would go through all those taken back before it.
        let mut were: Vec<(u32, u64)> = Vec::new();
        for u in undo.into_iter().rev() {
            if let Undo::Row { key, next_id_before: Some(_), .. } = &u {
                let tag = key.last().expect("a key").0;
                if !were.iter().any(|(t, _)| *t == tag) {
                    were.extend(self.next_id.get(&tag).map(|n| (tag, *n)));
                }
            }
            self.undo(u);
        }
        for (tag, was) in were {
            let Some(n) = self.next_id.get(&tag).copied().filter(|n| *n < was) else { continue };
            // Others may have put rows in past it, with ids of their own.
            if let Some(last) = self.ids[&tag].last_in(n..was).map(|(id, _)| *id) {
                self.next_id.insert(tag, last + 1);
            }
        }
    }

    fn undo(&mut self, u: Undo) {
        if !matches!(u, Undo::Row { .. } | Undo::Bulk { .. }) {
            self.defs += 1;
        }
        match u {
            Undo::Bulk { tag, scope, seq, bytes, places, was } => {
                let t = self.table_of_tag(tag).unwrap().clone();
                // An index that has seen the rule holds its values: those go back first.
                for i in 0..self.indexes[&tag].len() {
                    let ix = &self.indexes[&tag][i];
                    if ix.upto < seq {
                        continue;
                    }
                    let upto = ix.upto;
                    let mut held = Vec::new();
                    self.each_row(&t, &scope, upto, &mut |k, was, _| {
                        held.push((k.clone(), ix.entry(k, was)));
                        true
                    });
                    // Rules made since, by others, are over other rows: `seq - 1`
                    // is where these rows were, and those rows' entries stay as they are.
                    let back: Vec<Entry> = held.iter().map(|(k, _)| ix.entry(k, &self.rows.as_of(k, seq - 1).expect("a row"))).collect();
                    let ix = &mut self.indexes.get_mut(&tag).unwrap()[i];
                    for ((k, was), now) in held.into_iter().zip(back) {
                        if was != now {
                            let id = k.last().unwrap().1;
                            ix.map.remove_held((was, id));
                            ix.map.insert_new((now, id), ());
                        }
                    }
                }
                self.rows.unrule(tag, &scope, seq);
                self.open_rules.retain(|(.., s)| *s != seq);
                if let Some(b) = self.bytes.as_mut() {
                    *b.alone() -= bytes;
                }
                self.tally_places(&t, &places, -1);
                // They may have been worked out from the rows as the rule had them.
                if let Some(b) = self.bounds.get_mut(&tag) {
                    for (p, lo, hi) in was {
                        b[p] = Some(b[p].map_or((lo, hi), |(l, h)| (l.min(lo), h.max(hi))));
                    }
                }
            }
            Undo::Row { key, old, next_id_before, base } => {
                let (tag, id) = *key.last().unwrap();
                let next_id_before = next_id_before.filter(|b| self.next_id.get(&tag) == Some(&(*b).max(id + 1)));
                let t = self.table_of_tag(tag).unwrap().clone();
                let held = self.stale_entries(tag, &key);
                if let Some(cur) = self.rows.remove(&key) {
                    self.count(&key, &cur, -1);
                    self.add_refs(&t, &cur, -1);
                    self.unindex(tag, &key, &cur, held);
                    self.ids.get_mut(&tag).unwrap().remove(&id);
                }
                if let Some(o) = old {
                    self.widen(tag, &o);
                    self.add_refs(&t, &o, 1);
                    self.reindex(tag, &key, &o);
                    self.count(&key, &o, 1);
                    self.rows.insert(key.clone(), o);
                    if let Some(b) = base {
                        // Under a rule not yet committed, which may be taken
                        // back later: the row as it was before that rule.
                        self.put_back(&t, &key, *b);
                    }
                    self.ids.get_mut(&tag).unwrap().insert(id, key);
                }
                if let Some(n) = next_id_before {
                    self.next_id.insert(tag, n);
                }
            }
            Undo::Created { name, next_tag_before } => {
                let t = self.tables.remove(&name).unwrap();
                self.take_refs(t.tag);
                self.by_tag.remove(&t.tag);
                self.compiled.remove(&t.tag);
                self.ids.remove(&t.tag);
                self.next_id.remove(&t.tag);
                self.indexes.remove(&t.tag);
                self.next_tag = next_tag_before;
            }
            Undo::IndexMade { tag, name } => {
                self.indexes.get_mut(&tag).unwrap().retain(|i| i.name != name);
            }
            Undo::IndexDropped { tag, at, index } => {
                let index = *index;
                self.indexes.get_mut(&tag).unwrap().insert(at, index);
            }
            Undo::TopMade { name } => {
                self.tops.retain(|t| t.name != name);
            }
            Undo::TopDropped { at, top } => {
                let top = *top;
                self.tops.insert(at, top);
            }
            Undo::Asked => {
                self.questions.pop();
            }
            Undo::Routine { name, old } => {
                match old {
                    Some(p) => self.procs.insert(name, p),
                    None => self.procs.remove(&name),
                };
            }
            Undo::Redefined { old, kept, compiled, relinked } => {
                let compiled = compiled.map(|c| *c);
                let tag = old.tag;
                let name = old.name.clone();
                self.tables.insert(old.name.clone(), old);
                self.bounds.remove(&tag);
                if relinked {
                    // It was so before, so it builds again.
                    let _ = self.relink(&name);
                }
                let now: Vec<(u32, Key)> = self.kept.range((tag, Key::new())..(tag + 1, Key::new())).map(|(k, _)| k.into_owned()).collect();
                for k in now {
                    self.kept.remove(&k);
                }
                for (k, v) in kept {
                    self.kept.insert(k, v);
                }
                match compiled {
                    Some(c) => {
                        self.compiled.insert(tag, c);
                    }
                    None => {
                        self.compiled.remove(&tag);
                    }
                }
            }
            Undo::Renamed { from, to } => {
                self.rename(&to, &from);
                let tags: Vec<(u32, Arc<Table>)> = self.tables.values().map(|t| (t.tag, t.clone())).collect();
                for (tag, t) in &tags {
                    if let Ok(c) = query::compile(self, t) {
                        self.compiled.insert(*tag, c);
                    }
                }
            }
            Undo::NextId { tag, before } => {
                self.next_id.insert(tag, before);
            }
            Undo::Dropped { table, rows, next_id, indexes, refs, lifted, open } => {
                for (k, n) in refs {
                    self.refs.insert(k, n);
                }
                self.by_tag.insert(table.tag, table.name.clone());
                self.next_id.insert(table.tag, next_id);
                let mut ids = Layered::new();
                for (key, row) in rows {
                    self.add_refs(&table, &row, 1);
                    ids.insert(key.last().unwrap().1, key.clone());
                    self.count(&key, &row, 1);
                    self.rows.insert(key, row);
                }
                self.ids.insert(table.tag, ids.into());
                self.indexes.insert(table.tag, indexes);
                let tag = table.tag;
                if let Ok(c) = query::compile(self, &table) {
                    self.compiled.insert(tag, c);
                }
                self.tables.insert(table.name.clone(), table);
                let keys: Vec<Key> = self.ids[&tag].values().map(|k| k.into_owned()).collect();
                for k in keys {
                    let row = self.rows.get(&k).unwrap().into_owned();
                    self.tally(tag, &k, &row, true);
                }
                if let Some(l) = lifted {
                    self.rows.lay(*l);
                }
                self.open_rules.extend(open);
            }
        }
    }
}

/// An UPDATE of this many rows or fewer changes them one by one.
const BULK_FEW: usize = 32;
/// With this many rules over one place, they are written into its rows
/// before another is made: every read of a row there runs through them.
const BULK_MOST: usize = 64;

/// A value written in a statement as it is, or with a minus.
fn constant(e: &Expr) -> Option<Value> {
    match e {
        Expr::Lit(v) => Some(v.clone()),
        Expr::Neg(x) => match &**x {
            Expr::Lit(Value::Int(n)) => n.checked_neg().map(Value::Int),
            Expr::Lit(Value::Dec { v, s }) => Some(Value::Dec { v: -v, s: *s }),
            _ => None,
        },
        _ => None,
    }
}

/// A number at a column's scale, if nothing is lost.
fn exact(v: &Value, ty: &Type) -> Option<i128> {
    let (n, from) = match v {
        Value::Int(n) => (*n as i128, 0),
        Value::Dec { v, s } => (*v, *s),
        _ => return None,
    };
    match ty {
        Type::Int { .. } => rescale_exact(n, from, 0),
        Type::Decimal { s, .. } => rescale_exact(n, from, *s),
        _ => None,
    }
}

/// What `SET c = e` does to the stored value, if it is a constant, or the
/// column itself with a constant added, taken away or multiplied in.
fn bulk_change(e: &Expr, c: &Column, own: &dyn Fn(&Expr) -> bool) -> Option<Change> {
    use crate::types::Arith::{Add, Mul, Sub};
    if let Expr::Arith(op, a, b) = e {
        let (v, first) = if own(a) { (constant(b)?, true) } else if own(b) { (constant(a)?, false) } else { return None };
        return match op {
            Add => exact(&v, &c.ty).map(Change::Add),
            Sub if first => exact(&v, &c.ty).and_then(|n| n.checked_neg()).map(Change::Add),
            // A whole number: times a fraction, the result may not fit the column.
            Mul if matches!(c.ty, Type::Int { .. } | Type::Decimal { .. }) => match v {
                Value::Int(n) => Some(Change::Mul(n as i128)),
                _ => None,
            },
            _ => None,
        };
    }
    let v = fit(&constant(e)?, &c.ty).ok()?;
    (c.nullable || !v.is_null()).then_some(Change::Set(v))
}

/// Where a foreign key's column is in the stored row.
fn key_place(t: &Table, k: &ForeignKey) -> Option<usize> {
    t.columns.iter().position(|c| c.name == k.col).map(|i| t.also.len() + i)
}

/// The tables above `t`, from the top down.
pub(crate) fn chain(tables: &BTreeMap<String, Arc<Table>>, t: &Table) -> Vec<String> {
    let mut out = Vec::new();
    let mut p = t.parent.clone();
    while let Some(name) = p {
        out.push(name.clone());
        p = tables.get(&name).and_then(|x| x.parent.clone());
        if out.len() > 64 {
            break;
        }
    }
    out.reverse();
    out
}

/// What a visible column of a table is made from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Src {
    Id,
    /// The id of the owner this many levels from the top.
    Owner(usize),
    /// An `ALSO` link, by position in the stored row.
    Link(usize),
    /// A declared column, by position in the stored row.
    Col(usize),
}

pub(crate) struct Vis {
    pub name: String,
    /// As declared.
    pub shown: String,
    pub ty: Type,
    pub nullable: bool,
    pub src: Src,
}

/// The `information_schema` tables answered, and their columns as MySQL 8
/// names them (`#`: a number). Others are taken as having no rows.
const INFO_TABLES: [(&str, &str); 11] = [
    ("schemata", "catalog_name schema_name default_character_set_name default_collation_name sql_path default_encryption"),
    ("tables", "table_catalog table_schema table_name table_type engine #version row_format #table_rows #avg_row_length #auto_increment create_time update_time table_collation create_options table_comment"),
    ("columns", "table_catalog table_schema table_name column_name #ordinal_position column_default is_nullable data_type #character_maximum_length #character_octet_length #numeric_precision #numeric_scale #datetime_precision character_set_name collation_name column_type column_key extra privileges column_comment generation_expression"),
    ("statistics", "table_catalog table_schema table_name #non_unique index_schema index_name #seq_in_index column_name collation #cardinality #sub_part nullable index_type comment index_comment is_visible"),
    ("table_constraints", "constraint_catalog constraint_schema constraint_name table_schema table_name constraint_type enforced"),
    ("key_column_usage", "constraint_catalog constraint_schema constraint_name table_catalog table_schema table_name column_name #ordinal_position #position_in_unique_constraint referenced_table_schema referenced_table_name referenced_column_name"),
    ("referential_constraints", "constraint_catalog constraint_schema constraint_name unique_constraint_catalog unique_constraint_schema unique_constraint_name match_option update_rule delete_rule table_name referenced_table_name"),
    ("check_constraints", "constraint_catalog constraint_schema constraint_name check_clause"),
    ("views", "table_catalog table_schema table_name view_definition check_option is_updatable definer security_type"),
    ("routines", "specific_name routine_catalog routine_schema routine_name routine_type data_type dtd_identifier routine_definition is_deterministic sql_data_access security_type created last_altered routine_comment definer"),
    ("triggers", "trigger_catalog trigger_schema trigger_name event_manipulation event_object_schema event_object_table action_statement action_timing"),
];

/// An index as this engine makes it: every index ends with the row's id, so
/// naming it adds nothing, and values with the id are unique already. `None`
/// when only the id is left.
fn without_id(mut ix: IndexDef, id: &str) -> Option<IndexDef> {
    if ix.cols.iter().any(|c| c == id) {
        ix.cols.retain(|c| c != id);
        ix.unique = false;
    }
    (!ix.cols.is_empty()).then_some(ix)
}

/// An index's name as MySQL has it: where `id` is the app's own, its primary
/// key is an index like others, and is called PRIMARY.
fn shown_index<'a>(t: &Table, name: &'a str) -> &'a str {
    if name == "primary_key" && t.own_id() { "PRIMARY" } else { name }
}

/// MySQL's COLUMN_KEY: PRI for id, UNI for a unique index of the column
/// alone, MUL for a link or the first column of another index.
fn column_key(v: &Vis, owners: usize, indexes: &[Index], own_id: bool) -> &'static str {
    let link = matches!(v.src, Src::Link(_)) || matches!(v.src, Src::Owner(d) if d + 1 == owners);
    if v.name == "_row" {
        ""
    } else if v.src == Src::Id || (own_id && indexes.iter().any(|i| i.name == "primary_key" && i.cols.contains(&v.name))) {
        "PRI"
    } else if indexes.iter().any(|i| i.unique && i.cols == [v.name.clone()]) {
        "UNI"
    } else if link || indexes.iter().any(|i| i.cols.first() == Some(&v.name)) {
        "MUL"
    } else {
        ""
    }
}

/// A MySQL foreign key worked into a table's definition: as its owner or a
/// link (`kind` from `link_kind`), the column then made for it; or a plain
/// column, indexed as MySQL indexes a foreign key, noting it isn't checked.
#[allow(clippy::too_many_arguments)]
fn take_foreign(table: &str, f: &ForeignDef, kind: Option<bool>, parent: &mut Option<String>, owner_name: &mut Option<String>, also: &mut Vec<String>, also_names: &mut Vec<Option<String>>, cols: &mut Vec<ColDef>, indexes: &mut Vec<IndexDef>, keys: &mut Vec<ForeignKey>, target: Option<Target>) -> R<()> {
    if let Some(c) = f.cols.iter().find(|c| !cols.iter().any(|d| &d.name == *c)) {
        return refuse(format!("foreign key column {c} isn't a column of {table}"));
    }
    let col = f.cols[0].clone();
    match kind {
        Some(owner) => {
            let name = if col == format!("{}_id", f.table) { None } else { Some(col.clone()) };
            if owner {
                *parent = Some(f.table.clone());
                *owner_name = name;
            } else {
                if also_names.is_empty() {
                    *also_names = vec![None; also.len()];
                }
                also.push(f.table.clone());
                also_names.push(name);
                if also_names.iter().all(Option::is_none) {
                    also_names.clear();
                }
            }
            cols.retain(|d| d.name != col);
            indexes.retain(|ix| ix.cols != [col.clone()]);
        }
        None => {
            let d = cols.iter_mut().find(|d| d.name == col).expect("checked");
            if let Some(k) = plain_key(f, d, target.as_ref())? {
                if keys.iter().any(|x| x.col == k.col) {
                    return refuse(format!("column {col} has a foreign key already"));
                }
                keys.push(k);
            } else if d.comment.is_none() {
                d.comment = Some(unchecked_note(&f.table));
            }
            if !indexes.iter().any(|ix| ix.cols.first() == Some(&col)) {
                let name = f.name.clone().filter(|n| !indexes.iter().any(|ix| &ix.name == n)).unwrap_or_else(|| col.clone());
                indexes.push(IndexDef { name, cols: f.cols.clone(), unique: false });
            }
        }
    }
    Ok(())
}

/// What a foreign key names in the other table.
enum Target {
    /// The number the engine gives each row.
    Rows,
    /// A column with a unique index of its own.
    Column(Type),
    /// Neither: such a key is only noted.
    Unfit,
}

fn target_of_key(id: &str, col: &str, find: impl Fn(&str) -> Option<Type>, unique: impl Fn(&str) -> bool) -> Target {
    if col == id {
        return Target::Rows;
    }
    match find(col) {
        Some(ty) if unique(col) => Target::Column(ty),
        _ => Target::Unfit,
    }
}

/// Whether values of two types can be equal as MySQL would have a foreign key's.
fn same_kind(a: &Type, b: &Type) -> bool {
    let kind = |t: &Type| match t {
        Type::Text { .. } | Type::Enum(_) => 1,
        Type::Int { .. } => 2,
        Type::Decimal { .. } => 3,
        Type::Date => 4,
        Type::Timestamp => 5,
        _ => 0,
    };
    kind(a) == kind(b) && kind(a) != 0
}

/// The foreign key an ordinary column can hold: the id of a row, or the value
/// of a column with a unique index. `None` for the others (several columns,
/// a column with no such index, SET DEFAULT), which are only noted on the column.
fn plain_key(f: &ForeignDef, d: &ColDef, target: Option<&Target>) -> R<Option<ForeignKey>> {
    if f.cols.len() != 1 || f.to.len() != 1 || d.generated.is_some() {
        return Ok(None);
    }
    match target {
        Some(Target::Rows) if !matches!(d.ty, Type::Int { .. }) => return Ok(None),
        Some(Target::Rows) => {}
        Some(Target::Column(ty)) if !same_kind(ty, &d.ty) => {
            return refuse(format!("column {} is {}, and {}.{} is {}: a foreign key and what it names must be of one kind", d.name, d.ty.sql_name(), f.table, f.to[0], ty.sql_name()));
        }
        Some(Target::Column(_)) => {}
        Some(Target::Unfit) => return Ok(None),
        // Not made yet: held to it once it is.
        None if !matches!(d.ty, Type::Int { .. } | Type::Text { .. }) => return Ok(None),
        None => {}
    }
    let on_delete = match f.on_delete.as_str() {
        "cascade" => OnDelete::Cascade,
        "restrict" => OnDelete::Restrict,
        "set null" => OnDelete::SetNull,
        _ => return Ok(None),
    };
    if on_delete == OnDelete::SetNull && !d.nullable {
        return refuse(format!("column {} is NOT NULL, so its foreign key can't be ON DELETE SET NULL", d.name));
    }
    Ok(Some(ForeignKey { col: d.name.clone(), to: f.table.clone(), to_col: f.to[0].clone(), on_delete, follows: f.on_update == "cascade" }))
}

/// Foreign keys' names as written, each once.
fn named_fks(fks: Vec<(String, String)>, written: &[String]) -> R<Vec<(String, String)>> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (n, c) in fks {
        if out.iter().any(|(m, _)| m.to_lowercase() == n.to_lowercase()) {
            return refuse(format!("there are two foreign keys named {n}"));
        }
        out.push((written.iter().find(|w| w.to_lowercase() == n).cloned().unwrap_or(n), c));
    }
    Ok(out)
}

/// The note a foreign key that isn't a link leaves on its column.
fn unchecked_note(to: &str) -> String {
    format!("foreign key to {to}, not checked here")
}

/// The time now, as a DATETIME to `fsp` digits of fraction or a DATE.
fn now_value(ty: &Type, fsp: u8) -> Value {
    let us = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_micros() as i64).unwrap_or(0);
    match ty {
        Type::Date => Value::Date(us.div_euclid(86_400_000_000) as i32),
        _ => {
            let unit = 10i64.pow(6 - fsp.min(6) as u32);
            Value::Ts(us - us.rem_euclid(unit))
        }
    }
}

/// `CURRENT_TIMESTAMP` as MySQL writes it, with its digits if any.
fn now_text(fsp: u8) -> String {
    if fsp == 0 { "CURRENT_TIMESTAMP".into() } else { format!("CURRENT_TIMESTAMP({fsp})") }
}

/// Whether a column name is one of `information_schema`'s.
pub fn info_column(name: &str) -> bool {
    INFO_TABLES.iter().any(|(_, cols)| cols.split_whitespace().any(|c| c.trim_start_matches('#') == name))
}

pub(crate) const ID_TYPE: Type = Type::Int { bits: 64, unsigned: true };

pub(crate) fn visible(tables: &BTreeMap<String, Arc<Table>>, t: &Table) -> Vec<Vis> {
    let mut v = vec![Vis { name: t.row_name().into(), shown: String::new(), ty: ID_TYPE, nullable: false, src: Src::Id }];
    let above = chain(tables, t);
    for (d, a) in above.iter().enumerate() {
        // The direct owner's link may have its own name; higher owners' are <table>_id.
        let name = if d + 1 == above.len() { t.owner_col().unwrap() } else { format!("{a}_id") };
        v.push(Vis { name, shown: String::new(), ty: ID_TYPE, nullable: false, src: Src::Owner(d) });
    }
    for i in 0..t.also.len() {
        v.push(Vis { name: t.also_col(i), shown: String::new(), ty: ID_TYPE, nullable: false, src: Src::Link(i) });
    }
    let n = t.also.len();
    for (j, c) in t.columns.iter().enumerate() {
        v.push(Vis { name: c.name.clone(), shown: String::new(), ty: c.ty.clone(), nullable: c.nullable, src: Src::Col(n + j) });
    }
    for x in v.iter_mut() {
        x.shown = t.show(&x.name).to_string();
    }
    v
}

/// A table's visible columns as they are shown and as VALUES without names
/// takes them: in the order declared, if it was kept. The columns the engine
/// adds go around those: id first, higher owners' ids last.
pub(crate) fn column_order(t: &Table, vis: &[Vis]) -> Vec<usize> {
    if t.order.is_empty() {
        return (t.own_id() as usize..vis.len()).collect();
    }
    let mut out: Vec<usize> = t.order.iter().filter_map(|c| vis.iter().position(|v| v.name == *c)).collect();
    if !t.own_id() && !out.contains(&0) {
        out.insert(0, 0);
    }
    out.extend((t.own_id() as usize..vis.len()).filter(|i| !out.contains(i)).collect::<Vec<_>>());
    out
}

/// The declared order worth keeping: nothing when it is the order the
/// columns are in anyway, or when it doesn't say where the links go (a table
/// made with IN or ALSO).
fn tidy_order(tables: &BTreeMap<String, Arc<Table>>, t: &Table, mut order: Vec<String>) -> Vec<String> {
    let vis = visible(tables, t);
    order.retain(|c| vis.iter().any(|v| v.name == *c));
    if !t.own_id() && order.first().is_some_and(|c| c == t.row_name()) {
        order.remove(0);
    }
    if t.owner_col().iter().chain((0..t.also.len()).map(|i| t.also_col(i)).collect::<Vec<_>>().iter()).any(|c| !order.contains(c)) {
        return Vec::new();
    }
    if order.iter().eq(vis[1..].iter().map(|v| &v.name)) { Vec::new() } else { order }
}

/// The names in `written` that name one of these columns, once each, and
/// aren't in lower case.
fn declared(vis: &[Vis], written: impl Iterator<Item = String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    written
        .filter(|w| {
            let low = w.to_lowercase();
            vis.iter().any(|v| v.name == low) && seen.insert(low)
        })
        .collect::<Vec<_>>()
        .into_iter()
        .filter(|w| *w != w.to_lowercase())
        .collect()
}

/// A value SET gives a column, as the column holds it.
fn column_value(c: &Column, v: &Value) -> R<Value> {
    let x = fit(v, &c.ty).map_err(|e| Error::Refused(format!("column {}: {e}", c.name)))?;
    if x.is_null() && !c.nullable {
        return refuse(format!("column {} can't be NULL", c.name));
    }
    Ok(x)
}

/// ON UPDATE CURRENT_TIMESTAMP, for the columns the UPDATE doesn't set itself.
fn stamp_row(t: &Table, row: &mut Row, set: &dyn Fn(usize) -> bool) {
    for (k, c) in t.columns.iter().enumerate() {
        let j = t.also.len() + k;
        if let Some(f) = c.on_update.filter(|_| !set(j)) {
            row[j] = now_value(&c.ty, f);
        }
    }
}

pub(crate) fn read_src(src: Src, key: &Key, row: &Row) -> Value {
    match src {
        Src::Id => Value::Int(key.last().unwrap().1 as i64),
        Src::Owner(d) => Value::Int(key[d].1 as i64),
        Src::Link(i) | Src::Col(i) => row[i].clone(),
    }
}

#[path = "open.rs"]
mod open;
#[path = "adds.rs"]
mod adds;
#[path = "small.rs"]
mod small;
#[path = "batch.rs"]
mod batch;
pub use batch::{Batch, BatchFor};
pub use small::SmallRead;
use adds::{Owed, Term};

#[derive(Default)]
struct Txn {
    ops: Vec<Op>,
    undo: Vec<Undo>,
    /// What it has written, held until it ends.
    wrote: Hold,
    /// What its SELECT ... FOR UPDATE read, held until it ends.
    locked: Hold,
    /// What it adds to rows it hasn't taken for itself (`adds.rs`).
    owed: Vec<Owed>,
    /// Those rows, as if written.
    owes: Hold,
    /// How many bytes larger it made the rows, where they are counted.
    net: i64,
    /// Its place among the open ones (`open.rs`).
    place: usize,
}

/// A SELECT with all it needs of the database, from `Db::gather`.
pub struct Gathered {
    conn: Conn,
    /// When it must have finished, if there is a time limit.
    until: Option<std::time::Instant>,
    what: query::Gathered,
}

impl Gathered {
    /// The answer, as of when it was gathered.
    pub fn finish(self) -> R<Output> {
        let _running = Running::start(self.conn, self.until.map(|u| u.saturating_duration_since(std::time::Instant::now())));
        query::run_gathered(self.what).map(|(columns, rows)| Output::Rows { columns, rows })
    }
}

/// The most reports run beside the writes at once.
const REPORTS: usize = 8;
/// The most rows marked with the bulk rules they have that are copied for one.
const REPORT_MARKED: usize = 50_000;

/// What came of `Db::read_brief`.
pub enum Brief {
    Done(R<Output>),
    /// It takes long: `Db::report` it.
    Long,
    /// It meets what another transaction holds, as `read_kept`'s None.
    Held,
}

/// A SELECT with all it may read, put aside for it.
pub struct Report {
    conn: Conn,
    until: Option<std::time::Instant>,
    q: crate::sql::Query,
    shape: Option<Arc<crate::sql::Shape>>,
    /// Rows others had changed and not committed, as they were.
    past: Vec<(Key, Option<Row>)>,
    /// What those others had written.
    others: Vec<Set>,
    st: State,
    /// Let go last: a checkpoint may begin then.
    _running: Arc<()>,
}

impl Report {
    /// The answer, as of when it was put aside. None if it has to be run with
    /// the database after all: it read something others were changing that
    /// can't be told apart row by row, or an index that must be brought up to
    /// date first.
    pub fn finish(self) -> Option<R<Output>> {
        let from = std::time::Instant::now();
        let _on = Running::start(self.conn, self.until.map(|u| u.saturating_duration_since(from)));
        let mut past = query::Past::default();
        for (key, was) in &self.past {
            past.add(key, was.as_ref());
        }
        foot_start(Set::default());
        let r = query::plan(&self.st, &self.q).and_then(|p| query::run_past(&self.st, p, &past));
        let foot = foot_take().expect("begun above");
        if matches!(r, Err(Error::Stale(_))) || !self.others.is_empty() && (!foot.scans.is_empty() || self.others.iter().any(|o| reads_meet_but_scans(&foot, o))) {
            return None;
        }
        // Not so long after all, with its values or by now.
        if let Some(s) = self.shape.as_ref().filter(|_| from.elapsed() < std::time::Duration::from_millis(1)) {
            s.long.store(false, std::sync::atomic::Ordering::Relaxed);
        }
        Some(r.map(|(mut columns, rows)| {
            show_headers(&self.q, &mut columns);
            Output::Rows { columns, rows }
        }))
    }
}

/// The most notes of open transactions a read looks through for rows as they
/// were committed. With more, it waits for those it meets.
const PAST_NOTES: usize = 100_000;

/// The most places in a transaction's lists for them to be used again.
const SPARE: usize = 16;

pub struct Db {
    st: State,
    log: Option<DbLog>,
    /// Open transactions, by connection.
    txns: Latch<open::Open>,
    /// The connection whose statement is running.
    cur: Conn,
    /// The empty lists of a transaction that ended, for the next one.
    spare: (Vec<Op>, Vec<Undo>),
    /// See `Db::litter`.
    litter: Option<Stmt>,
    /// Rows the running statement found to change and that had the new values
    /// already: an open transaction holds them like those it changed.
    same: Vec<Key>,
    /// Who each connection whose statement was blocked waits for.
    waits: Latch<NumMap<Conn, Vec<Conn>>>,
    /// Rows a blocked connection wants to itself while others add to them:
    /// no one new adds to these until it has had its turn.
    wants: NumMap<Conn, Vec<(u32, u64)>>,
    /// Whether an addition may be kept apart until COMMIT (it may, unless a check turns it off).
    adds_on: bool,
    /// Whether a plain read sees others' rows as they were committed, and
    /// doesn't wait (it does, unless a check turns it off).
    past_on: bool,
    paging: Option<Paging>,
    file: Option<Arc<PageFile>>,
    /// What the checkpoint begun last put aside, until it is on pages.
    saved: Option<Arc<Saved>>,
    /// A checkpoint is being written.
    writing: bool,
    /// Who writes automatic checkpoints, if not whoever made the change.
    writer: Option<Arc<dyn Fn(SaveJob) + Send + Sync>>,
    note: Option<String>,
    replayed: u64,
    /// Whether foreign keys on ordinary columns go unchecked for now (SET
    /// FOREIGN_KEY_CHECKS = 0): values may name rows that come later, and a
    /// table they name can be dropped. Deleting a row still does what they say.
    loose: bool,
    /// An INSERT that gives 0 for the id asks for the next one, as in MySQL
    /// unless the client set NO_AUTO_VALUE_ON_ZERO. Otherwise it is refused.
    zero_is_next: bool,
    /// Writes that would take the stored rows past this many bytes are refused.
    size_limit: Option<u64>,
    /// A statement that runs longer is stopped.
    time_limit: Option<std::time::Duration>,
    /// Connections' @variables and the last id each was given, for
    /// statements run here and not through the server (which keeps its own).
    vars: HashMap<(Conn, String), Value>,
    last_ids: Latch<NumMap<Conn, u64>>,
    /// Transactions that held something and have ended.
    ends: u64,
    /// Plans kept for statements' shapes, by the shape's number. Behind a
    /// lock so that readers sharing the database can keep and find them.
    plans: std::sync::RwLock<NumMap<u64, Arc<KeptPlan>>>,
    /// It follows another: only `take_sent` changes it.
    read_only: bool,
    /// The log has grown long though few rows changed: see `ask_checkpoint`.
    asked: bool,
    /// INSERTs of many rows take the shorter way (`batch.rs`); and how many did.
    batches_on: bool,
    batched: u64,
    /// The first id the engine made for the INSERT it ran last, if it made one.
    made_id: Option<u64>,
    /// Held by each report that is running (`Db::report`).
    reports: Arc<()>,
    /// Entries put aside for reports since there was last none.
    set_apart: u64,
    /// The connection whose CHECKPOINT waits for its turn: no new report starts.
    save_waits: Option<Conn>,
    /// Whether plans are kept at all (they are, unless a check turns it off).
    keeping: bool,
    /// Whether an UPDATE may become a bulk rule (it may, unless a check turns it off).
    bulk_on: bool,
    /// Small writes take turns at a row here (`small.rs`).
    rows_turn: small::RowTurns,
}

/// A plan kept for a statement's shape, for the definitions as they were.
struct KeptPlan {
    defs: (u64, u64),
    uses: std::sync::atomic::AtomicU32,
    what: Kept,
    /// For an UPDATE of one row by its id: where its values go, once it has
    /// run the ordinary way (`Db::update`).
    point: std::sync::OnceLock<Point>,
    /// For a DELETE of one row by its id: its table, if no other can own its
    /// rows or name them, once it has run the ordinary way (`Db::delete`).
    alone: std::sync::OnceLock<Arc<Table>>,
    /// For a query that runs as it is kept (`Db::read_direct`).
    direct: std::sync::OnceLock<Direct>,
    /// For a query that may run beside small writes (`Db::small_read`).
    side: std::sync::OnceLock<Option<query::Side>>,
}

/// What is the same every time a query's shape runs.
struct Direct {
    /// Its columns, headed as the query shows them.
    columns: Vec<OutCol>,
    /// How kept totals answer it, if they do.
    way: Option<query::KeptQ>,
}

/// An UPDATE of one row by its id, of plain columns that no other row names:
/// what is the same every time its shape runs.
struct Point {
    t: Arc<Table>,
    /// Places in the stored row, in the order of SET.
    to: Vec<usize>,
    /// If all it does is add: what to each place in `to`.
    adds: Option<Vec<Term>>,
}

/// The rows of VALUES when each value is written out, moved and not worked
/// out: `query::values` would give the same. Err: them back, as one isn't.
/// The value a new row has in a column that was given this one, or none.
fn stored_value(c: &Column, given: Option<&Value>) -> R<Value> {
    if c.generated.is_some() {
        if given.is_some() {
            return refuse(format!("column {} is worked out from ({}): it can't be given", c.name, c.generated.as_ref().unwrap()));
        }
        return Ok(Value::Null);
    }
    let value = match given {
        Some(x) => fit(x, &c.ty).map_err(|e| Error::Refused(format!("column {}: {e}", c.name)))?,
        None => match c.now {
            Some(f) => now_value(&c.ty, f),
            None => c.default.clone().unwrap_or(Value::Null),
        },
    };
    if value.is_null() && !c.nullable {
        return refuse(if given.is_some() { format!("column {} can't be NULL", c.name) } else { format!("column {} needs a value", c.name) });
    }
    Ok(value)
}

/// The row of a table without links or worked-out columns; `given` by visible column.
fn stored_row<'a>(t: &Table, vis: &[Vis], given: impl Fn(usize) -> Option<&'a Value>) -> R<Row> {
    let mut row: Row = Vec::with_capacity(t.columns.len());
    for (i, v) in vis.iter().enumerate() {
        if let Src::Col(j) = v.src {
            row.push(stored_value(&t.columns[j], given(i))?);
        }
    }
    Ok(row)
}

fn plain_values(rows: Vec<Vec<Expr>>) -> Result<Vec<Vec<Value>>, Vec<Vec<Expr>>> {
    if !rows.iter().flatten().all(|e| matches!(e, Expr::Lit(_))) {
        return Err(rows);
    }
    let value = |e| if let Expr::Lit(v) = e { v } else { unreachable!("seen above") };
    Ok(rows.into_iter().map(|r| r.into_iter().map(value).collect()).collect())
}

/// What an UPDATE or a DELETE by id comes to, before anything is changed.
#[derive(Debug, PartialEq)]
enum Found {
    None,
    Same(Key),
    Change(Key, Row),
    /// For a DELETE: the row to go.
    Gone(Key),
}

enum Kept {
    /// The shape's plan depends on its values: plan each statement.
    No,
    Query(query::Plan),
    Rows(query::RowsPlan),
}

/// A kept plan is made again after this many uses: which table to start
/// from and which index to use were chosen for the rows there were.
const KEPT_USES: u32 = 1024;
/// How many plans are kept before all are forgotten.
const PLANS_KEPT: usize = 4096;

/// Whether every use of a kept plan is checked against a plan made from the
/// statement as written, and stops the process if they differ: set
/// BEENGA_KEPT_CHECK=1. For the tests.
fn kept_check() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("BEENGA_KEPT_CHECK").is_ok_and(|v| v == "1"))
}

/// The engine as what runs a procedure's statements, for one connection.
struct Engine<'a> {
    db: &'a mut Db,
    conn: Conn,
}

impl crate::proc::Host for Engine<'_> {
    type Err = Error;
    fn run(&mut self, stmt: Stmt, locking: bool, kept: Option<Fill>) -> R<Output> {
        self.db.run_kept(self.conn, stmt, locking, kept.as_ref())
    }
    fn proc(&mut self, name: &str) -> R<Option<Arc<crate::sql::Proc>>> {
        Ok(self.db.procedure(name))
    }
    fn var(&mut self, name: &str) -> Value {
        self.db.vars.get(&(self.conn, name.to_string())).cloned().unwrap_or(Value::Null)
    }
    fn set_var(&mut self, name: &str, v: Value) {
        self.db.vars.insert((self.conn, name.to_string()), v);
    }
    fn last_id(&mut self) -> u64 {
        self.db.last_ids.get(&self.conn).copied().unwrap_or(0)
    }
    fn fail(&mut self, code: u16, msg: String) -> Error {
        Error::Routine(code, msg)
    }
}

/// Where a database keeps its pages, and how.
#[derive(Clone)]
pub struct Paging {
    pub path: PathBuf,
    pub keys: pages::Keys,
    /// A page file of up to this many bytes is checked whole when it is
    /// opened; a larger one block by block, as it is read.
    pub check: u64,
    /// The most bytes of blocks read from pages to keep in memory.
    pub cache: usize,
    /// Take a checkpoint once this many entries have changed since the last
    /// one; 0 for only when asked.
    pub every: u64,
    /// Cut the log at a checkpoint once its newest part holds this many bytes;
    /// 0 for never.
    pub part: u64,
    /// A page file that stands for the log before it, if parts of that were
    /// deleted. Never written to.
    pub base: Option<PathBuf>,
}

impl Paging {
    pub fn new(path: impl Into<PathBuf>) -> Paging {
        Paging { path: path.into(), keys: pages::Keys::plain(), check: 64 << 20, cache: 64 << 20, every: 200_000, part: 64 << 20, base: None }
    }

    /// How many entries may change before an automatic checkpoint, for a cache
    /// of so many bytes. A checkpoint shares the disk with every commit, so
    /// fewer are better; but what has changed since the last one is in memory,
    /// and is gone through again after a crash.
    pub fn every_for(cache: usize) -> u64 {
        ((cache >> 20) as u64 * 800).clamp(200_000, 2_000_000)
    }
}

/// What a checkpoint did.
#[derive(Clone, Debug)]
pub struct Checkpointed {
    pub transactions: u64,
    pub bytes: u64,
    pub entries: u64,
    pub ms: f64,
    /// How much of that nothing else could run for.
    pub held_ms: f64,
    /// Blocks and pages written and kept, and whether it was a fresh file.
    pub written: pages::Written,
    /// Pages the file has in use, and pages no longer named, after it.
    pub live_pages: u64,
    pub dead_pages: u64,
}

impl Checkpointed {
    /// What CHECKPOINT answers.
    pub fn output(&self) -> Output {
        Output::Rows {
            columns: ["Transactions", "Entries", "Bytes", "Written", "Fresh"].iter().map(|n| OutCol { name: n.to_string(), ty: None, shown: None }).collect(),
            rows: vec![vec![
                Value::Int(self.transactions as i64),
                Value::Int(self.entries as i64),
                Value::Int(self.bytes as i64),
                Value::Int((self.written.pages * pages::PAGE as u64) as i64),
                Value::Bool(self.written.fresh),
            ]],
        }
    }
}

/// The place in the log that a page file's catalog names, and where in the
/// catalog that ends.
fn mark_of_blob(blob: &[u8]) -> Option<(Mark, usize)> {
    let mut r = Reader::new(blob);
    r.u32()?;
    let (entries, len) = (r.u64()?, r.u64()?);
    let mut head = [0u8; 32];
    for b in &mut head {
        *b = r.u8()?;
    }
    let n = r.u32()? as usize;
    let hint = (0..n).map(|_| r.u8()).collect::<Option<Vec<u8>>>()?;
    Some((Mark { entries, len, head, hint }, 4 + 8 + 8 + 32 + 4 + n))
}

/// The same catalog for a log whose bytes lie elsewhere: only the hint differs.
pub(crate) fn hinted(blob: &[u8], hint: &[u8]) -> Option<(Mark, Vec<u8>)> {
    let (mark, end) = mark_of_blob(blob)?;
    let mut out = blob[..4 + 8 + 8 + 32].to_vec();
    out.extend((hint.len() as u32).to_le_bytes());
    out.extend(hint);
    out.extend(&blob[end..]);
    Some((Mark { hint: hint.to_vec(), ..mark }, out))
}

/// Every sorted map as it was when a checkpoint began, and what else it writes.
struct Saved {
    rows: Arc<crate::bulk::Rows>,
    /// Where rows with bulk rules lie, as `Rows::save` takes it.
    ranges: Vec<(Key, Key)>,
    kept: Arc<Layered<(u32, Key), Tally>>,
    refs: Arc<Layered<(u32, u64), u64>>,
    /// By the names of their runs.
    ids: Vec<(String, Arc<Layered<u64, Key>>)>,
    #[allow(clippy::type_complexity)]
    indexes: Vec<(String, Arc<Layered<(Entry, u64), ()>>)>,
    blob: Vec<u8>,
    transactions: u64,
    entries: u64,
}

impl Saved {
    fn save(&self, w: &mut PageWriter) -> std::io::Result<()> {
        self.rows.save(w, &self.ranges)?;
        w.run("kept", &self.kept)?;
        w.run("refs", &self.refs)?;
        self.ids.iter().try_for_each(|(n, m)| w.run(n, m))?;
        self.indexes.iter().try_for_each(|(n, m)| w.run(n, m))
    }
}

/// A checkpoint that has begun: writing it needs nothing of the database.
pub struct SaveJob {
    saved: Arc<Saved>,
    /// What must be safe on disk before pages that hold it are.
    log: Option<(Arc<crate::log::Group>, u64)>,
    w: Option<PageWriter>,
    cache: usize,
    t0: std::time::Instant,
    held_ms: f64,
    done: Option<std::io::Result<(Opened, pages::Written)>>,
}

impl SaveJob {
    pub fn write(&mut self) {
        let mut w = self.w.take().expect("a checkpoint is written once");
        // A block found damaged stops whoever read it: here that is a
        // checkpoint that failed, and the database must hear of it.
        let run = std::panic::AssertUnwindSafe(|| match self.saved.save(&mut w) {
            // Pages must never get ahead of the log on disk: with group commit,
            // what the mark names may be written but not yet synced.
            Ok(()) => match self.log.as_ref().map_or(Ok(()), |(g, upto)| g.wait(*upto)) {
                Ok(()) => w.commit(&self.saved.blob, self.cache),
                Err(e) => {
                    w.abandon();
                    Err(e)
                }
            },
            Err(e) => {
                w.abandon();
                Err(e)
            }
        });
        self.done = Some(std::panic::catch_unwind(run).unwrap_or_else(|_| Err(std::io::Error::other("a block of the page file couldn't be read"))));
    }
}

fn io_err(e: std::io::Error) -> Error {
    Error::Log(LogError::Io(e))
}

impl Db {
    /// A database that lives in memory only.
    pub fn in_memory() -> Db {
        Db { st: State::default(), log: None, txns: Default::default(), cur: 0, waits: Default::default(), wants: Default::default(), same: Vec::new(), adds_on: true, past_on: true, spare: Default::default(), litter: None, paging: None, file: None, saved: None, writing: false, writer: None, note: None, replayed: 0, loose: false, zero_is_next: false, size_limit: None, time_limit: None, vars: HashMap::new(), last_ids: Default::default(), ends: 0, plans: Default::default(), keeping: true, bulk_on: true, reports: Default::default(), set_apart: 0, save_waits: None, rows_turn: Default::default(), read_only: false, asked: false, batches_on: true, batched: 0, made_id: None }
    }

    pub fn open(path: &std::path::Path, flush: Flush) -> R<(Db, Recovery)> {
        let disk = Disk::open(path, flush).map_err(|e| Error::Log(LogError::Io(e)))?;
        Db::open_on(Box::new(disk))
    }

    /// Open on any medium, replaying every transaction in its log.
    pub fn open_on(medium: Box<dyn Medium + Send>) -> R<(Db, Recovery)> {
        let (log, bodies, rec) = Log::open(medium).map_err(Error::Log)?;
        let mut st = State::default();
        for (n, body) in bodies.iter().enumerate() {
            let ops = decode_ops(body).ok_or_else(|| Error::Refused(format!("transaction {} in the log can't be read by this engine", n + 1)))?;
            for op in &ops {
                st.apply(op).map_err(|e| Error::Refused(format!("transaction {} in the log doesn't apply: {e}", n + 1)))?;
            }
        }
        let replayed = bodies.len() as u64;
        Ok((Db { st, log: Some(DbLog::new(log)), txns: Default::default(), cur: 0, waits: Default::default(), wants: Default::default(), same: Vec::new(), adds_on: true, past_on: true, spare: Default::default(), litter: None, paging: None, file: None, saved: None, writing: false, writer: None, note: None, replayed, loose: false, zero_is_next: false, size_limit: None, time_limit: None, vars: HashMap::new(), last_ids: Default::default(), ends: 0, plans: Default::default(), keeping: true, bulk_on: true, reports: Default::default(), set_apart: 0, save_waits: None, rows_turn: Default::default(), read_only: false, asked: false, batches_on: true, batched: 0, made_id: None }, rec))
    }

    /// Open with a page file: read the state from the last checkpoint and
    /// replay only the log after it. `medium` makes the log's medium, given
    /// the checkpoint's hint for finding its place (a sealed log needs it),
    /// or None to read the log from the start. A page file that can't be
    /// used is set aside, and the base or else the whole log is
    /// used; `note` says so. A log that ends before the checkpoint, or
    /// doesn't hold its hash, is an error.
    pub fn open_paged(paging: Paging, medium: impl Fn(Option<&[u8]>) -> std::io::Result<Box<dyn Medium + Send>>) -> R<(Db, Recovery)> {
        let mut new = paging.path.as_os_str().to_owned();
        new.push(".new");
        let new = PathBuf::from(new);
        let _ = std::fs::remove_file(&new);
        let base = paging.base.clone().filter(|b| b.exists());
        // The log it needs may be deleted, if it is older than the base.
        let lost = |e: &Error| matches!(e, Error::Log(LogError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound);
        let from_pages = |note: &mut Option<String>| -> R<Option<(Db, Recovery)>> {
            let bad = match Opened::open(&paging.path, &paging.keys, paging.cache, paging.check) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => e.to_string(),
                Ok(mut o) => match State::load(&mut o) {
                    Ok((st, mark)) => match Db::go_on(paging.clone(), st, &mark, o.file, |h| medium(Some(h))) {
                        Err(e) if lost(&e) && base.is_some() => e.to_string(),
                        r => return r.map(Some),
                    },
                    Err(e) => e,
                },
            };
            *note = Some(set_aside(&paging.path, &bad));
            Ok(None)
        };
        let mut note = None;
        if let Some(r) = from_pages(&mut note)? {
            return Ok(r);
        }
        let mut why = String::new();
        if let Some(b) = &base {
            // A copy: the base itself is never written to.
            let copied = || -> std::io::Result<()> {
                std::fs::copy(b, &new)?;
                std::fs::File::open(&new)?.sync_all()?;
                std::fs::rename(&new, &paging.path)
            };
            copied().map_err(io_err)?;
            let mut unfit = None;
            if let Some((mut db, rec)) = from_pages(&mut unfit)? {
                db.note = Some(match note {
                    Some(n) => format!("{n}. Not the whole log: {} and what came after it", b.display()),
                    None => format!("there was no page file: opened from {} and the log after it", b.display()),
                });
                return Ok((db, rec));
            }
            why = format!("; {} can't be used either: {}", b.display(), unfit.unwrap_or_default());
        }
        let (mut db, rec) = match medium(None).map_err(io_err).and_then(Db::open_on) {
            Err(e) if base.is_some() => return Err(Error::Refused(format!("{e}{why}. Put a backup back"))),
            r => r?,
        };
        db.paging = Some(paging);
        db.note = note;
        Ok((db, rec))
    }

    /// Open from exactly this page file, or not at all: it is left as it is.
    pub(crate) fn open_with(paging: Paging, medium: impl FnOnce(&[u8]) -> std::io::Result<Box<dyn Medium + Send>>) -> R<(Db, Recovery)> {
        let mut o = Opened::open(&paging.path, &paging.keys, paging.cache, paging.check).map_err(io_err)?;
        let (st, mark) = State::load(&mut o).map_err(|e| io_err(std::io::Error::other(e)))?;
        Db::go_on(paging, st, &mark, o.file, medium)
    }

    /// From a page file's state, with the log after it.
    fn go_on(paging: Paging, mut st: State, mark: &Mark, file: Arc<pages::PageFile>, medium: impl FnOnce(&[u8]) -> std::io::Result<Box<dyn Medium + Send>>) -> R<(Db, Recovery)> {
        let m = medium(&mark.hint).map_err(io_err)?;
        let (log, bodies, rec) = Log::open_at(m, mark).map_err(Error::Log)?;
        for (n, body) in bodies.iter().enumerate() {
            let at = mark.entries + n as u64 + 1;
            let ops = decode_ops(body).ok_or_else(|| Error::Refused(format!("transaction {at} in the log can't be read by this engine")))?;
            for op in &ops {
                st.apply(op).map_err(|e| Error::Refused(format!("transaction {at} in the log doesn't apply: {e}")))?;
            }
        }
        let replayed = bodies.len() as u64;
        Ok((Db { st, log: Some(DbLog::new(log)), txns: Default::default(), cur: 0, waits: Default::default(), wants: Default::default(), same: Vec::new(), adds_on: true, past_on: true, spare: Default::default(), litter: None, paging: Some(paging), file: Some(file), saved: None, writing: false, writer: None, note: None, replayed, loose: false, zero_is_next: false, size_limit: None, time_limit: None, vars: HashMap::new(), last_ids: Default::default(), ends: 0, plans: Default::default(), keeping: true, bulk_on: true, reports: Default::default(), set_apart: 0, save_waits: None, rows_turn: Default::default(), read_only: false, asked: false, batches_on: true, batched: 0, made_id: None }, rec))
    }

    /// The place in the log a page file is of.
    pub(crate) fn mark_in(path: &std::path::Path, keys: &pages::Keys, check: u64) -> std::io::Result<Mark> {
        mark_of_blob(&Opened::open(path, keys, 0, check)?.tail).map(|x| x.0).ok_or_else(|| std::io::Error::other("the page file's catalog can't be read"))
    }

    /// The rows of a page file alone, to look at.
    pub(crate) fn in_pages(path: &std::path::Path, keys: &pages::Keys) -> std::io::Result<Db> {
        let mut o = Opened::open(path, keys, 64 << 20, 0)?;
        let st = State::load(&mut o).map_err(std::io::Error::other)?.0;
        Ok(Db { st, ..Db::in_memory() })
    }

    /// Whether `o`, saved from memory, has what `self`, replayed from the log,
    /// has: the same tables with the same rows. Its next ids may be higher:
    /// the log doesn't know of ids given out and taken back.
    pub(crate) fn same_as(&self, o: &Db) -> bool {
        let next = |d: &Db, t: &Table| d.st.next_id.get(&t.tag).copied();
        self.st.tables.iter().count() == o.st.tables.iter().count()
            && self.st.tables.iter().all(|(n, t)| o.st.tables.get(n) == Some(t) && next(self, t) <= next(o, t))
            && self.st.rows.len() == o.st.rows.len()
            && self.st.rows.iter().eq(o.st.rows.iter())
    }

    /// Save the state to the page file, so a restart replays only the log
    /// written after now. Only the blocks that changed are written, into free
    /// pages of the file in use or at its end. A fresh file is written when
    /// there is none in use, or when it is small and mostly free pages.
    pub fn checkpoint(&mut self) -> R<Checkpointed> {
        self.checkpoint_as(self.fresh_due())
    }

    /// Whether the next checkpoint writes a fresh file.
    fn fresh_due(&self) -> bool {
        self.file.as_ref().is_none_or(|f| {
            let (live, dead) = f.pages();
            dead > live && live < pages::SMALL
        })
    }

    /// A checkpoint that writes a fresh page file whatever the file in use
    /// holds: for checks.
    #[doc(hidden)]
    pub fn checkpoint_fresh(&mut self) -> R<Checkpointed> {
        self.checkpoint_as(true)
    }

    fn checkpoint_as(&mut self, fresh: bool) -> R<Checkpointed> {
        loop {
            // One that failed is written first, as it was: then what came after it.
            let again = self.saved.is_some();
            let mut job = self.begin_checkpoint_as(fresh)?;
            job.write();
            let c = self.finish_checkpoint(&mut job)?;
            if !again {
                return Ok(c);
            }
        }
    }

    /// The first part of a checkpoint: put what there is aside, in no time to
    /// speak of. The database goes on, and `SaveJob::write` needs none of it.
    /// `finish_checkpoint` must follow, whatever came of the writing.
    #[doc(hidden)]
    pub fn begin_checkpoint(&mut self) -> R<SaveJob> {
        self.begin_checkpoint_as(self.fresh_due())
    }

    fn begin_checkpoint_as(&mut self, fresh: bool) -> R<SaveJob> {
        if !self.txns.is_empty() {
            return refuse("a checkpoint waits for the open transaction: COMMIT or ROLLBACK it first");
        }
        if self.writing {
            return refuse("a checkpoint is being written: wait for it");
        }
        // It would give out again blocks that a report still reads.
        if self.reporting() {
            return refuse("a report is running: a checkpoint waits for it");
        }
        self.st.fold(usize::MAX);
        let Some(paging) = self.paging.clone() else { return refuse("this database keeps no pages: it was opened without a page file") };
        let Some(log) = &self.log else { return refuse("a database in memory only has nothing to checkpoint") };
        let t0 = std::time::Instant::now();
        // Not while one that failed is tried again: it is of an earlier place,
        // which the new part wouldn't have.
        let cut = if self.saved.is_none() { log.cut(paging.part) } else { Ok(false) };
        if let Err(e) = cut {
            eprintln!("beenga: the log wasn't cut: {e}");
            self.note = Some(format!("the log wasn't cut: {e}"));
        }
        let (mark, log) = log.log().map(|l| (l.mark(), l.unsynced())).map_err(io_err)?;
        let mut w = match (&self.file, fresh) {
            (Some(f), false) => PageWriter::extend(f),
            _ => PageWriter::create(&paging.path, &paging.keys),
        }
        .map_err(io_err)?;
        w.warm(paging.cache);
        let saved = match &self.saved {
            Some(s) => s.clone(),
            None => Arc::new(self.st.freeze(&mark)),
        };
        self.saved = Some(saved.clone());
        self.writing = true;
        self.asked = false;
        Ok(SaveJob { saved, log, w: Some(w), cache: paging.cache, t0, held_ms: t0.elapsed().as_secs_f64() * 1000.0, done: None })
    }

    /// The last part: go on from what was written. If writing failed, what was
    /// put aside stays there, and the next checkpoint tries it again.
    #[doc(hidden)]
    pub fn finish_checkpoint(&mut self, job: &mut SaveJob) -> R<Checkpointed> {
        let t = std::time::Instant::now();
        self.writing = false;
        let (mut o, written) = job.done.take().expect("a checkpoint is written before it is finished").map_err(io_err)?;
        let undo = self.txns.values_mut().flat_map(|t| t.undo.iter_mut());
        self.st.land(&job.saved, &mut o, undo).expect("a page file just written has the runs written to it");
        self.saved = None;
        let bytes = o.file.size();
        let (live_pages, dead_pages) = o.file.pages();
        self.file = Some(o.file);
        let held_ms = job.held_ms + t.elapsed().as_secs_f64() * 1000.0;
        Ok(Checkpointed { transactions: job.saved.transactions, bytes, entries: job.saved.entries, ms: job.t0.elapsed().as_secs_f64() * 1000.0, held_ms, written, live_pages, dead_pages })
    }

    /// `begin_checkpoint` for a connection that asked for one: it waits for the
    /// others' open transactions, and for a checkpoint being written (nobody).
    pub fn begin_checkpoint_for(&mut self, conn: Conn) -> R<SaveJob> {
        if self.writing || self.reporting() {
            self.save_waits = Some(conn);
            return Err(Error::Blocked(Vec::new()));
        }
        if !self.txns.is_empty() && !self.txns.contains_key(&conn) {
            let mut on: Vec<Conn> = self.txns.keys().copied().collect();
            on.sort_unstable();
            return Err(self.blocked(conn, on));
        }
        self.begin_checkpoint()
    }

    /// Whether a checkpoint is being written.
    pub fn checkpoint_running(&self) -> bool {
        self.writing
    }

    /// Have whoever serves the database write its automatic checkpoints:
    /// `f` gets each once it has begun, and must see that it is written and
    /// finished. Without this they are written where the change was made.
    pub fn write_checkpoints_by(&mut self, f: impl Fn(SaveJob) + Send + Sync + 'static) {
        self.writer = Some(Arc::new(f));
    }

    /// Why the page file wasn't used when the database was opened, if it wasn't.
    pub fn page_note(&self) -> Option<&str> {
        self.note.as_deref()
    }

    /// Transactions replayed from the log when the database was opened.
    pub fn replayed(&self) -> u64 {
        self.replayed
    }

    /// How the cache of blocks read from pages has done.
    pub fn cache_use(&self) -> Option<pages::CacheUse> {
        self.file.as_ref().map(|f| f.cache_use())
    }

    /// Empty the cache of blocks: for checks that time reads from disk.
    #[doc(hidden)]
    pub fn drop_cache(&self) {
        if let Some(f) = &self.file {
            f.drop_cache();
        }
    }

    /// Entries changed in memory since the last checkpoint.
    pub fn changed(&self) -> u64 {
        self.st.changed()
    }

    /// The transactions in the log, from the first, for a follower to be
    /// sent. None without group commit, or for a log not kept in a file.
    pub fn feed(&self) -> Option<crate::follow::Feed> {
        self.log.as_ref()?.feed(None)
    }

    /// The same, from the place of the base on, if there is one.
    pub fn feed_after_base(&self) -> std::io::Result<Option<crate::follow::Feed>> {
        let Some(log) = &self.log else { return Ok(None) };
        let mark = match self.base_file() {
            Some((p, keys)) => match Db::mark_in(&p, &keys, 0) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                r => Some(r?),
            },
            None => None,
        };
        Ok(log.feed(mark.as_ref()))
    }

    /// Where a base of this database is, if there is one, and what opens it.
    pub(crate) fn base_file(&self) -> Option<(PathBuf, pages::Keys)> {
        let p = self.paging.as_ref()?;
        Some((p.base.clone()?, p.keys.clone()))
    }

    /// Take no changes but those of the database it follows.
    pub fn set_read_only(&mut self, on: bool) {
        self.read_only = on;
    }
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Take the next transactions of the database this one follows: each is
    /// applied, and written to this one's own log. `head` is the hash the
    /// other has after them. All are taken, or none and the database is as it was.
    pub fn take_sent(&mut self, bodies: &[Vec<u8>], head: &[u8; 32]) -> R<()> {
        if !self.txns.is_empty() {
            return refuse("a transaction is open here, and a database that follows another has none of its own");
        }
        let Some(log) = &self.log else { return refuse("a database in memory only can't follow another") };
        let now = log.log().map_err(io_err)?.head().1;
        if crate::follow::head_after(&now, bodies) != *head {
            return refuse("these aren't the transactions that come next: this database and the one it follows went different ways");
        }
        let mut undo = Vec::new();
        for (n, body) in bodies.iter().enumerate() {
            let done = match decode_ops(body) {
                Some(ops) => ops.iter().try_for_each(|op| self.st.apply(op).map(|u| undo.push(u))),
                None => Err("this engine can't read it: it may be older than the other".into()),
            };
            if let Err(e) = done {
                self.st.undo_all(undo);
                return refuse(format!("transaction {} of {} sent doesn't apply: {e}", n + 1, bodies.len()));
            }
        }
        for body in bodies {
            // From here the log and the rows may differ: nothing more is taken.
            log.commit(body.clone()).map_err(Error::Log)?;
        }
        self.ends += 1;
        self.maybe_checkpoint();
        Ok(())
    }

    /// An automatic checkpoint is due, and nothing but open transactions stops it.
    pub(crate) fn checkpoint_due(&self) -> bool {
        let every = self.paging.as_ref().map_or(0, |p| p.every);
        every > 0 && !self.writing && !self.reporting() && (self.asked || self.st.changed() >= every)
    }

    /// Ask for a checkpoint that cuts the log, however few rows changed, if
    /// the log is long enough to be cut. It is made as an automatic one is,
    /// once no transaction is open.
    pub fn ask_checkpoint(&mut self) {
        let part = self.paging.as_ref().filter(|p| p.every > 0).map_or(0, |p| p.part);
        if part > 0 && self.log.as_ref().is_some_and(|l| l.part() >= part) {
            self.asked = true;
            self.look();
        }
    }

    fn maybe_checkpoint(&mut self) {
        if self.txns.is_empty() && self.checkpoint_due() {
            let done = match self.writer.clone() {
                Some(w) => self.begin_checkpoint().map(|job| w(job)),
                None => self.checkpoint().map(|_| ()),
            };
            if let Err(e) = done {
                eprintln!("beenga: an automatic checkpoint failed: {e}");
                self.note = Some(format!("an automatic checkpoint failed: {e}"));
            }
        }
    }

    /// Write a question to the log at once, apart from any open transaction,
    /// and keep it. Gives its number.
    pub fn record_question(&mut self, q: Question) -> R<u64> {
        if self.read_only {
            return refuse("this database follows another and takes no changes of its own");
        }
        let op = Op::Asked(q);
        if let Some(log) = &self.log {
            log.commit(encode_ops(std::slice::from_ref(&op))).map_err(Error::Log)?;
        }
        self.st.apply(&op).map_err(Error::Refused)?;
        Ok(self.st.questions.len() as u64)
    }

    /// The questions asked so far, the first being number 1.
    pub fn questions(&self) -> &[Question] {
        &self.st.questions
    }

    /// The most stored rows a query can read, worked out before it runs, as
    /// EXPLAIN gives it.
    pub fn bound(&self, q: &crate::sql::Query) -> R<u64> {
        query::bound(&self.st, q)
    }

    pub fn into_medium(self) -> Option<Box<dyn Medium + Send>> {
        self.log?.into_medium()
    }

    /// Whether connection 0, the one `run` and `execute` use, has a transaction open.
    pub fn in_transaction(&self) -> bool {
        self.txns.contains_key(&0)
    }

    /// Whether this connection has a transaction open.
    pub fn in_transaction_of(&self, conn: Conn) -> bool {
        self.txns.contains_key(&conn)
    }

    /// How many transactions are open.
    pub fn open_transactions(&self) -> usize {
        self.txns.len()
    }

    pub fn table(&self, name: &str) -> Option<&Table> {
        self.st.tables.get(name).map(|t| &**t)
    }

    /// The bytes of stored rows as counted for the size limit, and the
    /// limit. No count is kept in a database with no limit.
    pub fn usage(&self) -> (Option<u64>, Option<u64>) {
        (self.data_bytes(), self.size_limit)
    }

    /// Refuse writes that would take the stored rows past `bytes`, or no
    /// limit. Setting one counts what is stored now, once.
    pub fn set_size_limit(&mut self, bytes: Option<u64>) {
        self.size_limit = bytes;
        if bytes.is_some() && self.st.bytes.is_none() {
            let total: i64 = self.st.rows.iter().map(|(k, r)| row_bytes(&k, &r)).sum();
            self.st.bytes = Some(Stored::new(total));
        }
    }

    /// The bytes of every stored row, counted again now: what `data_bytes`
    /// keeps up to date as rows change.
    pub fn count_bytes(&self) -> u64 {
        self.st.rows.iter().map(|(k, r)| row_bytes(&k, &r)).sum::<i64>().max(0) as u64
    }

    /// About how many bytes the stored rows take, once a size limit is set.
    pub fn data_bytes(&self) -> Option<u64> {
        self.st.bytes.as_ref().map(|b| b.now().max(0) as u64)
    }

    /// Stop any statement that runs longer than this, or no limit.
    /// The name DATABASE() gives (`beenga` until set).
    pub fn set_name(&mut self, name: &str) {
        self.st.name = Some(name.to_string());
    }

    pub fn time_limit(&self) -> Option<std::time::Duration> {
        self.time_limit
    }

    pub fn set_time_limit(&mut self, limit: Option<std::time::Duration>) {
        self.time_limit = limit;
    }

    /// Group commit: from now on a commit only writes its log entry, and the
    /// caller waits on the group, outside any lock, before saying it is done.
    /// None for a database in memory or one that doesn't sync.
    pub fn group_commit(&mut self) -> Option<Arc<crate::log::Group>> {
        self.log.as_mut()?.group()
    }

    /// The id the next row put in a table without one will get.
    pub fn next_id(&self, table: &str) -> Option<u64> {
        let t = self.st.tables.get(table)?;
        self.st.next_id.get(&t.tag).copied()
    }

    /// Each column of a table and its COLUMN_KEY, as SHOW COLUMNS gives them.
    pub fn column_keys(&self, table: &str) -> Vec<(String, &'static str)> {
        let Some(tb) = self.st.tables.get(table) else { return Vec::new() };
        let above = chain(&self.st.tables, tb).len();
        let indexes = self.st.indexes.get(&tb.tag).map(|v| &v[..]).unwrap_or(&[]);
        visible(&self.st.tables, tb).iter().map(|v| (v.shown.clone(), column_key(v, above, indexes, tb.own_id()))).collect()
    }

    /// MySQL's `information_schema` for this database, as a small database
    /// of its own a query can run on. `schemas` are the databases there are;
    /// tables `may_read` says no to are left out. Each table here also has
    /// the `id` every table gets, which MySQL's don't.
    pub fn information_schema(&self, schema: &str, schemas: &[String], may_read: &dyn Fn(&str) -> bool) -> R<Db> {
        use crate::port::literal;
        let mut out = Db::in_memory();
        out.set_name(schema);
        let mut rows: BTreeMap<&str, Vec<Vec<Value>>> = BTreeMap::new();
        for (name, cols) in INFO_TABLES {
            let defs: Vec<String> = cols.split_whitespace().map(|c| if let Some(n) = c.strip_prefix('#') { format!("`{n}` BIGINT") } else { format!("`{c}` TEXT") }).collect();
            out.execute(&format!("CREATE TABLE {name} ({})", defs.join(", ")))?;
            rows.insert(name, Vec::new());
        }
        let t = |s: &str| Value::Text(s.to_string());
        let n = |v: i64| Value::Int(v);
        let utf = || [t("utf8mb4"), t("utf8mb4_bin")];
        for s in schemas {
            rows.get_mut("schemata").unwrap().push(vec![t("def"), t(s), t("utf8mb4"), t("utf8mb4_bin"), Value::Null, t("NO")]);
        }
        let sch = || t(schema);
        for tb in self.st.tables.values().filter(|x| may_read(&x.name)) {
            let tn = || t(&tb.name);
            let ids = self.st.ids.get(&tb.tag).map_or(0, |m| m.len() as i64);
            rows.get_mut("tables").unwrap().push(vec![
                t("def"), sch(), tn(), t("BASE TABLE"), t("beenga"), n(10), t("Dynamic"), n(ids), Value::Null,
                self.next_id(&tb.name).map_or(Value::Null, |v| n(v as i64)), Value::Null, Value::Null, t("utf8mb4_bin"), t(""), t(tb.comment.as_deref().unwrap_or("")),
            ]);
            let vis_kept = self.st.tables.meta(tb);
            let vis = &vis_kept.vis;
            let above_kept = self.st.tables.meta(tb);
            let above = &above_kept.chain;
            let indexes = self.st.indexes.get(&tb.tag).map(|v| &v[..]).unwrap_or(&[]);
            for (pos, v) in column_order(tb, &vis).into_iter().map(|i| &vis[i]).enumerate() {
                let col = match v.src {
                    Src::Col(j) => Some(&tb.columns[j - tb.also.len()]),
                    _ => None,
                };
                let key = column_key(v, above.len(), indexes, tb.own_id());
                let sql = v.ty.sql_name().to_lowercase();
                let (data, column_type) = match v.ty {
                    Type::Bool => ("tinyint".to_string(), "tinyint(1)".to_string()),
                    Type::Enum(_) => ("enum".to_string(), format!("enum{}", &v.ty.sql_name()[4..])),
                    _ => (sql.split(['(', ' ']).next().unwrap().to_string(), sql.clone()),
                };
                let (chars, octets) = match v.ty {
                    Type::Text { max: Some(m) } => (n(m as i64), n(m as i64 * 4)),
                    Type::Text { max: None } => (n(65535), n(65535)),
                    Type::Enum(ref l) => {
                        let most = l.iter().map(|v| v.chars().count()).max().unwrap_or(0) as i64;
                        (n(most), n(most * 4))
                    }
                    _ => (Value::Null, Value::Null),
                };
                let (prec, scale) = match v.ty {
                    Type::Int { bits, unsigned } => (n(match (bits, unsigned) { (8, _) => 3, (16, _) => 5, (32, _) => 10, (_, false) => 19, _ => 20 }), n(0)),
                    Type::Bool => (n(3), n(0)),
                    Type::Decimal { p, s } => (n(p as i64), n(s as i64)),
                    Type::Double => (n(22), Value::Null),
                    _ => (Value::Null, Value::Null),
                };
                let text = matches!(v.ty, Type::Text { .. } | Type::Enum(_));
                let extra = match (v.src, col.and_then(|c| c.generated.as_ref()), col.and_then(|c| c.on_update), col.and_then(|c| c.now)) {
                    (Src::Id, ..) => "auto_increment".to_string(),
                    (_, Some(_), ..) => "STORED GENERATED".to_string(),
                    (_, _, Some(f), Some(_)) => format!("DEFAULT_GENERATED on update {}", now_text(f)),
                    (_, _, Some(f), None) => format!("on update {}", now_text(f)),
                    (_, _, None, Some(_)) => "DEFAULT_GENERATED".to_string(),
                    _ => String::new(),
                };
                rows.get_mut("columns").unwrap().push(vec![
                    t("def"), sch(), tn(), t(&v.shown), n(pos as i64 + 1),
                    match col.and_then(|c| c.now) {
                        Some(f) => t(&now_text(f)),
                        None => col.and_then(|c| c.default.as_ref()).filter(|d| !d.is_null()).map_or(Value::Null, |d| t(&d.to_string())),
                    },
                    t(if v.nullable { "YES" } else { "NO" }), t(&data), chars, octets, prec, scale,
                    if v.ty == Type::Timestamp { n(6) } else { Value::Null },
                    if text { utf()[0].clone() } else { Value::Null }, if text { utf()[1].clone() } else { Value::Null },
                    t(&column_type), t(key), t(&extra), t("select,insert,update,references"),
                    t(col.and_then(|c| c.comment.as_deref()).unwrap_or("")), t(col.and_then(|c| c.generated.as_deref()).unwrap_or("")),
                ]);
            }
            // Indexes: the id's, then each in the order made, a row per column.
            let mut stat = |unique: bool, name: &str, seq: usize, col: &str, card: usize| {
                let nullable = vis.iter().find(|v| v.name == col).is_some_and(|v| v.nullable);
                rows.get_mut("statistics").unwrap().push(vec![
                    t("def"), sch(), tn(), n(!unique as i64), sch(), t(name), n(seq as i64), t(tb.show(col)), t("A"), n(card as i64),
                    Value::Null, t(if nullable { "YES" } else { "" }), t("BTREE"), t(""), t(""), t("YES"),
                ]);
            };
            if !tb.own_id() {
                stat(true, "PRIMARY", 1, tb.row_name(), ids as usize);
            }
            for ix in indexes {
                for (i, c) in ix.cols.iter().enumerate() {
                    stat(ix.unique, shown_index(tb, &ix.name), i + 1, c, ix.distinct());
                }
            }
            // Constraints: the primary key, unique indexes, links, checks.
            let mut cons = |name: &str, kind: &str| rows.get_mut("table_constraints").unwrap().push(vec![t("def"), sch(), t(name), sch(), tn(), t(kind), t("YES")]);
            if !tb.own_id() {
                cons("PRIMARY", "PRIMARY KEY");
            }
            for ix in indexes.iter().filter(|i| i.unique) {
                let n = shown_index(tb, &ix.name);
                cons(n, if n == "PRIMARY" { "PRIMARY KEY" } else { "UNIQUE" });
            }
            let links = tb.links();
            for l in &links {
                cons(&l.name, "FOREIGN KEY");
            }
            for c in &tb.checks {
                cons(&c.name, "CHECK");
            }
            for c in &tb.checks {
                rows.get_mut("check_constraints").unwrap().push(vec![t("def"), sch(), t(&c.name), t(&c.sql)]);
            }
            let mut usage = |cname: &str, col: &str, pos: usize, to: Option<&crate::catalog::Link>| {
                rows.get_mut("key_column_usage").unwrap().push(vec![
                    t("def"), sch(), t(cname), t("def"), sch(), tn(), t(tb.show(col)), n(pos as i64),
                    if to.is_some() { n(1) } else { Value::Null },
                    to.map_or(Value::Null, |_| sch()), to.map_or(Value::Null, |l| t(&l.to)),
                    // An owner or a link names the row by its number, whatever that table calls it.
                    to.map_or(Value::Null, |l| t(match self.st.tables.get(&l.to) {
                        Some(x) if l.kind != crate::catalog::LinkKind::Key => x.show(x.row_name()),
                        _ => &l.to_col,
                    })),
                ]);
            };
            if !tb.own_id() {
                usage("PRIMARY", tb.row_name(), 1, None);
            }
            for ix in indexes.iter().filter(|i| i.unique) {
                for (i, c) in ix.cols.iter().enumerate() {
                    usage(shown_index(tb, &ix.name), c, i + 1, None);
                }
            }
            for l in &links {
                usage(&l.name, &l.col, 1, Some(l));
            }
            for l in &links {
                rows.get_mut("referential_constraints").unwrap().push(vec![
                    t("def"), sch(), t(&l.name), t("def"), sch(), t("PRIMARY"), t("NONE"), t("RESTRICT"), t(l.on_delete.sql()), tn(), t(&l.to),
                ]);
            }
        }
        for (name, cols) in INFO_TABLES {
            let list = &rows[name];
            let names: Vec<String> = cols.split_whitespace().map(|c| format!("`{}`", c.trim_start_matches('#'))).collect();
            for chunk in list.chunks(200) {
                let vals: Vec<String> = chunk.iter().map(|r| format!("({})", r.iter().map(literal).collect::<Vec<_>>().join(", "))).collect();
                out.execute(&format!("INSERT INTO {name} ({}) VALUES {}", names.join(", "), vals.join(", ")))?;
            }
        }
        Ok(out)
    }

    /// A table's indexes made by CREATE INDEX or in CREATE TABLE, as (name,
    /// columns, unique), oldest first. Those an ALSO column gets by itself
    /// are left out: CREATE TABLE makes them again.
    pub fn index_defs(&self, table: &str) -> Vec<(String, Vec<String>, bool)> {
        let Some(t) = self.st.tables.get(table) else { return Vec::new() };
        self.st.indexes.get(&t.tag).into_iter().flatten().filter(|i| !i.implicit).map(|i| (i.name.clone(), i.cols.clone(), i.unique)).collect()
    }

    /// How many tables there are, and rows in all of them.
    pub fn count_all(&self) -> (u64, u64) {
        (self.st.tables.iter().count() as u64, self.st.tables.iter().map(|(_, t)| self.st.ids.get(&t.tag).map_or(0, |m| m.len())).sum())
    }

    pub fn tables(&self) -> impl Iterator<Item = &Table> {
        self.st.tables.values().map(|t| &**t)
    }

    /// Every row as (table, id), in the order rows are stored. For tests: it
    /// shows that an owner sits next to everything it owns.
    #[doc(hidden)]
    pub fn stored_order(&self) -> Vec<(String, u64)> {
        self.st.rows.keys().map(|k| (self.st.table_of_tag(k.last().unwrap().0).unwrap().name.clone(), k.last().unwrap().1)).collect()
    }

    /// Answer queries from rows only (false), or from kept totals where
    /// they can (true, the default). For checks that compare the two.
    #[doc(hidden)]
    pub fn set_kept(&mut self, on: bool) {
        self.st.kept_off = !on;
    }

    /// Run one SELECT, and say how many of its parts were answered from
    /// kept totals or a top list. For checks.
    #[doc(hidden)]
    pub fn select_counting(&self, sql: &str) -> R<(Vec<Vec<Value>>, u64)> {
        let mut stmts = parse(sql).map_err(Error::Parse)?;
        match (stmts.len(), stmts.pop()) {
            (1, Some(Stmt::Select(q))) => query::run_counting(&self.st, &q).map(|(_, r, n)| (r, n)),
            _ => refuse("expected one SELECT"),
        }
    }

    /// Work every kept total and top list out again from the rows, and say
    /// where the kept ones differ. For checks.
    #[doc(hidden)]
    pub fn check_kept(&self) -> Result<(), String> {
        let mut fresh = State { tables: self.st.tables.clone(), by_tag: self.st.by_tag.clone(), ..Default::default() };
        for (k, row) in self.st.rows.iter() {
            fresh.tally(k.last().unwrap().0, &k, &row, true);
        }
        if fresh.kept != self.st.kept {
            let first = fresh
                .kept
                .iter()
                .find(|(k, v)| self.st.kept.get(k).as_deref() != Some(v))
                .map(|(k, v)| format!("{k:?} is {v:?}, kept {:?}", self.st.kept.get(&k)))
                .or_else(|| self.st.kept.iter().find(|(k, _)| !fresh.kept.contains_key(k)).map(|(k, v)| format!("{k:?} kept as {v:?} but has no rows")))
                .unwrap_or_default();
            return Err(format!("kept totals differ from the rows ({} worked out, {} kept); first difference: {first}", fresh.kept.len(), self.st.kept.len()));
        }
        for tp in self.st.tops.iter().filter(|t| !t.broken) {
            let again = fresh.build_top(&tp.name, &tp.on, &tp.child, tp.col.as_deref(), tp.within.as_deref())?;
            if again.broken != tp.broken || again.set != tp.set {
                return Err(format!("top list {} differs from the totals: {} entries worked out, {} kept", tp.name, again.set.len(), tp.set.len()));
            }
        }
        Ok(())
    }

    /// For checks of the checks: change one kept total by one.
    #[doc(hidden)]
    pub fn plant_kept_error(&mut self) {
        let first = self.st.kept.keys().next().map(|k| k.into_owned());
        if let Some(k) = first {
            self.st.kept.update(&k, || unreachable!(), |t| t.rows += 1);
        }
    }

    /// How many transactions the log holds, and its last hash.
    pub fn head(&self) -> Option<(u64, [u8; 32])> {
        self.log.as_ref().and_then(|l| l.log().ok()).map(|l| l.head())
    }

    /// Run exactly one statement.
    pub fn execute(&mut self, sql: &str) -> R<Output> {
        if let Some(sh) = crate::sql::shaped(sql) {
            return self.run_kept(0, sh.stmt, false, Some(&sh.fill));
        }
        let mut stmts = parse(sql).map_err(Error::Parse)?;
        if stmts.len() != 1 {
            return Err(Error::Parse(format!("expected one statement, found {}", stmts.len())));
        }
        let stmt = stmts.remove(0);
        self.run_text(sql, stmt)
    }

    /// A statement whose text names @variables, with their values put in.
    fn with_vars(&mut self, sql: &str, stmt: Stmt) -> R<Stmt> {
        if !sql.contains('@') || matches!(stmt, Stmt::Call { .. } | Stmt::SetVars(_) | Stmt::CreateProcedure { .. }) {
            return Ok(stmt);
        }
        crate::proc::with_vars(&mut Engine { db: self, conn: 0 }, &stmt).map_err(Error::Parse)
    }

    /// Run a statement as written, @variables and `@v := value` included.
    fn run_text(&mut self, sql: &str, stmt: Stmt) -> R<Output> {
        if sql.contains(":=") && !matches!(stmt, Stmt::Call { .. } | Stmt::SetVars(_) | Stmt::CreateProcedure { .. }) {
            return crate::proc::run_live(&mut Engine { db: self, conn: 0 }, None, &stmt, &[], false);
        }
        let stmt = self.with_vars(sql, stmt)?;
        self.run(stmt)
    }

    /// A stored procedure, as it reads.
    pub fn procedure(&self, name: &str) -> Option<Arc<crate::sql::Proc>> {
        self.st.procs.get(&name.to_lowercase()).cloned()
    }

    /// The stored procedures, by name.
    pub fn procedures(&self) -> impl Iterator<Item = &Arc<crate::sql::Proc>> {
        self.st.procs.values()
    }

    /// CALL a procedure for a connection. Gives the rows of each SELECT in
    /// it that wasn't INTO variables, then what a statement that changes
    /// rows gives. Each of its statements runs as if sent by itself.
    pub fn call_as(&mut self, conn: Conn, name: &str, args: &[crate::sql::Expr]) -> R<Vec<Output>> {
        let mut out = crate::proc::Results::default();
        crate::proc::call(&mut Engine { db: self, conn }, None, name, args, &mut out, 0)?;
        let mut all = out.sets;
        all.push(Output::Done { affected: out.affected, last_id: None, matched: out.affected });
        Ok(all)
    }

    /// The tables a statement reads and writes, for checking an account's
    /// rights before it runs. A change to a row can reach every table owned
    /// by its table, through moves and deletes, so those count as written.
    pub fn touches(&self, stmt: &Stmt) -> Touch {
        let below = |t: &str| -> Vec<String> {
            let mut out = vec![t.to_string()];
            let mut i = 0;
            while i < out.len() {
                let p = out[i].clone();
                out.extend(self.st.tables.values().filter(|x| x.parent.as_deref() == Some(p.as_str())).map(|x| x.name.clone()));
                i += 1;
            }
            out
        };
        // What a delete can change: tables below, and those whose foreign key
        // deletes with the row or becomes NULL.
        let reached = |t: &str| -> Vec<String> {
            let mut out = below(t);
            let mut i = 0;
            while i < out.len() {
                let p = out[i].clone();
                for x in self.st.tables.values().filter(|x| x.keys.iter().any(|k| k.to == p && k.on_delete != OnDelete::Restrict)) {
                    for b in below(&x.name) {
                        if !out.contains(&b) {
                            out.push(b);
                        }
                    }
                }
                i += 1;
            }
            out
        };
        let reads_in = |exprs: &[&Expr]| -> Vec<String> {
            let mut out = Vec::new();
            for e in exprs {
                crate::sql::expr_tables(e, &mut out);
            }
            out
        };
        let mut t = match stmt {
            Stmt::Select(q) | Stmt::Explain(q, _) => {
                let mut read = Vec::new();
                crate::sql::query_tables(q, &mut read);
                Touch { read, ..Default::default() }
            }
            Stmt::Describe(t) | Stmt::ShowIndex(t) => Touch { read: vec![t.clone()], ..Default::default() },
            Stmt::Insert { table, source, on_dup, .. } => {
                let mut read = match source {
                    InsertSource::Values(rows) => reads_in(&rows.iter().flatten().collect::<Vec<_>>()),
                    InsertSource::Query(q) => {
                        let mut r = Vec::new();
                        crate::sql::query_tables(q, &mut r);
                        r
                    }
                };
                let sets = on_dup.as_deref().unwrap_or(&[]);
                read.extend(reads_in(&sets.iter().map(|(_, e)| e).collect::<Vec<_>>()));
                if on_dup.is_some() {
                    read.push(table.clone());
                }
                Touch { read, write: if self.moves(table, sets) { below(table) } else { vec![table.clone()] }, ..Default::default() }
            }
            Stmt::Update { target, from, sets, filter } => {
                let mut read = reads_in(&sets.iter().map(|(_, e)| e).chain(filter.iter()).collect::<Vec<_>>());
                crate::sql::from_reads(from, &mut read);
                let cols: Vec<&str> = sets.iter().map(|(c, _)| c.as_str()).collect();
                // Rows below move only if the owner changes. A statement whose
                // table can't be told is refused when it runs; until then it
                // counts as writing every table it names.
                let write = match self.target_of(target.as_deref(), from, &cols) {
                    Ok((table, _)) if self.moves(&table, sets) => below(&table),
                    Ok((table, _)) => vec![table],
                    Err(_) => read.clone(),
                };
                Touch { read, write, ..Default::default() }
            }
            Stmt::UpdateMany { from, groups, filter } => {
                let mut read = reads_in(&groups.iter().flat_map(|(_, l)| l.iter().map(|(_, e)| e)).chain(filter.iter()).collect::<Vec<_>>());
                crate::sql::from_reads(from, &mut read);
                let mut write = Vec::new();
                for (q, sets) in groups {
                    match self.target_of(Some(q), from, &[]) {
                        Ok((table, _)) if self.moves(&table, sets) => write.extend(below(&table)),
                        Ok((table, _)) => write.push(table),
                        Err(_) => write.extend(read.clone()),
                    }
                }
                Touch { read, write, ..Default::default() }
            }
            Stmt::Delete { target, from, filter } => {
                let mut read = reads_in(&filter.iter().collect::<Vec<_>>());
                crate::sql::from_reads(from, &mut read);
                let write = match self.target_of(target.as_deref(), from, &[]) {
                    Ok((table, _)) => reached(&table),
                    Err(_) => read.clone(),
                };
                Touch { read, write, ..Default::default() }
            }
            Stmt::CreateTable { .. } | Stmt::DropTable { .. } | Stmt::CreateIndex { .. } | Stmt::DropIndex { .. } | Stmt::CreateTop { .. } | Stmt::DropTop { .. } | Stmt::SetNextId { .. } | Stmt::Checkpoint | Stmt::CreateProcedure { .. } | Stmt::DropProcedure { .. } => {
                Touch { schema: true, ..Default::default() }
            }
            Stmt::Alter { .. } | Stmt::RenameTable(_) => Touch { schema: true, ..Default::default() },
            Stmt::Truncate(table) => Touch { write: reached(table), ..Default::default() },
            Stmt::ShowTops => Touch { read: self.st.tops.iter().flat_map(|t| [t.on.clone(), t.child.clone()]).collect(), ..Default::default() },
            _ => Touch::default(),
        };
        t.read.sort();
        t.read.dedup();
        t
    }

    /// Whether assignments change a row's owner, which moves what it owns.
    fn moves(&self, table: &str, sets: &[(String, Expr)]) -> bool {
        let owner_col = self.st.tables.get(table).and_then(|t| t.owner_col());
        owner_col.is_some_and(|c| sets.iter().any(|(s, _)| *s == c))
    }

    /// The table an UPDATE or DELETE changes, and the name it has in `from`:
    /// the one `target` names, or the only table, or the one table with
    /// every column SET names.
    fn target_of(&self, target: Option<&str>, from: &From, set_cols: &[&str]) -> R<(String, String)> {
        fn named(f: &From, out: &mut Vec<(String, String)>) {
            match f {
                From::Table { name, alias } => out.push((name.clone(), alias.clone().unwrap_or_else(|| name.clone()))),
                From::Sub { .. } => {}
                From::Join { left, right, .. } => {
                    named(left, out);
                    named(right, out);
                }
            }
        }
        if let (None, From::Table { name, alias }) = (target, from) {
            return Ok((name.clone(), alias.as_ref().unwrap_or(name).clone()));
        }
        let mut tables = Vec::new();
        named(from, &mut tables);
        if let Some(q) = target {
            return tables.into_iter().find(|(_, a)| a == q).ok_or_else(|| Error::Refused(format!("there's no table {q} in the statement")));
        }
        let fits: Vec<(String, String)> = tables
            .into_iter()
            .filter(|(n, _)| {
                self.st.tables.get(n).is_some_and(|t| {
                    let vis_kept = self.st.tables.meta(t);
                    let vis = &vis_kept.vis;
                    !set_cols.is_empty() && set_cols.iter().all(|c| vis.iter().any(|v| v.name == *c))
                })
            })
            .collect();
        match fits.len() {
            1 => Ok(fits.into_iter().next().unwrap()),
            0 => refuse("no one table here has every column SET names: write which, as table.column"),
            _ => refuse("more than one table here has the columns SET names: write which, as table.column"),
        }
    }

    /// Run statements one after another, stopping at the first that fails.
    pub fn execute_all(&mut self, sql: &str) -> R<Vec<Output>> {
        // One statement with a shape runs as `execute` runs it.
        if let Some(sh) = crate::sql::shaped(sql) {
            return self.run_kept(0, sh.stmt, false, Some(&sh.fill)).map(|o| vec![o]);
        }
        let stmts = parse(sql).map_err(Error::Parse)?;
        stmts
            .into_iter()
            .map(|s| self.run_text(sql, s))
            .collect()
    }

    /// SET FOREIGN_KEY_CHECKS, for the statements run from now on.
    pub fn set_zero_is_next(&mut self, on: bool) {
        self.zero_is_next = on;
    }

    /// The columns a query gives, worked out without running it, for one
    /// with this many placeholders.
    pub fn columns_of(&self, q: &crate::sql::Query, params: usize) -> R<Vec<OutCol>> {
        let mut c = query::columns(&self.st, q, params)?;
        show_headers(q, &mut c);
        Ok(c)
    }

    pub fn set_key_checks(&mut self, on: bool) {
        self.loose = !on;
    }

    /// Run one statement as connection 0.
    pub fn run(&mut self, stmt: Stmt) -> R<Output> {
        self.run_as(0, stmt, false)
    }

    /// Run one statement for a connection; `locking` for SELECT ... FOR
    /// UPDATE, whose rows its transaction then holds. A statement that
    /// needs what another open transaction holds changes nothing and gives
    /// `Error::Blocked`: run it again once one of them ends. One that would
    /// wait for ever gives `Error::Deadlock`, its transaction rolled back.
    pub fn run_as(&mut self, conn: Conn, stmt: Stmt, locking: bool) -> R<Output> {
        self.run_kept(conn, stmt, locking, None)
    }

    /// `run_as` for a statement read through its shape (`sql::shaped`):
    /// `fill` is that statement's shape and values, and lets the plan kept
    /// for the shape be used.
    pub fn run_kept(&mut self, conn: Conn, stmt: Stmt, locking: bool, fill: Option<&Fill>) -> R<Output> {
        match stmt {
            // A procedure's statements each come back through here.
            Stmt::Call { name, args } => {
                let mut all = self.call_as(conn, &name, &args)?;
                let done = all.pop().unwrap();
                return Ok(all.pop().unwrap_or(done));
            }
            Stmt::SetVars(sets) => {
                crate::proc::set_vars(&mut Engine { db: self, conn }, &sets)?;
                return Ok(Db::done());
            }
            _ => {}
        }
        // Many plain rows at once have a shorter way.
        if matches!(stmt, Stmt::Insert { .. }) {
            let zero = self.zero_is_next;
            if let Some(r) = self.batch_for(conn, &stmt).and_then(|b| b.make(&stmt, zero)).and_then(|b| self.put_batch(conn, b)) {
                self.litter = Some(stmt);
                return r;
            }
        }
        let r = self.run_one(conn, stmt, locking, fill);
        if let Ok(Output::Done { last_id: Some(id), .. }) = &r {
            self.last_ids.insert(conn, *id);
        }
        r
    }

    fn run_one(&mut self, conn: Conn, stmt: Stmt, locking: bool, fill: Option<&Fill>) -> R<Output> {
        self.cur = conn;
        let running = Running::start(conn, self.time_limit);
        // An index a bulk change hasn't reached is brought up to date when a
        // statement needs it, and the statement, which changed nothing, runs again.
        let mut again = self.st.rows.ruled().then(|| stmt.clone());
        let mut r = self.run_inner(conn, stmt, locking, fill);
        while let (Err(Error::Stale(tag)), Some(stmt)) = (&r, &again) {
            self.st.settle_indexes(*tag);
            let stmt = stmt.clone();
            r = self.run_inner(conn, stmt, locking, fill);
        }
        again = None;
        drop((running, again));
        if !matches!(r, Err(Error::Blocked(_))) {
            self.waits.remove(&conn);
            self.had_turn(conn);
        }
        r
    }

    /// Run a query. With `noting`, what it read is compared with what other
    /// open transactions hold: Err names those it must wait for. Changes
    /// nothing, so several can run at once.
    fn select(&self, conn: Conn, q: &crate::sql::Query, noting: bool, locking: bool, fill: Option<&Fill>) -> (Result<R<Output>, Vec<Conn>>, Option<Set>) {
        let (r, foot) = self.select_now(conn, q, noting, fill);
        // It read what another has changed and not committed. A plain read
        // takes the rows as they were committed; one that locks them waits.
        if r.is_err() && !locking && self.past_on && !self.owing(conn) {
            if let Some(out) = self.select_past(conn, q) {
                return (Ok(out), None);
            }
        }
        (r, foot)
    }

    /// Reads take others' uncommitted changes away (true, the default), or
    /// wait for them. For checks of what a read is found to meet.
    #[doc(hidden)]
    pub fn set_past(&mut self, on: bool) {
        self.past_on = on;
    }

    /// Run a query with others' uncommitted changes to rows taken away. None
    /// if they can't be, or if it still meets one (a top list, a smallest or
    /// largest value, the totals of an owner being changed): it waits, then.
    fn select_past(&self, conn: Conn, q: &crate::sql::Query) -> Option<R<Output>> {
        let past = self.others_past(conn, q)?;
        foot_start(Set::default());
        let r = query::plan(&self.st, q).and_then(|p| query::run_past(&self.st, p, &past));
        let foot = foot_take();
        let out = r.map(|(mut columns, rows)| {
            show_headers(q, &mut columns);
            Output::Rows { columns, rows }
        });
        self.met(conn, out, foot).0.ok()
    }

    /// What others changed in the tables a query names and haven't committed,
    /// as it was. None if that can't be told row by row.
    fn others_past(&self, conn: Conn, q: &crate::sql::Query) -> Option<query::Past<'_>> {
        if !self.txns.keys().any(|c| *c != conn) {
            return Some(query::Past::default());
        }
        let mut names = Vec::new();
        crate::sql::query_tables(q, &mut names);
        let tags: Vec<u32> = names.iter().filter_map(|n| self.st.tables.get(n)).map(|t| t.tag).collect();
        Db::past_in(self.txns.iter().filter(|(c, _)| **c != conn).map(|(_, t)| t), &tags, PAST_NOTES)
    }

    /// What these transactions changed in these tables, as it was. None: they
    /// have more than `most` notes, or some that don't say it.
    fn past_in<'a>(txns: impl Iterator<Item = &'a Txn>, tags: &[u32], most: usize) -> Option<query::Past<'a>> {
        let mut past = query::Past::default();
        let (mut seen, mut looked) = (std::collections::HashSet::new(), 0);
        for t in txns {
            looked += t.undo.len();
            // A bulk rule changes rows with no note of each. A changed definition holds everything.
            if t.wrote.all || !t.wrote.ranges.is_empty() || looked > most {
                return None;
            }
            for u in &t.undo {
                let Undo::Row { key, old, base, .. } = u else { continue };
                if tags.contains(&key.last().expect("a key").0) && seen.insert(key) {
                    if base.is_some() {
                        return None;
                    }
                    past.add(key, old.as_ref());
                }
            }
        }
        Some(past)
    }

    fn select_now(&self, conn: Conn, q: &crate::sql::Query, noting: bool, fill: Option<&Fill>) -> (Result<R<Output>, Vec<Conn>>, Option<Set>) {
        if noting {
            foot_start(Set::default());
        }
        let direct = self.read_direct(q, fill);
        if !kept_check() {
            if let Some(r) = direct {
                return self.met(conn, r, foot_take());
            }
        }
        let first = foot_take();
        if noting {
            foot_start(Set::default());
        }
        let r = self.query_plan(q, fill).and_then(|p| query::run_planned(&self.st, p)).map(|(c, r, _)| (c, r));
        let foot = foot_take();
        let out = r.map(|(mut columns, rows)| {
            show_headers(q, &mut columns);
            Output::Rows { columns, rows }
        });
        if let Some(d) = direct {
            assert_eq!(format!("{d:?}"), format!("{out:?}"), "a kept plan run as it is gives another answer: {fill:?}");
            assert_eq!(first, foot, "a kept plan run as it is notes other reads: {fill:?}");
        }
        self.met(conn, out, foot)
    }

    fn query_plan(&self, q: &crate::sql::Query, fill: Option<&Fill>) -> R<query::Plan> {
        self.kept_or(
            fill,
            &|| query::plan(&self.st, q),
            &|shape, values| match shape {
                Stmt::Select(q) => Some(query::plan_shape(&self.st, q, values)),
                _ => None,
            },
            &query::fill,
            Kept::Query,
            |k| match k {
                Kept::Query(p) => Some(p),
                _ => None,
            },
        )
    }

    /// Copy out what a plain SELECT needs, so that it can finish without the
    /// database while writes go on. None if it isn't of a kind that
    /// can, or is as quick as it is: read it with `read_kept`.
    pub fn gather(&self, conn: Conn, stmt: &Stmt, fill: Option<&Fill>) -> Option<Gathered> {
        let Stmt::Select(q) = stmt else { return None };
        if !self.past_on || self.waits.contains_key(&conn) || self.owing(conn) || self.runs_direct(fill) {
            return None;
        }
        let from = self.time_limit.map(|l| std::time::Instant::now() + l);
        let _running = Running::start(conn, self.time_limit);
        let past = self.others_past(conn, q)?;
        let mut what = query::gather(&self.st, self.query_plan(q, fill).ok()?, &past)?;
        show_headers(q, what.columns());
        Some(Gathered { conn, until: from, what })
    }

    /// Whether `read_direct` would run it.
    fn runs_direct(&self, fill: Option<&Fill>) -> bool {
        let Some(f) = fill.filter(|f| self.keeping && f.shape.plannable) else { return false };
        self.plans.read().unwrap_or_else(|e| e.into_inner()).get(&f.shape.id).is_some_and(|k| matches!(&k.what, Kept::Query(p) if p.runs_kept(&f.values)))
    }

    /// A query's answer, unless what it read meets what others hold.
    fn met(&self, conn: Conn, out: R<Output>, foot: Option<Set>) -> (Result<R<Output>, Vec<Conn>>, Option<Set>) {
        if let Some(f) = &foot {
            let on = self.blockers(conn, f, &Set::default());
            if !on.is_empty() {
                return (Err(on), None);
            }
        }
        (Ok(out), foot)
    }

    /// Run a query by the plan kept for its shape without copying it, or
    /// None if there is none or it needs the values in it first.
    fn read_direct(&self, q: &crate::sql::Query, fill: Option<&Fill>) -> Option<R<Output>> {
        let f = fill.filter(|f| self.keeping && f.shape.plannable)?;
        let k = self.plans.read().unwrap_or_else(|e| e.into_inner()).get(&f.shape.id).cloned()?;
        let Kept::Query(p) = &k.what else { return None };
        if !p.runs_kept(&f.values) || k.defs != self.st.defs() || k.uses.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= KEPT_USES {
            return None;
        }
        let d = k.direct.get_or_init(|| {
            let mut columns = p.columns.clone();
            show_headers(q, &mut columns);
            Direct { columns, way: p.kept_way(&self.st) }
        });
        Some(query::run_as_kept(&self.st, p, &f.values, d.way.as_ref()).map(|rows| Output::Rows { columns: d.columns.clone(), rows }))
    }

    /// Run a plain SELECT for a connection without taking the database for
    /// itself, so many can run at once. None if it needs what
    /// another open transaction holds: run it with `run_as`, which waits and
    /// finds deadlocks. Anything that isn't a plain SELECT gives None too.
    pub fn read_as(&self, conn: Conn, stmt: &Stmt) -> Option<R<Output>> {
        self.read_kept(conn, stmt, None)
    }

    /// `read_as` for a statement read through its shape, as `run_kept` is
    /// `run_as` for one.
    pub fn read_kept(&self, conn: Conn, stmt: &Stmt, fill: Option<&Fill>) -> Option<R<Output>> {
        self.read_within(conn, stmt, fill, self.time_limit)
    }

    /// `read_kept`, but only for a moment: a query that takes longer than
    /// `slice` is given up, for `report` to run beside the writes.
    pub fn read_brief(&self, conn: Conn, stmt: &Stmt, fill: Option<&Fill>, slice: std::time::Duration) -> Brief {
        // One that sets an @variable as it runs can't be begun twice, and one
        // that must end sooner than that is for its own limit to stop.
        if self.time_limit.is_some_and(|l| l <= slice) || !fill.is_some_and(|f| f.shape.plannable) && format!("{stmt:?}").contains("etvar\"") {
            return self.read_kept(conn, stmt, fill).map_or(Brief::Held, Brief::Done);
        }
        if fill.is_some_and(|f| f.shape.long.load(std::sync::atomic::Ordering::Relaxed)) {
            return Brief::Long;
        }
        match self.read_within(conn, stmt, fill, Some(slice)) {
            Some(Err(Error::TimedOut)) => {
                if let Some(f) = fill {
                    f.shape.long.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                Brief::Long
            }
            Some(r) => Brief::Done(r),
            None => Brief::Held,
        }
    }

    /// Whether a report is being run beside the writes.
    pub fn reporting(&self) -> bool {
        Arc::strong_count(&self.reports) > 1
    }

    /// Put aside all a long SELECT may read, in no time to speak of, for it
    /// to run without the database. `fold` must follow once it has
    /// ended. None if it has to be run with the database.
    pub fn report(&mut self, conn: Conn, stmt: &Stmt, fill: Option<&Fill>) -> Option<Report> {
        let Stmt::Select(q) = stmt else { return None };
        if !self.past_on || self.report_later() || self.saved.is_some() || self.waits.contains_key(&conn) || self.owing(conn) || self.st.rows.marked() > REPORT_MARKED {
            return None;
        }
        if !self.reporting() {
            self.set_apart = 0;
        }
        let past = self.others_past(conn, q)?.own();
        let others = self.txns.iter().filter(|(c, _)| **c != conn).map(|(_, t)| t.wrote.set.clone()).collect();
        self.set_apart += self.st.changed();
        Some(Report {
            conn,
            until: self.time_limit.map(|l| std::time::Instant::now() + l),
            q: (**q).clone(),
            shape: fill.map(|f| f.shape.clone()),
            past,
            others,
            st: self.st.share(),
            _running: self.reports.clone(),
        })
    }

    /// Whether `report` gives nothing now and may soon: a checkpoint is being
    /// written or waits for its turn, or enough reports are running.
    pub fn report_later(&self) -> bool {
        let running = Arc::strong_count(&self.reports) - 1;
        // An automatic checkpoint that is due waits for reports: with too much put aside, no new one starts.
        let every = self.paging.as_ref().map_or(0, |p| p.every);
        self.writing || self.save_waits.is_some() || running >= REPORTS || running > 0 && every > 0 && self.set_apart + self.st.changed() >= every
    }

    /// Put together again what `report` put apart, at most `most` changes in
    /// one go. True if there is more to do now. What another report still
    /// reads is left for when that one ends.
    pub fn fold(&mut self, most: usize) -> bool {
        let more = self.st.fold(most);
        if !more && !std::thread::panicking() {
            // A checkpoint may have waited for the report.
            self.look();
        }
        more
    }

    fn read_within(&self, conn: Conn, stmt: &Stmt, fill: Option<&Fill>, limit: Option<std::time::Duration>) -> Option<R<Output>> {
        let Stmt::Select(q) = stmt else { return None };
        // A statement of this connection that was blocked is run again by
        // `run_as`, which knows who it waits for.
        if self.waits.contains_key(&conn) {
            return None;
        }
        // With other transactions open, what it reads is noted and compared
        // with what they hold. One that changed a table's definition holds
        // everything, whatever the read touched.
        let others = self.txns.keys().any(|c| *c != conn);
        let _running = Running::start(conn, limit);
        // An index to be brought up to date first is the caller's to see to, as waiting is.
        let (r, foot) = self.select(conn, q, others || self.owing(conn), false, fill);
        if self.reads_own(conn, foot.as_ref()) {
            return None;
        }
        r.ok().filter(|r| !matches!(r, Err(Error::Stale(_))))
    }

    /// A plan for a statement: the one kept for its shape with this
    /// statement's values in, or one made now by `fresh`. `shape` plans the
    /// shape, placeholders where the values stand; `put` gives such a plan
    /// the values. A shape's plan is kept only if, with the values of the
    /// statement that first brings it, it is the very plan `fresh` makes.
    #[allow(clippy::type_complexity)]
    fn kept_or<P: PartialEq>(&self, fill: Option<&Fill>, fresh: &dyn Fn() -> R<P>, shape: &dyn Fn(&Stmt, &[Value]) -> Option<R<P>>, put: &dyn Fn(&P, &[Value]) -> R<P>, wrap: fn(P) -> Kept, peel: fn(&Kept) -> Option<&P>) -> R<P> {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(f) = fill.filter(|f| self.keeping && f.shape.plannable) else { return fresh() };
        let defs = self.st.defs();
        let shaped = || shape(&f.shape.stmt, &f.values).and_then(|p| p.ok());
        let known = self.plans.read().unwrap_or_else(|e| e.into_inner()).get(&f.shape.id).cloned();
        if let Some(k) = known.filter(|k| k.defs == defs && k.uses.fetch_add(1, Relaxed) < KEPT_USES) {
            let Some(filled) = peel(&k.what).and_then(|p| put(p, &f.values).ok()) else { return fresh() };
            if kept_check() {
                let made = fresh()?;
                let now = shaped().and_then(|p| put(&p, &f.values).ok());
                assert!(now.as_ref() == Some(&made), "a plan kept for a shape isn't the plan made for the statement: {:?} with {:?}", f.shape.stmt, f.values);
            }
            return Ok(filled);
        }
        let made = fresh()?;
        let what = match shaped() {
            Some(p) if put(&p, &f.values).is_ok_and(|x| x == made) => wrap(p),
            _ => Kept::No,
        };
        let mut all = self.plans.write().unwrap_or_else(|e| e.into_inner());
        if all.len() >= PLANS_KEPT {
            all.clear();
        }
        all.insert(f.shape.id, Arc::new(KeptPlan { defs, uses: Default::default(), what, point: Default::default(), alone: Default::default(), direct: Default::default(), side: Default::default() }));
        Ok(made)
    }

    /// `query::rows_of`, through the plan kept for the statement's shape.
    fn rows_for(&self, from: &From, qual: &str, filter: Option<&Expr>, exprs: &[&Expr], fill: Option<&Fill>) -> R<Vec<(u64, Vec<Value>)>> {
        let direct = self.rows_kept(fill);
        let direct = match direct {
            Some(r) if !kept_check() => return r,
            d => d,
        };
        let plan = self.kept_or(
            fill,
            &|| query::plan_rows(&self.st, from, qual, filter, exprs, &[]),
            &|shape, values| match shape {
                Stmt::Update { from, sets, filter, .. } => Some(query::plan_rows(&self.st, from, qual, filter.as_ref(), &sets.iter().map(|(_, e)| e).collect::<Vec<_>>(), values)),
                Stmt::Delete { from, filter, .. } => Some(query::plan_rows(&self.st, from, qual, filter.as_ref(), &[], values)),
                _ => None,
            },
            &query::fill_rows,
            Kept::Rows,
            |k| match k {
                Kept::Rows(p) => Some(p),
                _ => None,
            },
        )?;
        let found = query::run_rows(&self.st, &plan, &[]);
        if let Some(d) = direct {
            assert_eq!(format!("{d:?}"), format!("{found:?}"), "a kept plan run as it is found other rows: {fill:?}");
        }
        found
    }

    /// The rows by the plan kept for the shape, run without copying it, or
    /// None if there is none or it needs the values in it first.
    fn rows_kept(&self, fill: Option<&Fill>) -> Option<R<Vec<(u64, Vec<Value>)>>> {
        let f = fill.filter(|f| self.keeping && f.shape.plannable)?;
        let k = self.plans.read().unwrap_or_else(|e| e.into_inner()).get(&f.shape.id).cloned()?;
        let Kept::Rows(p) = &k.what else { return None };
        if !p.runs_kept(&f.values) || k.defs != self.st.defs() || k.uses.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= KEPT_USES {
            return None;
        }
        Some(query::run_rows(&self.st, p, &f.values))
    }

    /// Keep plans for statements' shapes (the default), or plan every
    /// statement as it comes. For checks that compare the two.
    #[doc(hidden)]
    pub fn set_keeping(&mut self, on: bool) {
        self.keeping = on;
    }

    /// How many shapes have a plan kept, and how many were found to need a
    /// plan of their own for each statement. For checks.
    #[doc(hidden)]
    pub fn kept_plans(&self) -> (usize, usize) {
        let all = self.plans.read().unwrap_or_else(|e| e.into_inner());
        let no = all.values().filter(|k| matches!(k.what, Kept::No)).count();
        (all.len() - no, no)
    }

    /// A connection stops waiting: it gave up, or went.
    pub fn stop_waiting(&mut self, conn: Conn) {
        if self.save_waits == Some(conn) {
            self.save_waits = None;
        }
        self.waits.remove(&conn);
        self.had_turn(conn);
    }

    /// The open transactions whose holdings a statement meets.
    fn blockers(&self, conn: Conn, read: &Set, wrote: &Set) -> Vec<Conn> {
        self.blockers_as(conn, read, wrote, false)
    }

    /// `blockers`; `adds`: all that is written is additions, which others'
    /// additions to the same rows don't meet.
    fn blockers_as(&self, conn: Conn, read: &Set, wrote: &Set, adds: bool) -> Vec<Conn> {
        self.txns.see(|txns| self.blockers_in(txns, conn, read, wrote, adds))
    }

    fn blockers_in(&self, txns: &open::Open, conn: Conn, read: &Set, wrote: &Set, adds: bool) -> Vec<Conn> {
        if txns.keys().all(|c| *c == conn) {
            return Vec::new();
        }
        let out = self.blockers_by(txns, conn, read, wrote, adds, txns.whole_but(conn));
        if cfg!(debug_assertions) || kept_check() {
            assert_eq!(out, self.blockers_by(txns, conn, read, wrote, adds, true), "a transaction that holds this wasn't found: {read:?}, {wrote:?}");
        }
        out
    }

    /// `blockers_as`, asking those found by what they hold, or `every` one.
    fn blockers_by(&self, txns: &open::Open, conn: Conn, read: &Set, wrote: &Set, adds: bool, every: bool) -> Vec<Conn> {
        let (r, own, w) = (read.sketch(), wrote.sketch_own(), wrote.sketch());
        let added = |t: &Txn| !adds && !t.owes.is_empty() && t.owes.sketch.meets(&own) && adds::writes_meet_adds(wrote, &t.owes);
        let may = |t: &Txn| t.wrote.all || t.wrote.sketch.meets(&r) || t.wrote.sketch.meets(&own) || t.locked.sketch.meets(&w) || (read.all && !t.locked.is_empty());
        let mut out = Vec::new();
        let mut ask = |c: Conn, t: &Txn| {
            // A transaction that changed a table's definition holds everything.
            if c != conn && (added(t) || may(t) && (t.wrote.all || self.read_meets(read, t) || writes_meet(wrote, &t.wrote) || self.ranges_meet(wrote, t) || reads_meet(&t.locked, wrote) || (read.all && !t.locked.is_empty()))) {
                out.push(c);
            }
        };
        if every {
            txns.iter().for_each(|(c, t)| ask(*c, t));
        } else {
            // The same questions as `may` and `added` ask.
            let mut changed = r;
            changed.join(&own);
            let locked = if read.all { Sketch::ALL } else { w };
            txns.each_with(&changed, &locked, ask);
        }
        out.sort_unstable();
        out
    }

    /// Whether a bulk change among a statement's writes or an open
    /// transaction's meets what the other wrote, or the statement's what the
    /// transaction locked.
    fn ranges_meet(&self, wrote: &Set, t: &Txn) -> bool {
        wrote.ranges.iter().any(|(tag, scope, _)| State::range_written(*tag, scope, &t.wrote) || State::range_written(*tag, scope, &t.owes) || self.st.range_read(*tag, scope, None, &t.locked))
            || t.wrote.ranges.iter().any(|(tag, scope, _)| State::range_written(*tag, scope, wrote))
    }

    /// Whether what a statement read meets what an open transaction wrote.
    /// A table read in part meets a row the transaction changed only if the
    /// row passes the read's conditions, as it was before the transaction or
    /// as it is now: otherwise the read gave the same rows whether the
    /// transaction commits or not.
    fn read_meets(&self, read: &Set, t: &Txn) -> bool {
        if reads_meet_but_scans(read, &t.wrote) || t.wrote.ranges.iter().any(|(tag, scope, seq)| self.st.range_read(*tag, scope, Some(*seq), read)) {
            return true;
        }
        read.scans.iter().any(|s| {
            if !t.wrote.tables.contains(&s.tag) && !t.wrote.ranges.iter().any(|(tag, ..)| *tag == s.tag) {
                return false;
            }
            let mut seen = std::collections::HashSet::new();
            t.undo.iter().any(|u| match u {
                Undo::Bulk { tag, scope, seq, .. } if *tag == s.tag => {
                    let Some(of) = self.st.table_of_tag(*tag) else { return false };
                    let mut met = false;
                    self.st.each_row(of, scope, seq - 1, &mut |k, was, now| {
                        met = was != now && (query::scan_passes(&self.st, s, k, was) || query::scan_passes(&self.st, s, k, now));
                        !met
                    });
                    met
                }
                // The first note for a key holds the row as it was committed.
                Undo::Row { key, old, base, .. } if key.last().is_some_and(|k| k.0 == s.tag) && seen.insert(key) => {
                    base.as_ref().map(|b| &b.0).or(old.as_ref()).is_some_and(|o| query::scan_passes(&self.st, s, key, o)) || self.st.rows.get(key).is_some_and(|now| query::scan_passes(&self.st, s, key, &now))
                }
                _ => false,
            })
        })
    }

    /// How many transactions that held something have ended: those waiting
    /// for one try again when this moves.
    pub fn ends(&self) -> u64 {
        self.ends + self.rows_turn.ends()
    }

    /// A statement found blocked by `on`: wait, or end a deadlock.
    fn blocked(&mut self, conn: Conn, on: Vec<Conn>) -> Error {
        if leads_back(&self.waits, conn, &on) {
            self.rollback(conn);
            self.waits.remove(&conn);
            return Error::Deadlock;
        }
        self.waits.insert(conn, on.clone());
        Error::Blocked(on)
    }

    /// What a statement's changes write, from their notes for taking them back.
    fn writes_of(&self, undo: &[Undo]) -> Set {
        let mut s = Set::default();
        for u in undo {
            match u {
                Undo::Row { key, old, .. } => {
                    s.wrote(key);
                    let tag = key.last().unwrap().0;
                    let Some(t) = self.st.table_of_tag(tag) else { continue };
                    let cur = self.st.rows.get(key);
                    let cur = cur.as_deref();
                    for ix in self.st.indexes.get(&tag).into_iter().flatten().filter(|i| i.unique) {
                        for r in [old.as_ref(), cur].into_iter().flatten() {
                            let e = ix.entry(key, r);
                            if !e.iter().any(|v| v.0.is_null()) {
                                s.unique.insert((tag, ix.name.clone(), e));
                            }
                        }
                    }
                    let was = old.as_ref().map(|r| self.st.named(t, r)).unwrap_or_default();
                    let now = cur.map(|r| self.st.named(t, r)).unwrap_or_default();
                    if was != now {
                        s.refs.extend(was);
                        s.refs.extend(now);
                    }
                    if key.len() >= 2 && self.st.compiled.get(&tag).is_some_and(|c| !c.sums.is_empty()) {
                        s.places.insert((tag, Key::from(&key[..key.len() - 1])));
                    }
                }
                Undo::Asked => {}
                Undo::Bulk { tag, scope, seq, .. } => s.ranges.push((*tag, scope.clone(), *seq)),
                _ => s.all = true,
            }
        }
        s
    }

    fn done() -> Output {
        Output::Done { affected: 0, last_id: None, matched: 0 }
    }

    fn run_inner(&mut self, conn: Conn, stmt: Stmt, locking: bool, fill: Option<&Fill>) -> R<Output> {
        let others = self.txns.keys().any(|c| *c != conn);
        // A table's definition changed and not committed: every statement
        // that reads the catalogue waits, SHOW TABLES and DESCRIBE included.
        if others && !matches!(stmt, Stmt::Begin | Stmt::Commit | Stmt::Rollback) {
            if self.txns.whole_but(conn) {
                let mut on: Vec<Conn> = self.txns.iter().filter(|(c, t)| **c != conn && t.wrote.all).map(|(c, _)| *c).collect();
                on.sort_unstable();
                return Err(self.blocked(conn, on));
            }
        }
        match stmt {
            Stmt::Begin => {
                if self.txns.contains_key(&conn) {
                    return refuse("a transaction is already open: COMMIT or ROLLBACK it first");
                }
                self.txns.insert(conn, Txn::default());
                Ok(Db::done())
            }
            Stmt::Commit => {
                self.commit(conn)?;
                Ok(Db::done())
            }
            Stmt::Rollback => {
                self.rollback(conn);
                Ok(Db::done())
            }
            Stmt::Select(q) => {
                let own = self.owing(conn);
                let (mut r, mut foot) = self.select(conn, &q, others || locking || own, locking, fill);
                if own && (self.reads_own(conn, foot.as_ref()) || r.is_err()) {
                    self.settle_adds(conn, true)?;
                    (r, foot) = self.select(conn, &q, others || locking, locking, fill);
                }
                if let (true, Some(f)) = (locking, &foot) {
                    let on = self.adding_to(conn, f);
                    if !on.is_empty() {
                        self.want(conn, f);
                        return Err(self.blocked(conn, on));
                    }
                }
                let r = match r {
                    Ok(r) => r,
                    Err(on) => return Err(self.blocked(conn, on)),
                };
                if let (true, Ok(_), Some(mut f), true) = (locking, &r, foot, self.txns.contains_key(&conn)) {
                    f.coarsen();
                    self.txns.hold(conn, |t| t.locked.extend(f));
                }
                r
            }
            Stmt::Explain(q, analyze) => {
                // EXPLAIN ANALYZE runs the query: its counts must not show
                // rows another transaction hasn't committed, so it waits as
                // the SELECT would.
                let noting = analyze && others;
                if analyze {
                    self.settle_adds(conn, true)?;
                }
                if noting {
                    foot_start(Set::default());
                }
                let r = query::explain(&self.st, &q, analyze);
                let foot = foot_take();
                if let Some(f) = foot {
                    let on = self.blockers(conn, &f, &Set::default());
                    if !on.is_empty() {
                        return Err(self.blocked(conn, on));
                    }
                }
                let lines = r?;
                Ok(Output::Rows { columns: vec![OutCol { name: "EXPLAIN".into(), ty: None, shown: None }], rows: lines.into_iter().map(|l| vec![Value::Text(l)]).collect() })
            }
            Stmt::SetKeyChecks(on) => {
                self.set_key_checks(on);
                Ok(Db::done())
            }
            Stmt::ShowIndex(t) => self.show_index(&t),
            Stmt::ShowTables => Ok(Output::Rows {
                columns: vec![OutCol { name: "Tables".into(), ty: None, shown: None }],
                rows: self.st.tables.keys().map(|k| vec![Value::Text(k.clone())]).collect(),
            }),
            Stmt::Describe(name) => self.describe(&name),
            Stmt::Checkpoint => {
                // The page file holds only what is committed: it waits for
                // every open transaction elsewhere.
                if others && !self.txns.contains_key(&conn) {
                    let mut on: Vec<Conn> = self.txns.keys().copied().collect();
                    on.sort_unstable();
                    return Err(self.blocked(conn, on));
                }
                let c = self.checkpoint()?;
                Ok(c.output())
            }
            Stmt::Ask(_) | Stmt::AskConfirm(_) | Stmt::ShowQuestions | Stmt::ShowAskPrompt => {
                refuse("questions in plain words need the server, started with a model (beengad --ask)")
            }
            Stmt::Call { .. } | Stmt::SetVars(_) => refuse("CALL and SET @variable run through run_as"),
            Stmt::ShowCreateProcedure(name) => {
                let Some(p) = self.procedure(&name) else {
                    return Err(Error::Routine(1305, format!("PROCEDURE {name} does not exist")));
                };
                Ok(Output::Rows {
                    columns: ["Procedure", "sql_mode", "Create Procedure", "character_set_client", "collation_connection", "Database Collation"].iter().map(|n| OutCol { name: n.to_string(), ty: None, shown: None }).collect(),
                    rows: vec![vec![Value::Text(p.shown.clone()), Value::Text(String::new()), Value::Text(p.text.clone()), Value::Text("utf8mb4".into()), Value::Text("utf8mb4_0900_ai_ci".into()), Value::Text("utf8mb4_0900_ai_ci".into())]],
                })
            }
            Stmt::ShowProcedures => Ok(Output::Rows {
                columns: ["Db", "Name", "Type", "Definer", "Modified", "Created", "Security_type", "Comment", "character_set_client", "collation_connection", "Database Collation"].iter().map(|n| OutCol { name: n.to_string(), ty: None, shown: None }).collect(),
                rows: self
                    .st
                    .procs
                    .values()
                    .map(|p| ["", &p.shown, "PROCEDURE", "", "", "", "INVOKER", "", "utf8mb4", "utf8mb4_0900_ai_ci", "utf8mb4_0900_ai_ci"].iter().map(|s| Value::Text(s.to_string())).collect())
                    .collect(),
            }),
            Stmt::ShowTops => Ok(Output::Rows {
                columns: ["Name", "On", "Within", "By"].iter().map(|n| OutCol { name: n.to_string(), ty: None, shown: None }).collect(),
                rows: self
                    .st
                    .tops
                    .iter()
                    .map(|t| {
                        let by = match &t.col {
                            Some(c) => format!("SUM({}.{c})", t.child),
                            None => format!("COUNT({}.*)", t.child),
                        };
                        vec![Value::Text(t.name.clone()), Value::Text(t.on.clone()), t.within.clone().map_or(Value::Null, Value::Text), Value::Text(by)]
                    })
                    .collect(),
            }),
            change => {
                let ddl = !matches!(change, Stmt::Insert { .. } | Stmt::Update { .. } | Stmt::UpdateMany { .. } | Stmt::Delete { .. });
                // A change to definitions works on rows as they are stored, with
                // every rule in them: it waits for rules not yet committed.
                let mut on: Vec<Conn> = self.st.open_rules.iter().map(|(c, ..)| *c).filter(|c| ddl && *c != conn).collect();
                if !on.is_empty() {
                    on.sort_unstable();
                    on.dedup();
                    return Err(self.blocked(conn, on));
                }
                let auto = !self.txns.contains_key(&conn);
                // An addition others' additions don't get in the way of.
                let mut adding = false;
                if (others || !auto) && matches!(change, Stmt::Update { .. }) {
                    if let Some(add) = self.addition(conn, fill) {
                        if self.add(conn, add, auto)? {
                            self.litter = Some(change);
                            return Ok(Output::Done { affected: 1, last_id: None, matched: 1 });
                        }
                        adding = true;
                    }
                }
                let own = self.owing(conn);
                // To run it again. One with a shape is made again from that, if it comes to it.
                let copy = (own && fill.is_none()).then(|| change.clone());
                if auto {
                    let (ops, undo) = std::mem::take(&mut self.spare);
                    self.txns.insert(conn, Txn { ops, undo, ..Txn::default() });
                }
                let (ops_mark, undo_mark) = {
                    let t = &self.txns[&conn];
                    (t.ops.len(), t.undo.len())
                };
                if others || own {
                    foot_start(Set { all: ddl, ..Set::default() });
                }
                self.st.touched.clear();
                self.same.clear();
                // An open transaction's changes to kept totals are recorded,
                // so others' reads can take them away; a statement on its own
                // commits before anyone else reads.
                if !auto {
                    self.st.recording = Some(conn);
                }
                let bytes_before = self.st.bytes.as_ref().map(Stored::now);
                let mut result = self.change_kept(change, fill, ops_mark).and_then(|o| self.check_sums().map(|_| o));
                // Past the size limit, only statements that shrink what is stored go on.
                let grew = self.st.bytes.as_ref().map(Stored::now).zip(bytes_before).map_or(0, |(now, before)| now - before);
                let net = if auto { 0 } else { self.txns[&conn].net };
                let held = if auto { 0 } else { held_for(net + grew) - held_for(net) };
                if let (Ok(_), Some(limit), Some(all)) = (&result, self.size_limit, self.st.bytes.as_ref().map(Stored::all)) {
                    let now = all + held;
                    if grew + held > 0 && now as u64 > limit {
                        result = Err(Error::Full(format!(
                            "The table is full: the database would take about {:.1} MB, and its limit is {:.1} MB. Delete rows, or raise SERVER_MAX_MB",
                            now as f64 / 1048576.0,
                            limit as f64 / 1048576.0
                        )));
                    }
                }
                self.st.touched.clear();
                let foot = foot_take();
                // What it wrote: kept by an open transaction, and compared
                // with what others hold.
                let wrote = if result.is_ok() && (others || !auto) { self.writes_of(&self.txns[&conn].undo[undo_mark..]) } else { Set::default() };
                // It needs a row this transaction has only added to: the row is
                // taken for it first, and the statement runs again.
                // For what it meets, a row found and left as it was is one
                // written. Held, it is a row locked: others' reads go on.
                let (mut asks, mut same) = (None, Set::default());
                if !auto && result.is_ok() && !self.same.is_empty() {
                    let mut all = wrote.clone();
                    for key in self.same.drain(..) {
                        all.wrote(&key);
                        same.rows.insert(*key.last().expect("a key"));
                    }
                    asks = Some(all);
                }
                let asked = asks.as_ref().unwrap_or(&wrote);
                let mine = own && (self.reads_own(conn, foot.as_ref()) || adds::writes_meet_adds(asked, &self.txns[&conn].owes));
                if let Some(f) = foot {
                    // A refusal counts too: it may come from a change not yet committed.
                    let on = self.blockers_as(conn, &f, asked, adding && same.is_empty());
                    if !on.is_empty() {
                        self.want(conn, asked);
                        result = Err(Error::Blocked(on));
                    }
                }
                if result.is_err() || mine {
                    // The statement is all or nothing.
                    let t = self.txns.get_mut(&conn).unwrap();
                    let undo: Vec<Undo> = t.undo.drain(undo_mark..).collect();
                    t.ops.truncate(ops_mark);
                    self.st.undo_all(undo);
                    self.st.recording = None;
                    if auto {
                        self.txns.remove(conn);
                    }
                    if let Err(Error::Blocked(on)) = result {
                        return Err(self.blocked(conn, on));
                    }
                    if mine {
                        let stmt = match (copy, fill) {
                            (Some(s), _) => s,
                            (None, Some(f)) => crate::sql::bind(&f.shape.stmt, &f.values).map_err(Error::Refused)?,
                            (None, None) => unreachable!("no shape, so there is a copy"),
                        };
                        self.settle_adds(conn, true)?;
                        return self.run_inner(conn, stmt, locking, fill);
                    }
                    return result;
                }
                self.st.recording = None;
                if auto {
                    self.commit(conn)?;
                } else {
                    if let Some(b) = self.st.bytes.as_ref().filter(|_| grew != 0) {
                        b.hold(held);
                        self.txns.get_mut(&conn).expect("open").net = net + grew;
                    }
                    self.txns.hold(conn, |t| t.wrote.extend(wrote));
                    if !same.is_empty() {
                        self.txns.hold(conn, |t| t.locked.extend(same));
                    }
                }
                result
            }
        }
    }

    /// The other connections' transactions stop waiting for this one.
    fn ended(&mut self, conn: Conn) {
        no_longer_waited_for(&mut self.waits, conn);
    }

    fn rollback(&mut self, conn: Conn) {
        if let Some(t) = self.txns.remove(conn) {
            if !t.wrote.is_empty() || !t.locked.is_empty() || !t.owes.is_empty() {
                self.ends += 1;
            }
            self.st.undo_all(t.undo);
            self.st.bytes.iter().for_each(|b| b.ended(t.net));
        }
        self.st.forget(conn);
        self.ended(conn);
        if self.txns.is_empty() {
            // A checkpoint may be due that waited for it.
            self.rows_turn.none_are_open();
        }
    }

    fn commit(&mut self, conn: Conn) -> R<()> {
        let settled = self.settled(conn, false)?;
        let Some(mut t) = settled.or_else(|| self.txns.remove(conn)) else { return Ok(()) };
        self.st.bytes.iter().for_each(|b| b.ended(t.net));
        if !t.wrote.is_empty() || !t.locked.is_empty() || !t.owes.is_empty() {
            self.ends += 1;
        }
        self.st.forget(conn);
        self.ended(conn);
        if t.ops.is_empty() {
            return Ok(());
        }
        // Turned away before it got here; this is for a way in no one thought of.
        if self.read_only {
            self.st.undo_all(t.undo);
            return refuse("this database follows another and takes no changes of its own");
        }
        if let Some(log) = &self.log {
            if let Err(e) = log.commit(encode_ops(&t.ops)) {
                self.st.undo_all(t.undo);
                return Err(Error::Log(e));
            }
        }
        // Small ones only: a large transaction's are given back.
        if t.ops.capacity() <= SPARE && t.undo.capacity() <= SPARE {
            t.ops.clear();
            t.undo.clear();
            self.spare = (t.ops, t.undo);
        }
        self.maybe_checkpoint();
        Ok(())
    }

    fn push(&mut self, op: Op) -> R<()> {
        self.push_as(op, false)
    }

    /// `push`; `there`: the operation is a change to a row just found.
    fn push_as(&mut self, op: Op, there: bool) -> R<()> {
        // Every row a statement changes counts toward its time limit, as
        // every row it looks at does: an UPDATE of every row finds them
        // quickly and spends its time here.
        self.st.tick()?;
        let u = match &op {
            Op::Put { key, row } => self.st.put_row(key, row, there),
            op => self.st.apply(op),
        }
        .map_err(|m| if m.starts_with(DUPLICATE) { Error::Key(1062, m) } else { Error::Refused(m) })?;
        let t = self.txns.get_mut(&self.cur).unwrap();
        t.undo.push(u);
        t.ops.push(op);
        Ok(())
    }

    /// `change`, by what is kept for an UPDATE or a DELETE by id where there is something.
    fn change_kept(&mut self, stmt: Stmt, fill: Option<&Fill>, ops_mark: usize) -> R<Output> {
        let found = match stmt {
            Stmt::Update { .. } => self.point(fill),
            Stmt::Delete { .. } => self.point_gone(fill),
            _ => None,
        };
        let Some(found) = found else { return self.change(stmt, fill) };
        if kept_check() {
            // Both ways: they must come to the same change, counts and refusals.
            let was = self.plans.read().unwrap_or_else(|e| e.into_inner()).get(&fill.expect("found by it").shape.id).cloned();
            let out = self.change(stmt, fill);
            let made = &self.txns[&self.cur].ops[ops_mark..];
            let same = match (&found, &out) {
                (Ok(f), Ok(o)) => match f {
                    Found::None => made.is_empty() && *o == Db::done(),
                    Found::Same(..) => made.is_empty() && *o == Output::Done { affected: 0, last_id: None, matched: 1 },
                    Found::Gone(k) => *o == Output::Done { affected: 1, last_id: None, matched: 1 } && matches!(made, [Op::Del { key }] if key == k),
                    // A column stamped with the time may be a moment later.
                    Found::Change(k, r) => {
                        let stamped = was.and_then(|w| w.point.get().map(|p| p.t.clone())).is_some_and(|t| t.columns.iter().any(|c| c.on_update.is_some()));
                        *o == Output::Done { affected: 1, last_id: None, matched: 1 } && matches!(made, [Op::Put { key, row }] if key == k && (stamped || row == r))
                    }
                },
                // What is refused only as the row is stored (a unique value there already) is found by `push`.
                (Ok(Found::Change(..)), Err(Error::Key(1062, _))) => true,
                (Err(a), Err(b)) => a.to_string() == b.to_string(),
                _ => false,
            };
            assert!(same, "a change by id through what is kept isn't the change: {fill:?}, {found:?}, {out:?}, {made:?}");
            return out;
        }
        self.litter = Some(stmt);
        Ok(match found? {
            Found::None => Db::done(),
            Found::Same(key) => {
                self.same.push(key);
                Output::Done { affected: 0, last_id: None, matched: 1 }
            }
            Found::Gone(key) => {
                self.push(Op::Del { key })?;
                Output::Done { affected: 1, last_id: None, matched: 1 }
            }
            Found::Change(key, row) => {
                self.push_as(Op::Put { key, row }, true)?;
                Output::Done { affected: 1, last_id: None, matched: 1 }
            }
        })
    }

    /// A statement run and done with, for whoever sent it to drop once the
    /// database is let go.
    #[doc(hidden)]
    pub fn litter(&mut self) -> Option<Stmt> {
        self.litter.take()
    }

    fn change(&mut self, stmt: Stmt, fill: Option<&Fill>) -> R<Output> {
        match stmt {
            Stmt::CreateTable { name, if_not_exists, mut parent, mut also, mut cols, mut indexes, comment, checks, next_id, mut owner_name, mut also_names, foreign, written, order, mut fks, id_name } => {
                if self.st.tables.contains_key(&name) {
                    return if if_not_exists { Ok(Output::Done { affected: 0, last_id: None, matched: 0 }) } else { refuse(format!("table {name} already exists")) };
                }
                let mut keys = Vec::new();
                for f in foreign {
                    let def = cols.iter().find(|d| Some(&d.name) == f.cols.first()).cloned();
                    let target = self.key_target(&name, &f, &cols, &indexes);
                    let kind = self.link_kind(&name, &parent, &also, &f, def.as_ref());
                    take_foreign(&name, &f, kind, &mut parent, &mut owner_name, &mut also, &mut also_names, &mut cols, &mut indexes, &mut keys, target)?;
                    fks.extend(f.name.map(|n| (n, f.cols[0].clone())));
                }
                let mut t = self.check_create(name, parent, also, (owner_name, also_names, id_name), cols, comment, checks, None)?;
                t.shown = declared(&visible(&self.st.tables, &t), written.iter().cloned());
                t.fks = named_fks(fks, &written)?;
                t.keys = keys;
                t.order = tidy_order(&self.st.tables, &t, order);
                let tname = t.name.clone();
                self.push(Op::Create(t))?;
                let idn = self.st.tables[&tname].row_name().to_string();
                for ix in indexes.into_iter().filter_map(|ix| without_id(ix, &idn)) {
                    self.push(Op::Index { table: tname.clone(), name: ix.name, cols: ix.cols, unique: ix.unique })?;
                }
                if let Some(next) = next_id {
                    self.push(Op::NextId { table: tname, next })?;
                }
                Ok(Output::Done { affected: 0, last_id: None, matched: 0 })
            }
            Stmt::CreateIndex { table, index, if_not_exists } => {
                let t = self.get_table(&table)?;
                let Some(IndexDef { name, cols, unique }) = without_id(index, t.row_name()) else { return Ok(Db::done()) };
                if self.st.indexes[&t.tag].iter().any(|i| i.name == name) && if_not_exists {
                    return Ok(Output::Done { affected: 0, last_id: None, matched: 0 });
                }
                self.push(Op::Index { table, name, cols, unique })?;
                Ok(Output::Done { affected: 0, last_id: None, matched: 0 })
            }
            Stmt::DropIndex { table, name } => {
                self.get_table(&table)?;
                self.push(Op::DropIndex { table, name })?;
                Ok(Output::Done { affected: 0, last_id: None, matched: 0 })
            }
            Stmt::DropTable { name, if_exists } => {
                if !self.st.tables.contains_key(&name) {
                    return if if_exists { Ok(Output::Done { affected: 0, last_id: None, matched: 0 }) } else { refuse(format!("there's no table {name}")) };
                }
                for t in self.st.tables.values() {
                    if t.parent.as_deref() == Some(&name) {
                        return refuse(format!("{} is IN {name}: drop {} first", t.name, t.name));
                    }
                    if t.also.contains(&name) && t.name != name {
                        return refuse(format!("{} links to {name} with ALSO: drop {} first", t.name, t.name));
                    }
                    if let Some(k) = t.keys.iter().find(|k| k.to == name && t.name != name && !self.loose) {
                        return refuse(format!("{}.{} is a foreign key to {name}: drop it, or {}, first", t.name, k.col, t.name));
                    }
                }
                self.push(Op::Drop(name))?;
                Ok(Output::Done { affected: 0, last_id: None, matched: 0 })
            }
            Stmt::CreateTop { name, on, child, col, within } => {
                self.push(Op::Top { name, on, child, col, within })?;
                Ok(Output::Done { affected: 0, last_id: None, matched: 0 })
            }
            Stmt::CreateProcedure { name, text, if_not_exists } => {
                if self.st.procs.contains_key(&name) {
                    return if if_not_exists { Ok(Db::done()) } else { Err(Error::Routine(1304, format!("PROCEDURE {name} already exists"))) };
                }
                self.push(Op::Routine { name, text: Some(text) })?;
                Ok(Db::done())
            }
            Stmt::DropProcedure { name, if_exists } => {
                if !self.st.procs.contains_key(&name) {
                    return if if_exists { Ok(Db::done()) } else { Err(Error::Routine(1305, format!("PROCEDURE {name} does not exist"))) };
                }
                self.push(Op::Routine { name, text: None })?;
                Ok(Db::done())
            }
            Stmt::DropTop { name } => {
                self.push(Op::DropTop { name })?;
                Ok(Output::Done { affected: 0, last_id: None, matched: 0 })
            }
            Stmt::SetNextId { table, next } => {
                self.get_table(&table)?;
                self.push(Op::NextId { table, next })?;
                Ok(Output::Done { affected: 0, last_id: None, matched: 0 })
            }
            Stmt::Alter { table, actions, written } => self.alter(&table, actions, written),
            Stmt::RenameTable(pairs) => {
                for (from, to) in pairs {
                    self.get_table(&from)?;
                    self.push(Op::Rename { from, to })?;
                }
                Ok(Output::Done { affected: 0, last_id: None, matched: 0 })
            }
            Stmt::Truncate(table) => {
                self.get_table(&table)?;
                let out = self.delete(None, &From::Table { name: table, alias: None }, None, None)?;
                // MySQL answers TRUNCATE with 0 rows affected.
                let _ = out;
                Ok(Output::Done { affected: 0, last_id: None, matched: 0 })
            }
            Stmt::Insert { table, cols, source, on_dup, ignore } => self.insert(&table, cols, source, on_dup, ignore),
            Stmt::UpdateMany { from, groups, filter } => self.update_many(&from, groups, filter),
            Stmt::Update { target, from, sets, filter } => self.update(target.as_deref(), &from, sets, filter, fill),
            Stmt::Delete { target, from, filter } => self.delete(target.as_deref(), &from, filter, fill),
            _ => unreachable!(),
        }
    }

    /// What a foreign key names, if its table is there; `cols` and `indexes`
    /// are those of the table being made or changed, which it may name itself.
    fn key_target(&self, table: &str, f: &ForeignDef, cols: &[ColDef], indexes: &[IndexDef]) -> Option<Target> {
        let [to] = f.to.as_slice() else { return Some(Target::Unfit) };
        if f.table == table {
            // The table being made: a key to its own counting key under
            // another name isn't followed here.
            let own = cols.iter().any(|c| c.name == "id");
            return Some(target_of_key(if own { "_row" } else { "id" }, to, |c| cols.iter().find(|d| d.name == c).map(|d| d.ty.clone()), |c| indexes.iter().any(|i| i.unique && i.cols == [c])));
        }
        let t = self.st.tables.get(&f.table)?;
        Some(target_of_key(t.row_name(), to, |c| t.columns.iter().find(|d| d.name == c).map(|d| d.ty.clone()), |c| self.st.indexes[&t.tag].iter().any(|i| i.unique && i.cols == [c])))
    }

    /// What a MySQL foreign key on `table` can be here: `Some(true)` its
    /// owner (IN, deletes cascade), `Some(false)` a link (ALSO, deletes are
    /// refused), `None` neither, so a plain column. A link is one NOT NULL
    /// column to another table's id; the owner, the first that cascades.
    fn link_kind(&self, table: &str, parent: &Option<String>, also: &[String], f: &ForeignDef, col: Option<&ColDef>) -> Option<bool> {
        let c = col?;
        // With key checks off a dump is being loaded: its tables and rows come
        // in any order, and may replace ones there are, which links don't allow.
        if self.loose || f.plain || f.cols.len() != 1 || f.to.len() != 1 || f.table == table || c.nullable || c.generated.is_some() {
            return None;
        }
        // The target must be there, and not below this table: owners don't go round in a loop.
        let target = self.st.tables.get(&f.table)?;
        if target.own_id() || f.to[0] != target.row_name() {
            return None;
        }
        if chain(&self.st.tables, target).iter().any(|a| a == table) {
            return None;
        }
        let above: Vec<String> = match parent {
            Some(p) => {
                let mut v = chain(&self.st.tables, self.st.tables.get(p)?);
                v.push(p.clone());
                v
            }
            None => Vec::new(),
        };
        match f.on_delete.as_str() {
            // A table can't be both an owner, at any level, and a link.
            "cascade" if parent.is_none() && !also.contains(&f.table) && !chain(&self.st.tables, target).iter().any(|a| also.contains(a)) => Some(true),
            // Another key that cascades is one on an ordinary column: a link refuses the delete.
            "restrict" if !above.contains(&f.table) && !also.contains(&f.table) => Some(false),
            _ => None,
        }
    }

    /// Whether a table and every table below it have no rows.
    fn below_empty(&self, name: &str) -> bool {
        self.st.below(name).iter().all(|x| self.st.ids[&self.st.tables[x].tag].is_empty())
    }

    /// A table's definition checked whole. `replacing`: the tag of the table
    /// ALTER TABLE is redefining, whose CHECK names it may keep.
    #[allow(clippy::too_many_arguments)]
    fn check_create(&self, name: String, parent: Option<String>, also: Vec<String>, names: (Option<String>, Vec<Option<String>>, Option<String>), cols: Vec<ColDef>, comment: Option<String>, table_checks: Vec<(Option<String>, String)>, replacing: Option<u32>) -> R<Table> {
        let (owner_name, also_names, id_name) = names;
        if !also_names.is_empty() && also_names.len() != also.len() {
            return refuse("a name is needed for each ALSO link, or for none");
        }
        if owner_name.is_some() && parent.is_none() {
            return refuse(format!("{name} has no owner to name the link of"));
        }
        if let Some(p) = &parent {
            if !self.st.tables.contains_key(p) {
                return refuse(format!("{name} can't be IN {p}: there's no table {p}"));
            }
            if p == &name {
                return refuse(format!("{name} can't be IN itself"));
            }
            if self.st.tables[p].own_id() {
                return refuse(format!("{name} can't be IN {p}, whose id is its own: write a FOREIGN KEY to {p}(id)"));
            }
        }
        let probe = Table {
            name: name.clone(), tag: 0, parent: parent.clone(), also: also.clone(), columns: Vec::new(), comment: None, checks: Vec::new(),
            owner_name: owner_name.clone(), also_names: also_names.clone(), shown: Vec::new(), fks: Vec::new(), keys: Vec::new(), order: Vec::new(), id_name: id_name.clone(),
        };
        let above_kept = self.st.tables.meta(&probe);
        let above = &above_kept.chain;
        if above.len() >= 32 {
            return refuse("a table can be at most 32 levels deep");
        }
        // The columns made for the table: id, its owners', its links'.
        let own_id = id_name.is_none() && cols.iter().any(|c| c.name == "id");
        let made: Vec<String> = visible(&self.st.tables, &probe).into_iter().map(|v| if v.src == Src::Id && own_id { "_row".to_string() } else { v.name }).collect();

        for a in &also {
            if !self.st.tables.contains_key(a) {
                return refuse(format!("{name} can't link to {a} with ALSO: there's no table {a}"));
            }
            if self.st.tables[a].own_id() {
                return refuse(format!("{name} can't link to {a} with ALSO, whose id is its own: write a FOREIGN KEY to {a}(id)"));
            }
            if a == &name {
                return refuse(format!("{name} can't link to itself with ALSO yet"));
            }
            if parent.as_deref() == Some(a.as_str()) || above.contains(a) {
                return refuse(format!("{name} is already owned by {a}: ALSO is for a second table"));
            }
            if also.iter().filter(|x| *x == a).count() > 1 {
                return refuse(format!("{name} names {a} twice"));
            }
        }
        let mut seen = BTreeSet::new();
        for m in &made {
            if !seen.insert(m.clone()) {
                return refuse(format!("{name} has two columns named {m}: give a link another name with AS"));
            }
        }
        let mut columns = Vec::new();
        // CHECKs in the order written, column ones first; unnamed ones get
        // MySQL's names, table_chk_1 and on.
        let mut checks: Vec<crate::catalog::Check> = Vec::new();
        let mut unnamed = 0;
        let all_checks: Vec<(Option<String>, String)> = cols.iter().flat_map(|c| c.checks.clone()).chain(table_checks).collect();
        for (n, sql) in all_checks {
            let n = match n {
                Some(n) => n,
                None => {
                    unnamed += 1;
                    format!("{name}_chk_{unnamed}")
                }
            };
            if checks.iter().any(|c| c.name == n) || self.st.tables.values().any(|t| Some(t.tag) != replacing && t.checks.iter().any(|c| c.name == n)) {
                return refuse(format!("there's already a check named {n}"));
            }
            checks.push(crate::catalog::Check { name: n, sql });
        }
        for c in cols {
            if !seen.insert(c.name.clone()) {
                return if made.contains(&c.name) {
                    refuse(format!("{} is made for you: leave it out", c.name))
                } else {
                    refuse(format!("column {} is named twice", c.name))
                };
            }
            let default = match &c.default {
                None => None,
                Some(Value::Null) => {
                    if !c.nullable {
                        return refuse(format!("column {} is NOT NULL and its default is NULL", c.name));
                    }
                    None
                }
                Some(v) => Some(fit(v, &c.ty).map_err(|e| Error::Refused(format!("the default for {}: {e}", c.name)))?),
            };
            columns.push(Column { name: c.name, ty: c.ty, nullable: c.nullable, default, comment: c.comment, generated: c.generated, now: c.now, on_update: c.on_update });
        }
        let t = Table { name, tag: self.st.next_tag.max(1), parent, also, columns, comment, checks, owner_name, also_names, shown: Vec::new(), fks: Vec::new(), keys: Vec::new(), order: Vec::new(), id_name };
        query::compile(&self.st, &t)?;
        Ok(t)
    }

    /// Fill in a row's worked-out columns, then hold it to the table's
    /// CHECKs on its own columns.
    fn finish_row(&self, t: &Table, key: &Key, row: &mut Row) -> R<()> {
        let Some(c) = self.st.compiled.get(&t.tag) else { return Ok(()) };
        if c.gens.is_empty() && c.checks.is_empty() {
            return Ok(());
        }
        let vis_kept = self.st.tables.meta(t);
        let vis = &vis_kept.vis;
        let mut vals: Vec<Value> = vis.iter().map(|v| read_src(v.src, key, row)).collect();
        for (place, stored, b) in &c.gens {
            let col = &t.columns[stored - t.also.len()];
            let v = query::eval_row(&self.st, b, &vals)?;
            let v = fit(&v, &col.ty).map_err(|e| Error::Refused(format!("column {} is worked out as {}: {e}", col.name, describe(&v))))?;
            if v.is_null() && !col.nullable {
                return refuse(format!("column {} is NOT NULL and is worked out as NULL", col.name));
            }
            row[*stored] = v.clone();
            vals[*place] = v;
        }
        for (name, b) in &c.checks {
            if !query::check_passes(query::eval_row(&self.st, b, &vals)?, name)? {
                return refuse(format!("check {name} is violated"));
            }
        }
        Ok(())
    }

    /// Hold the totals the statement changed to the CHECKs on totals.
    fn check_sums(&mut self) -> R<()> {
        let mut touched = std::mem::take(&mut self.st.touched);
        touched.sort();
        touched.dedup();
        self.st.note(|s| s.places.extend(touched.iter().cloned()));
        for (tag, scope) in touched {
            let Some(c) = self.st.compiled.get(&tag) else { continue };
            for sc in &c.sums {
                let total = match self.st.kept.get(&(tag, scope.clone())) {
                    None => Some(0),
                    Some(ty) if ty.cols[sc.pos].0 == 0 => Some(0),
                    Some(ty) => ty.cols[sc.pos].1,
                };
                if !sc.holds(total).map_err(Error::Refused)? {
                    let t = self.st.table_of_tag(tag).unwrap();
                    let owner = t.parent.clone().unwrap();
                    let shown = describe(&Value::Dec { v: total.unwrap(), s: sc.scale });
                    return refuse(format!("check {} is violated: the {} of {owner} {} would total {shown}", sc.name, t.name, scope.last().unwrap().1));
                }
            }
        }
        Ok(())
    }

    fn get_table(&self, name: &str) -> R<Arc<Table>> {
        self.st.tables.get(name).cloned().ok_or_else(|| Error::Refused(format!("there's no table {name}")))
    }

    fn insert(&mut self, table: &str, cols: Option<Vec<String>>, source: InsertSource, on_dup: Option<Vec<(String, Expr)>>, ignore: bool) -> R<Output> {
        let t = self.get_table(table)?;
        if ignore {
            // Each row by itself; one that breaks a key is left out.
            let rows: Vec<Vec<Expr>> = match source {
                InsertSource::Values(rows) => rows,
                InsertSource::Query(q) => query::run(&self.st, &q)?.1.into_iter().map(|r| r.into_iter().map(Expr::Lit).collect()).collect(),
            };
            let (mut affected, mut last_id, mut matched, mut made) = (0, None, 0, None);
            for r in rows {
                match self.insert(table, cols.clone(), InsertSource::Values(vec![r]), on_dup.clone(), false) {
                    Ok(Output::Done { affected: a, last_id: l, matched: m }) => {
                        affected += a;
                        matched += m;
                        last_id = l.or(last_id);
                        made = made.or(self.made_id);
                    }
                    Err(Error::Key(1062 | 1452, _)) => {}
                    Err(e) => return Err(e),
                    Ok(o) => return Ok(o),
                }
            }
            return Ok(Output::Done { affected, last_id: made.or(last_id), matched });
        }
        let vis_kept = self.st.tables.meta(&t);
        let vis = &vis_kept.vis;
        let above = &vis_kept.chain;
        let dup_targets = match &on_dup {
            Some(sets) => Some(self.set_targets(&t, vis, above, sets)?),
            None => None,
        };
        // Where VALUES says DEFAULT: those values count as not given.
        let defaults: Vec<Vec<bool>> = match &source {
            InsertSource::Values(rows) => rows.iter().map(|r| r.iter().map(|e| matches!(e, Expr::Default)).collect()).collect(),
            InsertSource::Query(_) => Vec::new(),
        };
        // A column's bare name as a value is that column's default, as in
        // MySQL: `VALUES (uid, address)` where a procedure meant a variable.
        let source = match source {
            InsertSource::Values(mut rows) => {
                for e in rows.iter_mut().flatten() {
                    if let Expr::Col(None, n) = e {
                        if let Some(c) = t.columns.iter().find(|c| c.name == *n) {
                            *e = Expr::Lit(c.default.clone().unwrap_or(Value::Null));
                        }
                    }
                }
                InsertSource::Values(rows)
            }
            q => q,
        };
        // Every value is worked out before the first row goes in.
        let rows = match source {
            InsertSource::Values(rows) => match plain_values(rows) {
                Ok(rows) => rows,
                Err(rows) => query::values(&self.st, &rows)?,
            },
            InsertSource::Query(q) => query::run(&self.st, &q)?.1,
        };
        let positions = positions(&t, vis, cols.as_deref(), &rows)?;
        let mut last_id = None;
        self.made_id = None;
        let (mut affected, mut matched) = (0, 0);
        for (r, vals) in rows.into_iter().enumerate() {
            // VALUES (): every column takes its default, whatever the columns named.
            if vals.len() != positions.len() && !vals.is_empty() {
                return refuse(format!("{} values given for {} columns", vals.len(), positions.len()));
            }
            let mut given: Vec<Option<Value>> = vec![None; vis.len()];
            for (k, (v, &i)) in vals.into_iter().zip(&positions).enumerate() {
                if defaults.get(r).and_then(|d| d.get(k)) != Some(&true) {
                    given[i] = Some(v);
                }
            }
            // The owner: the direct parent's id decides the key; any higher
            // owner given must agree with it.
            let mut key = Key::new();
            if let Some(p) = &t.parent {
                let pi = vis.iter().position(|v| v.src == Src::Owner(above.len() - 1)).unwrap();
                let pid = match &given[pi] {
                    None | Some(Value::Null) => return refuse(format!("{table} is IN {p}: give {}", vis[pi].name)),
                    Some(v) => as_id(v, &vis[pi].name)?,
                };
                let pt = &self.st.tables[p];
                self.st.note(|s| {
                    s.there.insert((pt.tag, pid));
                });
                key = self.st.ids[&pt.tag].get(&pid).map(|k| k.into_owned()).ok_or_else(|| Error::Key(1452, format!("there's no {p} with id {pid}")))?;
                for (d, a) in above.iter().enumerate().take(above.len() - 1) {
                    let ai = vis.iter().position(|v| v.src == Src::Owner(d)).unwrap();
                    if let Some(v) = &given[ai] {
                        if !v.is_null() && as_id(v, &format!("{a}_id"))? != key[d].1 {
                            return refuse(format!("{p} {pid} belongs to {a} {}, not {}", key[d].1, describe(v)));
                        }
                    }
                }
            }
            let (mut taken, mut given_id) = (None, false);
            let id = match &given[0] {
                None | Some(Value::Null) => self.st.free_id(t.tag),
                Some(v) if self.zero_is_next && fit(v, &ID_TYPE).is_ok_and(|v| v == Value::Int(0)) => self.st.free_id(t.tag),
                Some(v) => {
                    let id = as_id(v, t.row_name())?;
                    given_id = true;
                    self.st.note(|s| {
                        s.rows.insert((t.tag, id));
                    });
                    if self.st.ids[&t.tag].contains_key(&id) {
                        if on_dup.is_none() {
                            return Err(Error::Key(1062, format!("{DUPLICATE}'{id}' for key '{table}.PRIMARY' ({table} already has a row with id {id})")));
                        }
                        taken = Some(id);
                    }
                    id
                }
            };
            if id > i64::MAX as u64 {
                return refuse(format!("{table} has run out of ids"));
            }
            key.push((t.tag, id));
            let row = self.made_row(&t, vis, &key, &given)?;
            if let (Some(sets), Some(targets)) = (&on_dup, &dup_targets) {
                // A row with the same id or the same values in a unique index
                // is there already: change it as ON DUPLICATE KEY UPDATE says.
                let clash = taken.or_else(|| self.st.unique_owner(t.tag, &key, &row));
                if let Some(old) = clash {
                    // VALUES(c) is the value the new row would have had.
                    let mut would: HashMap<String, Value> = HashMap::new();
                    for (i, v) in vis.iter().enumerate() {
                        let x = match v.src {
                            Src::Id => Value::Int(id as i64),
                            Src::Col(j) | Src::Link(j) => row[j].clone(),
                            Src::Owner(d) => Value::Int(key[d].1 as i64),
                        };
                        would.insert(v.name.clone(), x);
                        let _ = i;
                    }
                    let mut f = |e: &Expr| -> Result<Option<Expr>, String> {
                        if let Expr::Func(n, a) = e {
                            if n == "values" {
                                return match a.as_slice() {
                                    [Expr::Col(None, c)] => would.get(c).cloned().map(|v| Some(Expr::Lit(v))).ok_or_else(|| format!("{table} has no column {c}")),
                                    _ => Err("VALUES() takes a column of the table".into()),
                                };
                            }
                        }
                        Ok(None)
                    };
                    let exprs: Vec<Expr> = sets.iter().map(|(_, e)| crate::sql::map_expr(e, &mut f)).collect::<Result<_, _>>().map_err(Error::Refused)?;
                    let id_is = Expr::Cmp("=", Box::new(Expr::Col(None, t.row_name().into())), Box::new(Expr::Lit(Value::Int(old as i64))));
                    let from = From::Table { name: table.to_string(), alias: None };
                    let found = query::rows_of(&self.st, &from, table, Some(&id_is), &exprs.iter().collect::<Vec<_>>())?;
                    for (oid, new_vals) in found {
                        if self.apply_sets(&t, vis, above, targets, oid, new_vals)? {
                            affected += 2;
                            matched += 2;
                        } else {
                            matched += 1;
                        }
                    }
                    continue;
                }
            }
            // MySQL looks for a duplicate before a missing row, and says so.
            if !t.keys.is_empty() {
                if let Some(m) = self.st.unique_clash(t.tag, &key, &row) {
                    return Err(Error::Key(1062, m));
                }
            }
            self.check_keys(&t, id, None, &row)?;
            self.push(Op::Put { key, row })?;
            // An id of the app's own isn't one MySQL would have made.
            last_id = (!t.own_id()).then_some(id);
            if !given_id {
                self.made_id = self.made_id.or(last_id);
            }
            affected += 1;
            matched += 1;
        }
        // The first id the engine made, as in MySQL: an app counts on from it. If it made none, the last given.
        Ok(Output::Done { affected, last_id: self.made_id.or(last_id), matched })
    }

    /// The row an INSERT stores for the values given, by visible column.
    fn made_row(&self, t: &Table, vis: &[Vis], key: &Key, given: &[Option<Value>]) -> R<Row> {
        let mut row: Row = Vec::with_capacity(t.also.len() + t.columns.len());
        for (i, v) in vis.iter().enumerate() {
            match v.src {
                Src::Link(j) => row.push(self.link_value(&t.also[j], &v.name, given[i].as_ref())?),
                Src::Col(j) => row.push(stored_value(&t.columns[j - t.also.len()], given[i].as_ref())?),
                _ => {}
            }
        }
        self.finish_row(t, key, &mut row)?;
        Ok(row)
    }

    /// Where each assignment goes among a table's visible columns, refusing
    /// the id, an owner above the direct one, and a column set twice.
    fn set_targets(&self, t: &Table, vis: &[Vis], above: &[String], sets: &[(String, Expr)]) -> R<Vec<usize>> {
        let mut targets: Vec<usize> = Vec::with_capacity(sets.len());
        for (name, _) in sets {
            let i = vis.iter().position(|v| &v.name == name).ok_or_else(|| Error::Refused(format!("{} has no column {name}", t.name)))?;
            if targets.contains(&i) {
                return refuse(format!("column {name} is set twice"));
            }
            match vis[i].src {
                Src::Col(j) if t.columns[j - t.also.len()].generated.is_some() => return refuse(format!("column {name} is worked out: it can't be set")),
                Src::Id => return refuse("ids can't be changed"),
                Src::Owner(d) if d + 1 < above.len() => return refuse(format!("{name} follows from {}_id: change that instead", above.last().unwrap())),
                _ => {}
            }
            targets.push(i);
        }
        Ok(targets)
    }

    /// Give one row new values for some of its visible columns. Whether it changed.
    fn apply_sets(&mut self, t: &Table, vis: &[Vis], above: &[String], targets: &[usize], id: u64, new_vals: Vec<Value>) -> R<bool> {
        let table = &t.name;
        let key = self.st.ids[&t.tag].get(&id).expect("an id has its key").into_owned();
        // Looked at where it lies: only the new row is a copy.
        let old = self.st.rows.get(&key).expect("an id has its row");
        let mut row = Row::clone(&old);
        let mut new_owner = None;
        for (&i, v) in targets.iter().zip(new_vals) {
            match vis[i].src {
                Src::Owner(_) => {
                    let p = above.last().unwrap();
                    if v.is_null() {
                        return refuse(format!("{table} is IN {p}: {p}_id can't be NULL"));
                    }
                    let pid = as_id(&v, &vis[i].name)?;
                    if pid != key[key.len() - 2].1 {
                        new_owner = Some(pid);
                    }
                }
                Src::Link(j) => row[j] = self.link_value(&t.also[j], &vis[i].name, Some(&v))?,
                Src::Col(j) => {
                    row[j] = column_value(&t.columns[j - t.also.len()], &v)?;
                }
                Src::Id => unreachable!(),
            }
        }
        // ON UPDATE CURRENT_TIMESTAMP: a row that changes gets the time, unless the UPDATE sets it.
        if row != *old || new_owner.is_some() {
            stamp_row(t, &mut row, &|j| targets.iter().any(|&i| vis[i].src == Src::Col(j)));
        }
        self.finish_row(t, &key, &mut row)?;
        self.check_keys(t, id, Some(&old), &row)?;
        // Kept only if rows elsewhere may name a value this one changes.
        let change = self.st.tables.meta(t).followed.then(|| (Row::clone(&old), row.clone()));
        match new_owner {
            None => {
                if row == *old {
                    drop(old);
                    self.same.push(key);
                    return Ok(false);
                }
                drop(old);
                self.push(Op::Put { key, row })?;
            }
            Some(pid) => {
                drop(old);
                let p = above.last().unwrap();
                let pt = &self.st.tables[p];
                self.st.note(|s| {
                    s.there.insert((pt.tag, pid));
                });
                let new_parent = self.st.ids[&pt.tag].get(&pid).map(|k| k.into_owned()).ok_or_else(|| Error::Key(1452, format!("there's no {p} with id {pid}")))?;
                self.move_subtree(&key, &new_parent, row)?;
            }
        }
        if let Some((old, new)) = change {
            self.follow(t, &old, &new)?;
        }
        Ok(true)
    }

    /// After a row's values change: rows elsewhere that name the old ones
    /// change with them (ON UPDATE CASCADE), or keep the change from being made.
    fn follow(&mut self, t: &Table, old: &Row, new: &Row) -> R<()> {
        let keys: Vec<(Arc<Table>, ForeignKey, usize)> = self
            .st
            .tables
            .values()
            .flat_map(|x| x.keys.iter().filter(|k| k.to == t.name && !self.st.by_row(k)).map(|k| (x.clone(), k.clone())).collect::<Vec<_>>())
            .filter_map(|(x, k)| t.columns.iter().position(|c| c.name == k.to_col).map(|i| (x, k, t.also.len() + i)))
            .filter(|(_, _, p)| old[*p] != new[*p] && !old[*p].is_null())
            .collect();
        for (x, k, p) in keys {
            let place = key_place(&x, &k).expect("a column");
            for key in self.st.naming(&x, &k, &old[p]) {
                if self.loose {
                    continue;
                }
                if !k.follows || new[p].is_null() {
                    return Err(Error::Key(1451, format!("{}.{} can't change from {}: rows of {} name it", t.name, k.to_col, describe(&old[p]), x.name)));
                }
                let was = self.st.rows.get(&key).expect("found by its key").into_owned();
                let mut row = was.clone();
                row[place] = fit(&new[p], &x.columns[place - x.also.len()].ty).map_err(|e| Error::Refused(format!("{}.{}: {e}", x.name, k.col)))?;
                self.finish_row(&x, &key, &mut row)?;
                self.push(Op::Put { key, row: row.clone() })?;
                self.follow(&x, &was, &row)?;
            }
        }
        Ok(())
    }

    /// Hold a row's foreign keys on ordinary columns, those that change, to
    /// the rows there are: each is NULL, an id that exists, or the row's own.
    fn check_keys(&self, t: &Table, id: u64, old: Option<&Row>, row: &Row) -> R<()> {
        if self.loose {
            return Ok(());
        }
        for k in &t.keys {
            let Some(j) = key_place(t, k) else { continue };
            if old.is_some_and(|o| o[j] == row[j]) {
                continue;
            }
            if row[j].is_null() {
                continue;
            }
            let Some(to) = self.st.tables.get(&k.to) else {
                return Err(Error::Key(1452, format!("column {} is a foreign key to {}, a table that isn't there", k.col, k.to)));
            };
            if !self.st.by_row(k) {
                // Its own value, in this same row, will do.
                let own = k.to == t.name && t.columns.iter().position(|c| c.name == k.to_col).is_some_and(|i| compare(&row[t.also.len() + i], &row[j]) == Ok(Some(std::cmp::Ordering::Equal)));
                if !own && self.st.holding(to, &k.to_col, &row[j]).is_none() {
                    return Err(Error::Key(1452, format!("there's no {} with {} {} (column {} is a foreign key to it)", k.to, k.to_col, describe(&row[j]), k.col)));
                }
                continue;
            }
            let Value::Int(n) = row[j] else { continue };
            if k.to == t.name && n == id as i64 {
                continue;
            }
            let there = u64::try_from(n).is_ok_and(|n| {
                self.st.note(|s| {
                    s.there.insert((to.tag, n));
                });
                self.st.ids[&to.tag].contains_key(&n)
            });
            if !there {
                return Err(Error::Key(1452, format!("there's no {} with id {n} (column {} is a foreign key to it)", k.to, k.col)));
            }
        }
        Ok(())
    }

    /// The value for an `ALSO` column: an id of a row that exists.
    fn link_value(&self, target: &str, col: &str, v: Option<&Value>) -> R<Value> {
        let id = match v {
            None | Some(Value::Null) => return refuse(format!("give {col}: every row links to a {target}")),
            Some(v) => as_id(v, col)?,
        };
        let tt = &self.st.tables[target];
        self.st.note(|s| {
            s.there.insert((tt.tag, id));
        });
        if !self.st.ids[&tt.tag].contains_key(&id) {
            return Err(Error::Key(1452, format!("there's no {target} with id {id}")));
        }
        Ok(Value::Int(id as i64))
    }

    /// UPDATE of several tables at once: every value is worked out from the
    /// rows as they were, then each table's rows change.
    fn update_many(&mut self, from: &From, groups: Vec<(String, Vec<(String, Expr)>)>, filter: Option<Expr>) -> R<Output> {
        let mut found = Vec::new();
        for (q, sets) in &groups {
            let (table, qual) = self.target_of(Some(q), from, &[])?;
            let t = self.get_table(&table)?;
            let vis = visible(&self.st.tables, &t);
            let above = chain(&self.st.tables, &t);
            let targets = self.set_targets(&t, &vis, &above, sets)?;
            if found.iter().any(|(x, ..): &(Arc<Table>, Vec<Vis>, Vec<String>, Vec<usize>, Vec<(u64, Vec<Value>)>)| x.tag == t.tag) {
                return refuse(format!("SET changes {table} under two names: change it in one"));
            }
            let exprs: Vec<&Expr> = sets.iter().map(|(_, e)| e).collect();
            let rows = query::rows_of(&self.st, from, &qual, filter.as_ref(), &exprs)?;
            found.push((t, vis, above, targets, rows));
        }
        let (mut affected, mut matched) = (0, 0);
        for (t, vis, above, targets, rows) in found {
            for (id, vals) in rows {
                affected += self.apply_sets(&t, &vis, &above, &targets, id, vals)? as u64;
                matched += 1;
            }
        }
        Ok(Output::Done { affected, last_id: None, matched })
    }

    fn update(&mut self, target: Option<&str>, from: &From, sets: Vec<(String, Expr)>, filter: Option<Expr>, fill: Option<&Fill>) -> R<Output> {
        let cols: Vec<&str> = sets.iter().map(|(c, _)| c.as_str()).collect();
        let (table, qual) = self.target_of(target, from, &cols)?;
        let t = self.get_table(&table)?;
        let meta = self.st.tables.meta(&t);
        let targets = self.set_targets(&t, &meta.vis, &meta.chain, &sets)?;
        if let Some(done) = self.bulk_update(&t, &meta, &targets, &qual, from, &sets, filter.as_ref())? {
            return Ok(done);
        }
        // Every SET sees the rows as they were before the statement. With a
        // join, a row that matches more than once is changed once.
        let exprs: Vec<&Expr> = sets.iter().map(|(_, e)| e).collect();
        let found = self.rows_for(from, &qual, filter.as_ref(), &exprs, fill)?;
        self.keep_point(&t, &meta, &targets, fill);
        let (mut affected, mut matched) = (0, 0);
        for (id, new_vals) in found {
            if self.apply_sets(&t, &meta.vis, &meta.chain, &targets, id, new_vals)? {
                affected += 1;
            }
            matched += 1;
        }
        Ok(Output::Done { affected, last_id: None, matched })
    }

    /// After an UPDATE has found its rows by the plan kept for its shape:
    /// keep where its values go too, if it is one `point` can run.
    fn keep_point(&self, t: &Arc<Table>, meta: &Meta, targets: &[usize], fill: Option<&Fill>) {
        let Some(k) = fill.and_then(|f| self.plans.read().unwrap_or_else(|e| e.into_inner()).get(&f.shape.id).cloned()) else { return };
        if k.point.get().is_some() || meta.followed || k.defs != self.st.defs() {
            return;
        }
        if !matches!(&k.what, Kept::Rows(p) if p.only_tag() == Some(t.tag)) {
            return;
        }
        let to: Option<Vec<usize>> = targets.iter().map(|&i| if let Src::Col(j) = meta.vis[i].src { Some(j) } else { None }).collect();
        if let (Some(to), Kept::Rows(p)) = (to, &k.what) {
            let adds = self.terms(t, meta, p, &to);
            let _ = k.point.set(Point { t: t.clone(), to, adds });
        }
    }

    /// An UPDATE of one row by its id, through what is kept for its shape:
    /// what `update` would do, found out and not done. None if nothing is
    /// kept for it, or it isn't one of these with these values.
    fn point(&self, fill: Option<&Fill>) -> Option<R<Found>> {
        let f = fill.filter(|f| self.keeping && f.shape.plannable)?;
        let k = self.plans.read().unwrap_or_else(|e| e.into_inner()).get(&f.shape.id).cloned()?;
        let (Kept::Rows(p), Some(at)) = (&k.what, k.point.get()) else { return None };
        if !p.runs_kept(&f.values) || k.defs != self.st.defs() || k.uses.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= KEPT_USES {
            return None;
        }
        Some(self.point_row(p, at, &f.values))
    }

    /// After a DELETE has found its rows by the plan kept for its shape: keep
    /// its table, if `point_gone` can run it. No table is IN it, ALSO links to
    /// it or has a foreign key on it, itself included: a row of it goes alone.
    fn keep_alone(&self, t: &Arc<Table>, fill: Option<&Fill>) {
        let Some(k) = fill.and_then(|f| self.plans.read().unwrap_or_else(|e| e.into_inner()).get(&f.shape.id).cloned()) else { return };
        if k.alone.get().is_some() || k.defs != self.st.defs() || !matches!(&k.what, Kept::Rows(p) if p.only_tag() == Some(t.tag) && p.one_row().is_some()) {
            return;
        }
        let names = |x: &Table| x.parent.as_deref() == Some(&t.name) || x.also.contains(&t.name) || x.keys.iter().any(|k| k.to == t.name);
        if !self.st.tables.values().any(|x| names(x)) {
            let _ = k.alone.set(t.clone());
        }
    }

    /// A DELETE of one row by its id, through what is kept for its shape:
    /// what `delete` would do, found out and not done. None as for `point`.
    fn point_gone(&self, fill: Option<&Fill>) -> Option<R<Found>> {
        let f = fill.filter(|f| self.keeping && f.shape.plannable)?;
        let k = self.plans.read().unwrap_or_else(|e| e.into_inner()).get(&f.shape.id).cloned()?;
        let (Kept::Rows(p), Some(t)) = (&k.what, k.alone.get()) else { return None };
        if !p.runs_kept(&f.values) || k.defs != self.st.defs() || k.uses.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= KEPT_USES {
            return None;
        }
        let key = match query::run_point(&self.st, t.tag, p, &f.values) {
            Ok(Some((key, ..))) => key.into_owned(),
            Ok(None) => return Some(Ok(Found::None)),
            Err(e) => return Some(Err(e)),
        };
        // Nothing under it or naming it to be noted: there can't be any.
        Some(Ok(Found::Gone(key)))
    }

    /// The new row as `apply_sets` makes it, for columns only.
    fn point_row(&self, p: &query::RowsPlan, at: &Point, values: &[Value]) -> R<Found> {
        let t = &at.t;
        let Some((key, old, new)) = query::run_point(&self.st, t.tag, p, values)? else { return Ok(Found::None) };
        let row = self.with_new(at, &key, &old, new)?;
        self.check_keys(t, key.last().expect("a key").1, Some(&old), &row)?;
        Ok(if row == *old { Found::Same(key.into_owned()) } else { Found::Change(key.into_owned(), row) })
    }

    /// The row `point_row` makes, for a small write: the row as it is, given.
    /// None if it doesn't pass the statement's conditions.
    fn new_row(&self, p: &query::RowsPlan, at: &Point, values: &[Value], key: &Key, old: &Row) -> R<Option<Row>> {
        query::point_values(&self.st, p, values, key, old)?.map(|new| self.with_new(at, key, old, new)).transpose()
    }

    /// A row with new values for the columns set, and all that follows from them in it.
    fn with_new(&self, at: &Point, key: &Key, old: &Row, new: Vec<Value>) -> R<Row> {
        let t = &at.t;
        let mut row = Row::clone(old);
        for (&j, v) in at.to.iter().zip(new) {
            row[j] = column_value(&t.columns[j - t.also.len()], &v)?;
        }
        if row != *old {
            stamp_row(t, &mut row, &|j| at.to.contains(&j));
        }
        self.finish_row(t, key, &mut row)?;
        Ok(row)
    }

    /// An UPDATE as one bulk rule, or None if it has to change its
    /// rows one by one: `bulk.rs` says which can be.
    #[allow(clippy::too_many_arguments)]
    fn bulk_update(&mut self, t: &Table, meta: &Meta, targets: &[usize], qual: &str, from: &From, sets: &[(String, Expr)], filter: Option<&Expr>) -> R<Option<Output>> {
        if !self.bulk_on || !matches!(from, From::Table { .. }) {
            return Ok(None);
        }
        let (tag, links) = (t.tag, t.also.len());
        if !self.st.compiled.get(&tag).is_some_and(|c| c.gens.is_empty() && c.checks.is_empty() && c.sums.is_empty()) {
            return Ok(None);
        }
        let place = |e: &Expr| -> Option<Src> {
            let Expr::Col(q, n) = e else { return None };
            q.as_ref().is_none_or(|q| q == qual).then(|| meta.vis.iter().find(|v| &v.name == n).map(|v| v.src)).flatten()
        };
        let mut rule = Rule::default();
        for (&i, (_, e)) in targets.iter().zip(sets) {
            let Src::Col(p) = meta.vis[i].src else { return Ok(None) };
            let c = &t.columns[p - links];
            let Some(change) = bulk_change(e, c, &|e| place(e) == Some(Src::Col(p))) else { return Ok(None) };
            rule.sets.push((p, change));
        }
        let is_set = |p: usize| rule.sets.iter().any(|(x, _)| *x == p);
        // Values another row may name, or that name another row, or that must differ.
        if t.keys.iter().any(|k| key_place(t, k).is_none_or(is_set))
            || self.st.indexes[&tag].iter().any(|ix| ix.unique && ix.srcs.iter().any(|s| matches!(*s, Src::Col(p) if is_set(p))))
            || (meta.followed && self.st.tables.values().flat_map(|x| &x.keys).any(|k| k.to == t.name && t.columns.iter().position(|c| c.name == k.to_col).is_some_and(|c| is_set(links + c))))
        {
            return Ok(None);
        }
        for (k, c) in t.columns.iter().enumerate() {
            if let Some(f) = c.on_update.filter(|_| !is_set(links + k)) {
                rule.stamps.push((links + k, now_value(&c.ty, f)));
            }
        }
        // WHERE: which owner's rows, and conditions on numbers in the row.
        let mut under: Option<(usize, u64)> = None;
        let mut todo: Vec<&Expr> = filter.into_iter().collect();
        while let Some(e) = todo.pop() {
            match e {
                Expr::And(a, b) => todo.extend([&**a, &**b]),
                Expr::Cmp(op, a, b) => {
                    let (src, v, turned) = match (place(a), constant(b), place(b), constant(a)) {
                        (Some(s), Some(v), ..) => (s, v, false),
                        (_, _, Some(s), Some(v)) => (s, v, true),
                        _ => return Ok(None),
                    };
                    let is = match (*op, turned) {
                        ("=", _) => Is::Eq,
                        ("<>" | "!=", _) => Is::Ne,
                        ("<", false) | (">", true) => Is::Lt,
                        ("<=", false) | (">=", true) => Is::Le,
                        (">", false) | ("<", true) => Is::Gt,
                        (">=", false) | ("<=", true) => Is::Ge,
                        _ => return Ok(None),
                    };
                    match (src, &v) {
                        (Src::Owner(d), Value::Int(n)) if is == Is::Eq && *n >= 0 && under.is_none() => under = Some((d, *n as u64)),
                        (Src::Col(p), Value::Int(_) | Value::Dec { .. }) => match exact(&v, &t.columns[p - links].ty) {
                            Some(n) => rule.conds.push((p, is, n)),
                            None => return Ok(None),
                        },
                        _ => return Ok(None),
                    }
                }
                _ => return Ok(None),
            }
        }
        let scope: Key = match under {
            None => Key::new(),
            Some((d, id)) => match self.st.ids[&self.st.tables[&meta.chain[d]].tag].get(&id) {
                Some(k) => k.into_owned(),
                None => return Ok(None),
            },
        };
        // Under this many rows a rule costs more than it saves.
        if self.st.kept.get(&(tag, scope.clone())).is_none_or(|ty| ty.rows <= BULK_FEW as u64) {
            return Ok(None);
        }
        // An index may find the few rows of the table that pass sooner than reading all of them.
        if scope.is_empty() && self.st.indexes[&tag].iter().any(|ix| matches!(ix.srcs[0], Src::Col(p) if rule.conds.iter().any(|(x, ..)| *x == p))) {
            return Ok(None);
        }
        // Rows another open transaction has changed or locked: with no
        // condition this waits for it, and with one the rows are looked at one
        // by one, as it may be that none that pass is among them.
        let mine = Set { ranges: vec![(tag, scope.clone(), 0)], ..Set::default() };
        let mut on: Vec<Conn> = self.txns.iter().filter(|(c, x)| **c != self.cur && self.ranges_meet(&mine, x)).map(|(c, _)| *c).collect();
        if !on.is_empty() {
            on.sort_unstable();
            return if rule.conds.is_empty() { Err(Error::Blocked(on)) } else { Ok(None) };
        }
        // Rules not yet committed can't be written into the rows to make room.
        if self.st.rows.rules_at(tag, &scope) >= BULK_MOST && self.st.has_open_rule(tag) {
            return Ok(None);
        }
        let known = self.st.effect_known(t, &scope, &rule);
        let known = match known {
            Some(e) => {
                for (p, c) in &rule.sets {
                    let Change::Add(by) = c else { return Ok(None) };
                    if !self.st.all_can_take(t, *p, *by)? {
                        return Ok(None);
                    }
                }
                Some(e)
            }
            None => self.st.effect_by_rows(t, &scope, &rule, BULK_FEW)?,
        };
        let Some(mut e) = known else { return Ok(None) };
        let (matched, changed) = (e.matched, e.changed);
        // An open transaction holds the rows found though none changes: they are gone through one by one.
        if changed == 0 && matched > 0 && e.few.is_none() && self.st.recording.is_some() {
            return Ok(None);
        }
        if !self.st.sums_fit(tag, &e.places) {
            return Ok(None);
        }
        if let Some(rows) = e.few.take() {
            // With others at work, what is read must be noted: the usual way does.
            if self.txns.len() > 1 || self.owing(self.cur) {
                return Ok(None);
            }
            for (id, vals) in rows {
                self.apply_sets(t, &meta.vis, &meta.chain, targets, id, vals)?;
            }
        } else if changed > 0 {
            if self.st.rows.rules_at(tag, &scope) >= BULK_MOST {
                self.st.settle_at(tag, &scope);
            }
            let undo = self.st.bulk(tag, &scope, rule.clone(), e);
            let txn = self.txns.get_mut(&self.cur).unwrap();
            txn.undo.push(undo);
            txn.ops.push(Op::Bulk { tag, scope, rule });
        }
        Ok(Some(Output::Done { affected: changed, last_id: None, matched }))
    }

    /// Change rows one by one, never by a bulk rule (false), or by a rule
    /// where that can be (true, the default). For checks that compare the two.
    #[doc(hidden)]
    pub fn set_bulk(&mut self, on: bool) {
        self.bulk_on = on;
    }

    /// How many bulk rules wait to be written into the rows. For checks.
    #[doc(hidden)]
    pub fn bulk_rules(&self) -> usize {
        self.st.rows.ruled_tables().iter().map(|t| self.st.rows.since(*t, 0).len()).sum()
    }

    /// Whether every index holds what the rows give it, as they were at the
    /// last bulk rule it has seen. For checks.
    #[doc(hidden)]
    pub fn check_indexes(&self) -> Result<(), String> {
        for t in self.st.tables.values() {
            for ix in &self.st.indexes[&t.tag] {
                let mut want = BTreeSet::new();
                self.st.each_row(t, &Key::new(), ix.upto, &mut |k, was, _| want.insert((ix.entry(k, was), k.last().unwrap().1)));
                let have: BTreeSet<_> = ix.map.keys().map(|k| k.into_owned()).collect();
                if want != have || ix.map.len() != have.len() as u64 {
                    return Err(format!("index {} of {}: {:?} should be there, {:?} shouldn't", ix.name, t.name, want.difference(&have).next(), have.difference(&want).next()));
                }
            }
        }
        Ok(())
    }

    /// Move a row and everything it owns under a new owner.
    fn move_subtree(&mut self, key: &Key, new_parent: &Key, row: Row) -> R<()> {
        self.st.note(|s| {
            s.under.insert(*key.last().unwrap());
        });
        let sub: Vec<(Key, Row)> = self.st.rows.range(key.clone()..).take_while(|(k, _)| k.starts_with(key)).map(|(k, r)| (k.into_owned(), r.into_owned())).collect();
        for (k, _) in sub.iter().rev() {
            self.push(Op::Del { key: k.clone() })?;
        }
        for (k, r) in sub {
            let mut nk = new_parent.clone();
            nk.extend_from_slice(&k[key.len() - 1..]);
            let r = if &k == key { row.clone() } else { r };
            self.push(Op::Put { key: nk, row: r })?;
        }
        Ok(())
    }

    fn delete(&mut self, target: Option<&str>, from: &From, filter: Option<Expr>, fill: Option<&Fill>) -> R<Output> {
        let (table, qual) = self.target_of(target, from, &[])?;
        let t = self.get_table(&table)?;
        let keys: Vec<Key> = self.rows_for(from, &qual, filter.as_ref(), &[], fill)?.into_iter().map(|(id, _)| self.st.ids[&t.tag].get(&id).expect("an id has its key").into_owned()).collect();
        self.keep_alone(&t, fill);
        // Each row goes with everything it owns.
        let mut doomed: BTreeMap<Key, Row> = BTreeMap::new();
        // Tables with a foreign key on an ordinary column, by the table it names.
        let mut named_by: HashMap<u32, Vec<(Arc<Table>, ForeignKey)>> = HashMap::new();
        for x in self.st.tables.values() {
            for k in &x.keys {
                if let Some(to) = self.st.tables.get(&k.to) {
                    named_by.entry(to.tag).or_default().push((x.clone(), k.clone()));
                }
            }
        }
        // Rows whose key becomes NULL, and which places in them.
        let mut nulled: BTreeMap<Key, BTreeSet<usize>> = BTreeMap::new();
        let mut todo = keys.clone();
        while let Some(k) = todo.pop() {
            if doomed.contains_key(&k) {
                continue;
            }
            self.st.note(|s| {
                s.under.insert(*k.last().unwrap());
            });
            let sub: Vec<(Key, Row)> = self.st.rows.range(k.clone()..).take_while(|(sk, _)| sk.starts_with(&k)).map(|(sk, r)| (sk.into_owned(), r.into_owned())).collect();
            for (sk, r) in sub {
                self.st.tick()?;
                let me = *sk.last().unwrap();
                self.st.note(|s| {
                    s.refs.insert(me);
                });
                // Rows found by what the key does when this one goes.
                {
                    let counted = self.st.refs.get(&me).is_some();
                    for (x, fk) in named_by.get(&me.0).into_iter().flatten().filter(|(_, fk)| fk.on_delete != OnDelete::Restrict) {
                        let by_row = self.st.by_row(fk);
                        if by_row && !counted {
                            continue;
                        }
                        let value = if by_row { Value::Int(me.1 as i64) } else { self.st.value_named(me.0, fk, &r) };
                        for other in self.st.naming(x, fk, &value) {
                            self.st.note(|s| {
                                s.rows.insert(*other.last().unwrap());
                            });
                            if fk.on_delete == OnDelete::Cascade {
                                todo.push(other);
                            } else {
                                nulled.entry(other).or_default().insert(key_place(x, fk).expect("it names rows"));
                            }
                        }
                    }
                }
                doomed.insert(sk, r);
            }
        }
        nulled.retain(|k, _| !doomed.contains_key(k));
        // Keys by value aren't counted: look for rows that hold these in place.
        for (sk, r) in &doomed {
            let me = *sk.last().unwrap();
            for (x, fk) in named_by.get(&me.0).into_iter().flatten().filter(|(_, fk)| fk.on_delete == OnDelete::Restrict && !self.st.by_row(fk)) {
                let v = self.st.value_named(me.0, fk, r);
                let place = key_place(x, fk).expect("it names rows");
                let n = self.st.naming(x, fk, &v).iter().filter(|o| !doomed.contains_key(*o) && !nulled.get(*o).is_some_and(|p| p.contains(&place))).count();
                if n > 0 {
                    return Err(Error::Key(1451, format!("{} {} can't be deleted: {n} row(s) of {} name it with a foreign key", fk.to, describe(&v), x.name)));
                }
            }
        }
        // A row another row links to with ALSO can't go, unless the linking row goes too.
        let mut inside: HashMap<(u32, u64), u64> = HashMap::new();
        for (k, r) in &doomed {
            let rt = self.st.table_of_tag(k.last().unwrap().0).unwrap();
            for l in self.st.links(rt, r) {
                *inside.entry(l).or_insert(0) += 1;
            }
        }
        // The keys about to be NULL don't hold a row either.
        let mut changed: Vec<(Arc<Table>, Key, Row)> = Vec::new();
        for (k, places) in nulled {
            let t = self.st.table_of_tag(k.last().unwrap().0).unwrap().clone();
            let old = self.st.rows.get(&k).expect("found by its key").into_owned();
            let mut row = old.clone();
            for p in places {
                row[p] = Value::Null;
            }
            let after = self.st.links(&t, &row);
            let mut gone = self.st.links(&t, &old);
            for l in after {
                if let Some(i) = gone.iter().position(|g| *g == l) {
                    gone.remove(i);
                }
            }
            for l in gone {
                *inside.entry(l).or_insert(0) += 1;
            }
            changed.push((t, k, row));
        }
        for k in doomed.keys() {
            let me = *k.last().unwrap();
            self.st.note(|s| {
                s.refs.insert(me);
            });
            let total = self.st.refs.get(&me).map_or(0, |n| *n);
            let from_inside = inside.get(&me).copied().unwrap_or(0);
            if total > from_inside {
                let name = &self.st.table_of_tag(me.0).unwrap().name;
                return Err(Error::Key(1451, format!("{name} {} can't be deleted: {} row(s) link to it with ALSO or a foreign key", me.1, total - from_inside)));
            }
        }
        for (t, key, mut row) in changed {
            self.finish_row(&t, &key, &mut row)?;
            self.push(Op::Put { key, row })?;
        }
        for k in doomed.keys().rev() {
            self.push(Op::Del { key: k.clone() })?;
        }
        Ok(Output::Done { affected: keys.len() as u64, last_id: None, matched: keys.len() as u64 })
    }

    /// ALTER TABLE. Changes to columns, defaults, CHECKs or the comment are
    /// made in one rewrite: the table's own indexes and rows come out, the
    /// definition changes, the rows go back reshaped and are held to it,
    /// and the indexes are built again. Every step is an ordinary change in
    /// the log, so a refusal anywhere undoes the whole statement.
    fn alter(&mut self, name: &str, actions: Vec<AlterAction>, written: Vec<String>) -> R<Output> {
        let done = Ok(Output::Done { affected: 0, last_id: None, matched: 0 });
        if actions.is_empty() {
            self.get_table(name)?;
            return done;
        }
        if self.st.recording.is_some() {
            return refuse("ALTER TABLE runs by itself, not inside a transaction: COMMIT first");
        }
        let t = self.get_table(name)?;
        let made_cols: Vec<String> = visible(&self.st.tables, &t).into_iter().filter(|v| !matches!(v.src, Src::Col(_))).map(|v| v.name).collect();
        let made = |c: &str| made_cols.iter().any(|m| m == c);
        // The columns as they will be: where each comes from in the old row, and its definition.
        let mut slots: Vec<(Option<usize>, ColDef)> = t
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                (Some(i), ColDef { name: c.name.clone(), ty: c.ty.clone(), nullable: c.nullable, default: c.default.clone(), comment: c.comment.clone(), generated: c.generated.clone(), checks: Vec::new(), now: c.now, on_update: c.on_update })
            })
            .collect();
        let mut checks: Vec<(Option<String>, String)> = t.checks.iter().map(|c| (Some(c.name.clone()), c.sql.clone())).collect();
        let mut indexes: Vec<IndexDef> = self.st.indexes[&t.tag].iter().filter(|i| !i.implicit).map(|i| IndexDef { name: i.name.clone(), cols: i.cols.clone(), unique: i.unique }).collect();
        let mut comment = t.comment.clone();
        let (mut parent, mut owner_name, mut also, mut also_names) = (t.parent.clone(), t.owner_name.clone(), t.also.clone(), t.also_names.clone());
        let mut fks = t.fks.clone();
        let mut keys = t.keys.clone();
        // The order the columns are shown in. A table made with IN or ALSO
        // keeps the engine's own order.
        let by_engine = t.order.is_empty() && (t.parent.is_some() || !t.also.is_empty());
        let mut order: Vec<String> = if t.order.is_empty() { visible(&self.st.tables, &t).into_iter().skip(1).map(|v| v.name).collect() } else { t.order.clone() };
        // Columns given a foreign key here: the rows there are must keep to it.
        let mut keyed: Vec<String> = Vec::new();
        let (mut reshape, mut indexes_changed) = (false, false);
        let (mut rename, mut next_id) = (None, None);
        let find = |slots: &[(Option<usize>, ColDef)], c: &str| -> R<usize> {
            match slots.iter().position(|(_, d)| d.name == c) {
                Some(i) => Ok(i),
                None if made(c) => refuse(format!("{c} is made for you: it can't be changed")),
                None => refuse(format!("{name} has no column {c}")),
            }
        };
        // Puts a column in its place in the order shown, and so among the
        // table's own columns, which are kept in that order.
        let place = |slots: &mut Vec<(Option<usize>, ColDef)>, order: &mut Vec<String>, slot: (Option<usize>, ColDef), at: &ColPlace, was: Option<usize>| -> R<()> {
            let i = match at {
                ColPlace::Keep => was.unwrap_or(order.len()),
                ColPlace::First => {
                    if !t.own_id() && !order.iter().any(|c| c == t.row_name()) {
                        order.insert(0, t.row_name().into());
                    }
                    0
                }
                ColPlace::After(c) => match order.iter().position(|x| x == c) {
                    Some(i) => i + 1,
                    None if c == t.row_name() => 0,
                    None => return refuse(format!("{name} has no column {c} to put it after")),
                },
            };
            let before = slots.iter().filter(|(_, d)| order[..i].contains(&d.name)).count();
            order.insert(i, slot.1.name.clone());
            slots.insert(before, slot);
            Ok(())
        };
        for a in actions {
            match a {
                AlterAction::AddColumn { col, at } => {
                    if slots.iter().any(|(_, d)| d.name == col.name) || made(&col.name) {
                        return refuse(format!("{name} already has a column {}", col.name));
                    }
                    checks.extend(col.checks.iter().cloned());
                    place(&mut slots, &mut order, (None, col), &at, None)?;
                    reshape = true;
                }
                AlterAction::DropColumn(c) => {
                    let i = find(&slots, &c)?;
                    slots.remove(i);
                    order.retain(|x| *x != c);
                    // An index on the column goes with it.
                    let before = indexes.len();
                    indexes.retain(|ix| !ix.cols.contains(&c));
                    fks.retain(|(_, k)| *k != c);
                    indexes_changed |= indexes.len() != before;
                    reshape = true;
                }
                AlterAction::Modify { from, col, at } => {
                    let i = find(&slots, &from)?;
                    if col.name != from && (slots.iter().any(|(_, d)| d.name == col.name) || made(&col.name)) {
                        return refuse(format!("{name} already has a column {}", col.name));
                    }
                    for ix in indexes.iter_mut() {
                        for c in ix.cols.iter_mut().filter(|c| **c == from) {
                            *c = col.name.clone();
                            indexes_changed = true;
                        }
                    }
                    fks.iter_mut().filter(|(_, k)| *k == from).for_each(|(_, k)| *k = col.name.clone());
                    keys.iter_mut().filter(|k| k.col == from).for_each(|k| k.col = col.name.clone());
                    keyed.iter_mut().filter(|k| **k == from).for_each(|k| *k = col.name.clone());
                    checks.extend(col.checks.iter().cloned());
                    let (src, _) = slots.remove(i);
                    let was = order.iter().position(|x| *x == from).expect("a column");
                    order.remove(was);
                    place(&mut slots, &mut order, (src, col), &at, Some(was))?;
                    reshape = true;
                }
                AlterAction::RenameColumn { from, to } => {
                    let i = find(&slots, &from)?;
                    // The same name in other capitals is a rename too.
                    if to != from && (slots.iter().any(|(_, d)| d.name == to) || made(&to)) {
                        return refuse(format!("{name} already has a column {to}"));
                    }
                    slots[i].1.name = to.clone();
                    order.iter_mut().filter(|x| **x == from).for_each(|x| *x = to.clone());
                    for ix in indexes.iter_mut() {
                        for c in ix.cols.iter_mut().filter(|c| **c == from) {
                            *c = to.clone();
                            indexes_changed = true;
                        }
                    }
                    fks.iter_mut().filter(|(_, k)| *k == from).for_each(|(_, k)| *k = to.clone());
                    keys.iter_mut().filter(|k| k.col == from).for_each(|k| k.col = to.clone());
                    keyed.iter_mut().filter(|k| **k == from).for_each(|k| *k = to.clone());
                    reshape = true;
                }
                AlterAction::Default { col, value } => {
                    let i = find(&slots, &col)?;
                    slots[i].1.default = value;
                    slots[i].1.now = None;
                    reshape = true;
                }
                AlterAction::AddIndex(ix) => {
                    let Some(ix) = without_id(ix, if t.id_name.is_none() && slots.iter().any(|(_, d)| d.name == "id") { "_row" } else { t.row_name() }) else { continue };
                    if indexes.iter().any(|i| i.name == ix.name) || self.st.indexes[&t.tag].iter().any(|i| i.implicit && i.name == ix.name) {
                        return refuse(format!("{name} already has an index {}", ix.name));
                    }
                    indexes.push(ix);
                    indexes_changed = true;
                }
                AlterAction::DropIndex(n) => {
                    let before = indexes.len();
                    indexes.retain(|ix| ix.name != n);
                    if indexes.len() == before {
                        return refuse(format!("{name} has no index {n}"));
                    }
                    indexes_changed = true;
                }
                AlterAction::RenameTo(n) => rename = Some(n),
                AlterAction::NextId(n) => next_id = Some(n),
                AlterAction::Comment(c) => {
                    comment = Some(c);
                    reshape = true;
                }
                AlterAction::AddForeign(f) => {
                    for c in &f.cols {
                        find(&slots, c)?;
                    }
                    let mut cols: Vec<ColDef> = slots.iter().map(|(_, d)| d.clone()).collect();
                    // A link only while the table and those below it are empty:
                    // the rows' keys and stored links change.
                    let kind = if self.below_empty(name) { self.link_kind(name, &parent, &also, &f, cols.iter().find(|d| Some(&d.name) == f.cols.first())) } else { None };
                    let target = self.key_target(name, &f, &cols, &indexes);
                    let before = keys.len();
                    take_foreign(name, &f, kind, &mut parent, &mut owner_name, &mut also, &mut also_names, &mut cols, &mut indexes, &mut keys, target)?;
                    keyed.extend(keys[before..].iter().map(|k| k.col.clone()));
                    if let Some(n) = &f.name {
                        fks.push((n.clone(), f.cols[0].clone()));
                    }
                    // The column made a link goes; a plain one may have a note now.
                    slots.retain(|(_, d)| cols.iter().any(|c| c.name == d.name));
                    for (_, d) in slots.iter_mut() {
                        d.comment = cols.iter().find(|c| c.name == d.name).and_then(|c| c.comment.clone());
                    }
                    reshape = true;
                    indexes_changed = true;
                }
                AlterAction::DropConstraint { name: n, foreign } => {
                    let now = Table { parent: parent.clone(), owner_name: owner_name.clone(), also: also.clone(), also_names: also_names.clone(), fks: fks.clone(), keys: keys.clone(), ..(*t).clone() };
                    let link = now.links().into_iter().find(|l| l.name.to_lowercase() == n);
                    let plain = fks.iter().position(|(m, _)| m.to_lowercase() == n);
                    if let Some(l) = link.as_ref().filter(|l| l.kind == LinkKind::Key) {
                        // The column and its index stay, unchecked.
                        keys.retain(|k| k.col != l.col);
                        keyed.retain(|c| *c != l.col);
                        fks.retain(|(_, c)| *c != l.col);
                        reshape = true;
                    } else if let Some(l) = link {
                        // The column stays, as an ordinary one with its index.
                        if !self.below_empty(name) {
                            return refuse(format!("{n} is how rows of {name} are kept with their {}: it can be dropped only while {name} and the tables below it are empty", l.to));
                        }
                        if l.kind == LinkKind::Owner {
                            (parent, owner_name) = (None, None);
                        } else {
                            let i = also.iter().position(|a| *a == l.to).expect("a link");
                            also.remove(i);
                            if !also_names.is_empty() {
                                also_names.remove(i);
                            }
                            if also_names.iter().all(Option::is_none) {
                                also_names.clear();
                            }
                        }
                        let col = ColDef { name: l.col.clone(), ty: ID_TYPE, nullable: false, default: None, comment: None, generated: None, checks: Vec::new(), now: None, on_update: None };
                        slots.insert(0, (None, col));
                        if !indexes.iter().any(|ix| ix.cols.first() == Some(&l.col)) && !indexes.iter().any(|ix| ix.name == l.col) {
                            indexes.push(IndexDef { name: l.col.clone(), cols: vec![l.col.clone()], unique: false });
                        }
                        fks.retain(|(_, c)| *c != l.col);
                        (reshape, indexes_changed) = (true, true);
                    } else if let Some(i) = plain {
                        let (_, c) = fks.remove(i);
                        if let Some((_, d)) = slots.iter_mut().find(|(_, d)| d.name == c) {
                            d.comment = d.comment.take().filter(|m| !(m.starts_with("foreign key to ") && m.ends_with(", not checked here")));
                        }
                        reshape = true;
                    } else if let Some(i) = checks.iter().position(|(m, _)| !foreign && m.as_deref() == Some(n.as_str())) {
                        checks.remove(i);
                        reshape = true;
                    } else if !foreign && indexes.iter().any(|ix| ix.unique && ix.name == n) {
                        indexes.retain(|ix| ix.name != n);
                        indexes_changed = true;
                    } else {
                        return refuse(format!("{name} has no {} named {n}", if foreign { "foreign key" } else { "constraint" }));
                    }
                }
                AlterAction::AddPrimary(pk) => {
                    if pk.iter().any(|k| k == t.row_name()) && (t.id_name.is_some() || !slots.iter().any(|(_, d)| d.name == "id")) {
                        // id is the key already.
                        continue;
                    }
                    for k in &pk {
                        let i = find(&slots, k)?;
                        slots[i].1.nullable = false;
                    }
                    if indexes.iter().any(|i| i.name == "primary_key") {
                        return refuse(format!("{name} has a primary key already"));
                    }
                    indexes.insert(0, IndexDef { name: "primary_key".into(), cols: pk, unique: true });
                    reshape = true;
                    indexes_changed = true;
                }
            }
        }
        let old_indexes: Vec<String> = self.st.indexes[&t.tag].iter().filter(|i| !i.implicit).map(|i| i.name.clone()).collect();
        if reshape {
            if let Some(tp) = self.st.tops.iter().find(|tp| tp.child == t.name || tp.on == t.name || tp.within.as_deref() == Some(t.name.as_str())) {
                return refuse(format!("top list {} uses {}: drop it first, and make it again after", tp.name, t.name));
            }
            let mut new_t = self.check_create(t.name.clone(), parent, also, (owner_name, also_names, t.id_name.clone()), slots.iter().map(|(_, d)| d.clone()).collect(), comment, checks, Some(t.tag))?;
            new_t.tag = t.tag;
            new_t.shown = declared(&visible(&self.st.tables, &new_t), written.iter().chain(&t.shown).cloned());
            new_t.fks = named_fks(fks, &written)?;
            for k in &keys {
                match new_t.columns.iter().find(|c| c.name == k.col) {
                    None => return refuse(format!("column {} has a foreign key to {}: DROP FOREIGN KEY first", k.col, k.to)),
                    Some(c) if t.columns.iter().any(|o| o.name == c.name && !same_kind(&o.ty, &c.ty)) || c.generated.is_some() => {
                        return refuse(format!("column {} has a foreign key to {}, so it stays of its kind: DROP FOREIGN KEY first", k.col, k.to));
                    }
                    Some(c) if k.on_delete == OnDelete::SetNull && !c.nullable => {
                        return refuse(format!("column {} has a foreign key with ON DELETE SET NULL: it can't be NOT NULL", k.col));
                    }
                    _ => {}
                }
            }
            // Columns that foreign keys name stay as they are.
            for x in self.st.tables.values() {
                for k in x.keys.iter().filter(|k| k.to == t.name && (x.tag != t.tag || keys.contains(k))) {
                    let Some(was) = t.columns.iter().find(|c| c.name == k.to_col) else { continue };
                    if !new_t.columns.iter().any(|c| c.name == k.to_col && same_kind(&c.ty, &was.ty)) {
                        return refuse(format!("{}.{} is a foreign key to {name}.{}: drop it first", x.name, k.col, k.to_col));
                    }
                }
            }
            new_t.keys = keys;
            new_t.order = if by_engine { Vec::new() } else { tidy_order(&self.st.tables, &new_t, order) };
            let links = t.also.len();
            let rows: Vec<(Key, Row)> = self.st.table_rows(t.tag).1.map(|(k, r)| (k.into_owned(), r.into_owned())).collect();
            // The rows as they are, held to the keys this gives them.
            for k in new_t.keys.iter().filter(|k| keyed.contains(&k.col) && !self.loose) {
                let Some(from) = slots.iter().find(|(_, d)| d.name == k.col).and_then(|(i, _)| *i) else { continue };
                let there = self.st.tables.get(&k.to);
                for (key, old) in &rows {
                    let v = &old[links + from];
                    if v.is_null() {
                        continue;
                    }
                    let to = there.ok_or_else(|| Error::Key(1452, format!("there's no table {} for {name}.{} to be a foreign key to", k.to, k.col)))?;
                    let found = if self.st.by_row(k) { as_id(v, &k.col).is_ok_and(|n| self.st.ids[&to.tag].contains_key(&n)) } else { self.st.holding(to, &k.to_col, v).is_some() };
                    if !found {
                        return Err(Error::Key(1452, format!("{name} {} has {} {}, and there's no {} with that {}: the foreign key can't be added", key.last().unwrap().1, k.col, describe(v), k.to, k.to_col)));
                    }
                }
            }
            for ix in &old_indexes {
                self.push(Op::DropIndex { table: t.name.clone(), name: ix.clone() })?;
            }
            for (k, _) in &rows {
                self.push(Op::Del { key: k.clone() })?;
            }
            self.push(Op::Redefine(new_t.clone()))?;
            for (key, old) in rows {
                let id = key.last().unwrap().1;
                let mut row: Row = old[..links].to_vec();
                for (from, def) in &slots {
                    let c = new_t.columns.iter().find(|c| c.name == def.name).expect("made from the slots");
                    let v = match from {
                        Some(i) => fit(&old[links + i], &c.ty).map_err(|e| Error::Refused(format!("column {}, {name} {id}: {e}", c.name)))?,
                        None if c.generated.is_some() => Value::Null,
                        None if c.now.is_some() => now_value(&c.ty, c.now.unwrap()),
                        None => match (&c.default, c.nullable) {
                            (Some(d), _) => d.clone(),
                            (None, true) => Value::Null,
                            // As MySQL does, a NOT NULL column added with no default gets its type's empty value.
                            (None, false) => match &c.ty {
                                Type::Int { .. } => Value::Int(0),
                                Type::Decimal { s, .. } => Value::Dec { v: 0, s: *s },
                                Type::Double => Value::Double(0.0),
                                Type::Bool => Value::Bool(false),
                                Type::Text { .. } => Value::Text(String::new()),
                                Type::Enum(l) => Value::Text(l[0].clone()),
                                Type::Json => crate::json::Json::Null.value_of(),
                                Type::Date | Type::Timestamp => {
                                    return refuse(format!("column {} is NOT NULL with no DEFAULT, and {name} has rows: give it a DEFAULT", c.name));
                                }
                            },
                        },
                    };
                    if v.is_null() && !c.nullable && c.generated.is_none() {
                        return refuse(format!("column {} can't be NOT NULL: {name} {id} has no value in it", c.name));
                    }
                    row.push(v);
                }
                self.finish_row(&new_t, &key, &mut row)?;
                self.push(Op::Put { key, row })?;
            }
            for ix in indexes {
                self.push(Op::Index { table: t.name.clone(), name: ix.name, cols: ix.cols, unique: ix.unique })?;
            }
        } else if indexes_changed {
            for ix in &old_indexes {
                if !indexes.iter().any(|i| &i.name == ix) {
                    self.push(Op::DropIndex { table: t.name.clone(), name: ix.clone() })?;
                }
            }
            for ix in indexes {
                if !old_indexes.contains(&ix.name) {
                    self.push(Op::Index { table: t.name.clone(), name: ix.name, cols: ix.cols, unique: ix.unique })?;
                }
            }
        }
        if let Some(next) = next_id {
            self.push(Op::NextId { table: t.name.clone(), next })?;
        }
        if let Some(to) = rename {
            self.push(Op::Rename { from: t.name.clone(), to })?;
        }
        done
    }

    fn describe(&self, name: &str) -> R<Output> {
        let t = self.get_table(name)?;
        let vis_kept = self.st.tables.meta(&t);
        let vis = &vis_kept.vis;
        let mut rows = Vec::new();
        for v in column_order(&t, &vis).into_iter().map(|i| &vis[i]) {
            let (default, note) = match v.src {
                Src::Id => (Value::Null, "made for you".to_string()),
                Src::Owner(d) => (Value::Null, format!("owner: {}", chain(&self.st.tables, &t)[d])),
                Src::Link(i) => (Value::Null, format!("also: {}", t.also[i])),
                Src::Col(j) => {
                    let c = &t.columns[j - t.also.len()];
                    let note = match (&c.generated, &c.comment) {
                        (Some(g), Some(cm)) => format!("worked out: {g}; {cm}"),
                        (Some(g), None) => format!("worked out: {g}"),
                        (None, cm) => cm.clone().unwrap_or_default(),
                    };
                    let note = match c.on_update {
                        Some(f) if note.is_empty() => format!("on update {}", now_text(f)),
                        Some(f) => format!("on update {}; {note}", now_text(f)),
                        None => note,
                    };
                    let note = match t.keys.iter().find(|k| k.col == c.name) {
                        Some(k) => {
                            let does = match k.on_delete {
                                OnDelete::Restrict => "",
                                OnDelete::Cascade => ", deleted with it",
                                OnDelete::SetNull => ", NULL when it is deleted",
                            };
                            let what = if k.to_col == "id" { k.to.clone() } else { format!("{}.{}", k.to, k.to_col) };
                            let key = format!("foreign key to {what}{does}");
                            if note.is_empty() { key } else { format!("{key}; {note}") }
                        }
                        None => note,
                    };
                    let default = match c.now {
                        Some(f) => Value::Text(now_text(f)),
                        None => c.default.clone().map(|d| Value::Text(d.to_string())).unwrap_or(Value::Null),
                    };
                    (default, note)
                }
            };
            rows.push(vec![
                Value::Text(v.shown.clone()),
                Value::Text(v.ty.sql_name()),
                Value::Text(if v.nullable { "YES" } else { "NO" }.into()),
                default,
                Value::Text(note),
            ]);
        }
        let columns = ["Field", "Type", "Null", "Default", "Note"].iter().map(|n| OutCol { name: n.to_string(), ty: None, shown: None }).collect();
        Ok(Output::Rows { columns, rows })
    }

    fn show_index(&self, name: &str) -> R<Output> {
        let t = self.get_table(name)?;
        let cols = ["Table", "Non_unique", "Key_name", "Seq_in_index", "Column_name", "Collation", "Cardinality", "Sub_part", "Packed", "Null", "Index_type", "Comment", "Index_comment", "Visible", "Expression"];
        let vis_kept = self.st.tables.meta(&t);
        let vis = &vis_kept.vis;
        let mut rows = Vec::new();
        let mut add = |unique: bool, key: &str, seq: usize, col: &str, distinct: usize| {
            let nullable = vis.iter().find(|v| v.name == col).is_some_and(|v| v.nullable);
            rows.push(vec![
                Value::Text(t.name.clone()),
                Value::Int(!unique as i64),
                Value::Text(key.to_string()),
                Value::Int(seq as i64),
                Value::Text(t.show(col).to_string()),
                Value::Text("A".into()),
                Value::Int(distinct as i64),
                Value::Null,
                Value::Null,
                Value::Text(if nullable { "YES" } else { "" }.into()),
                Value::Text("BTREE".into()),
                Value::Text(String::new()),
                Value::Text(String::new()),
                Value::Text("YES".into()),
                Value::Null,
            ]);
        };
        if !t.own_id() {
            add(true, "PRIMARY", 1, t.row_name(), self.st.ids[&t.tag].len() as usize);
        }
        for ix in &self.st.indexes[&t.tag] {
            for (n, c) in ix.cols.iter().enumerate() {
                add(ix.unique, shown_index(&t, &ix.name), n + 1, c, ix.distinct());
            }
        }
        Ok(Output::Rows { columns: cols.iter().map(|c| OutCol { name: c.to_string(), ty: None, shown: None }).collect(), rows })
    }
}

fn as_id(v: &Value, col: &str) -> R<u64> {
    match fit(v, &ID_TYPE) {
        Ok(Value::Int(n)) if n >= 1 => Ok(n as u64),
        Ok(_) => refuse(format!("{col} must be 1 or more")),
        Err(_) => refuse(format!("{col} must be a whole number, not {}", describe(v))),
    }
}

/// SQL LIKE: `%` is any run of characters, `_` one character, `\` escapes.
pub fn like(s: &str, p: &str) -> bool {
    let s: Vec<char> = s.chars().collect();
    let mut pat: Vec<(char, bool)> = Vec::new(); // (char, is_literal)
    let mut it = p.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            pat.push((it.next().unwrap_or('\\'), true));
        } else {
            pat.push((c, false));
        }
    }
    let (mut si, mut pi) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while si < s.len() {
        if pi < pat.len() && !pat[pi].1 && pat[pi].0 == '%' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if pi < pat.len() && ((!pat[pi].1 && pat[pi].0 == '_') || pat[pi].0 == s[si]) {
            si += 1;
            pi += 1;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    while pi < pat.len() && !pat[pi].1 && pat[pi].0 == '%' {
        pi += 1;
    }
    pi == pat.len()
}

// ---- Bytes of a transaction ---------------------------------------------------

/// 2: tables carry worked-out columns and checks. 1 is still read.
/// 3: tables with their link names; 4: and time defaults; 5: and names as declared;
/// 6: and foreign keys on ordinary columns; 7: to any unique column, and
/// ENUM columns; 9: with a bulk change. A body without one is still written
/// as 8, so an older build opens a log that holds none.
const BODY_VERSION: u8 = 9;

/// The start of an entry of so many operations, no bulk rule among them.
fn ops_begin(w: &mut Writer, n: usize) {
    w.u8(8);
    w.u32(n as u32);
}

/// A row put in. Where the row's id is in it.
fn op_put(w: &mut Writer, key: &Key, row: &Row) -> usize {
    w.u8(2);
    w.key(key);
    let id = w.0.len() - 8;
    w.u32(row.len() as u32);
    for v in row {
        w.value(v);
    }
    id
}

pub fn encode_ops(ops: &[Op]) -> Vec<u8> {
    let ver = if ops.iter().any(|o| matches!(o, Op::Bulk { .. })) { BODY_VERSION } else { 8 };
    // Room for a small change, so it is not grown value by value.
    let mut w = Writer(Vec::with_capacity(128));
    w.u8(ver);
    w.u32(ops.len() as u32);
    // `ops_begin` and `op_put` write the same.
    for op in ops {
        match op {
            Op::Create(t) => {
                w.u8(0);
                w.table(t);
            }
            Op::Drop(n) => {
                w.u8(1);
                w.str(n);
            }
            Op::Put { key, row } => {
                op_put(&mut w, key, row);
            }
            Op::Del { key } => {
                w.u8(3);
                w.key(key);
            }
            Op::Bulk { tag, scope, rule } => {
                w.u8(13);
                w.u32(*tag);
                // The whole table has no key, and a key is never read as empty.
                w.u8(!scope.is_empty() as u8);
                if !scope.is_empty() {
                    w.key(scope);
                }
                w.u32(rule.sets.len() as u32);
                for (p, c) in &rule.sets {
                    w.u32(*p as u32);
                    match c {
                        Change::Add(n) | Change::Mul(n) => {
                            w.u8(matches!(c, Change::Mul(_)) as u8);
                            w.value(&Value::Dec { v: *n, s: 0 });
                        }
                        Change::Set(v) => {
                            w.u8(2);
                            w.value(v);
                        }
                    }
                }
                w.u32(rule.conds.len() as u32);
                for (p, is, n) in &rule.conds {
                    w.u32(*p as u32);
                    w.u8(Is::ALL.iter().position(|x| x == is).expect("one of them") as u8);
                    w.value(&Value::Dec { v: *n, s: 0 });
                }
                w.u32(rule.stamps.len() as u32);
                for (p, v) in &rule.stamps {
                    w.u32(*p as u32);
                    w.value(v);
                }
            }
            Op::Index { table, name, cols, unique } => {
                w.u8(4);
                w.str(table);
                w.str(name);
                w.u32(cols.len() as u32);
                for c in cols {
                    w.str(c);
                }
                w.u8(*unique as u8);
            }
            Op::DropIndex { table, name } => {
                w.u8(5);
                w.str(table);
                w.str(name);
            }
            Op::Top { name, on, child, col, within } => {
                w.u8(6);
                w.str(name);
                w.str(on);
                w.str(child);
                w.opt_str(col);
                w.opt_str(within);
            }
            Op::DropTop { name } => {
                w.u8(7);
                w.str(name);
            }
            Op::NextId { table, next } => {
                w.u8(9);
                w.str(table);
                w.u64(*next);
            }
            Op::Redefine(t) => {
                w.u8(10);
                w.table(t);
            }
            Op::Rename { from, to } => {
                w.u8(11);
                w.str(from);
                w.str(to);
            }
            Op::Routine { name, text } => {
                w.u8(12);
                w.str(name);
                w.opt_str(text);
            }
            Op::Asked(q) => {
                w.u8(8);
                w.str(&q.user);
                w.u64(q.at);
                w.str(&q.question);
                w.str(&q.model);
                w.str(&q.sql);
                w.str(&q.outcome);
            }
        }
    }
    w.0
}

pub fn decode_ops(b: &[u8]) -> Option<Vec<Op>> {
    let mut r = Reader::new(b);
    let ver = r.u8()?;
    if !(1..=BODY_VERSION).contains(&ver) {
        return None;
    }
    let n = r.u32()? as usize;
    let mut ops = Vec::with_capacity(n.min(1 << 16));
    for _ in 0..n {
        ops.push(match r.u8()? {
            0 => Op::Create(r.table(ver)?),
            1 => Op::Drop(r.str()?),
            2 => {
                let key = r.key()?;
                let len = r.u32()? as usize;
                let row = (0..len).map(|_| r.value()).collect::<Option<Vec<_>>>()?;
                Op::Put { key, row }
            }
            3 => Op::Del { key: r.key()? },
            13 => {
                let num = |r: &mut Reader| r.value().as_ref().and_then(number);
                let tag = r.u32()?;
                let scope = match r.u8()? {
                    0 => Key::new(),
                    1 => r.key()?,
                    _ => return None,
                };
                let mut rule = Rule::default();
                for _ in 0..r.u32()? {
                    let p = r.u32()? as usize;
                    let c = match r.u8()? {
                        0 => Change::Add(num(&mut r)?),
                        1 => Change::Mul(num(&mut r)?),
                        2 => Change::Set(r.value()?),
                        _ => return None,
                    };
                    rule.sets.push((p, c));
                }
                for _ in 0..r.u32()? {
                    rule.conds.push((r.u32()? as usize, *Is::ALL.get(r.u8()? as usize)?, num(&mut r)?));
                }
                for _ in 0..r.u32()? {
                    rule.stamps.push((r.u32()? as usize, r.value()?));
                }
                Op::Bulk { tag, scope, rule }
            }
            4 => {
                let table = r.str()?;
                let name = r.str()?;
                let n = r.u32()? as usize;
                if n > 16 {
                    return None;
                }
                let cols = (0..n).map(|_| r.str()).collect::<Option<Vec<_>>>()?;
                let unique = match r.u8()? {
                    0 => false,
                    1 => true,
                    _ => return None,
                };
                Op::Index { table, name, cols, unique }
            }
            5 => Op::DropIndex { table: r.str()?, name: r.str()? },
            6 => Op::Top { name: r.str()?, on: r.str()?, child: r.str()?, col: r.opt_str()?, within: r.opt_str()? },
            7 => Op::DropTop { name: r.str()? },
            9 => Op::NextId { table: r.str()?, next: r.u64()? },
            10 => Op::Redefine(r.table(ver)?),
            11 => Op::Rename { from: r.str()?, to: r.str()? },
            12 => Op::Routine { name: r.str()?, text: r.opt_str()? },
            8 => Op::Asked(Question { user: r.str()?, at: r.u64()?, question: r.str()?, model: r.str()?, sql: r.str()?, outcome: r.str()? }),
            _ => return None,
        });
    }
    r.done().then_some(ops)
}

#[cfg(test)]
mod holdings {
    use super::*;

    fn with(wrote: Set, locked: Set) -> Db {
        let mut d = Db::in_memory();
        let mut t = Txn::default();
        t.wrote.extend(wrote);
        t.locked.extend(locked);
        d.txns.insert(1, t);
        d
    }

    fn row(tag: u32, id: u64) -> Set {
        let mut s = Set::default();
        s.rows.insert((tag, id));
        s
    }

    /// Each comparison by itself: a statement's reads against what others
    /// wrote, its writes against what others wrote and what they locked.
    #[test]
    fn what_a_statement_meets() {
        let none = Set::default();
        // Writes against writes, even with no read noted (every path notes
        // one today; this holds if a new one forgets).
        assert_eq!(with(row(5, 7), none.clone()).blockers(2, &none, &row(5, 7)), [1]);
        assert!(with(row(5, 7), none.clone()).blockers(2, &none, &row(5, 8)).is_empty());
        let mut u = Set::default();
        u.unique.insert((5, "by_email".into(), Entry::One(OrdVal(Value::Text("a@x".into())))));
        assert_eq!(with(u.clone(), none.clone()).blockers(2, &none, &u), [1]);
        // Sums aren't held against each other: two may add to one total.
        let mut r = Set::default();
        r.refs.insert((3, 1));
        r.places.insert((4, vec![(3, 1)].into()));
        r.kept.insert((4, (3, 1)));
        assert!(with(r.clone(), none.clone()).blockers(2, &none, &r).is_empty());
        // Reads against writes.
        assert_eq!(with(row(5, 7), none.clone()).blockers(2, &row(5, 7), &none), [1]);
        assert_eq!(with(r.clone(), none.clone()).blockers(2, &r, &none), [1]);
        // Writes against what SELECT ... FOR UPDATE read.
        assert_eq!(with(none.clone(), row(5, 7)).blockers(2, &none, &row(5, 7)), [1]);
        assert!(with(none.clone(), row(5, 7)).blockers(2, &row(5, 7), &none).is_empty(), "two locking reads don't meet");
        // A definition change holds everything, even a statement that touches nothing.
        let all = Set { all: true, ..Set::default() };
        assert_eq!(with(all.clone(), none.clone()).blockers(2, &none, &none), [1]);
        // One reads everything: it meets any holding, written or locked.
        assert_eq!(with(none.clone(), row(5, 7)).blockers(2, &all, &none), [1]);
        assert_eq!(with(row(5, 7), none.clone()).blockers(2, &all, &none), [1]);
        // Never its own transaction.
        assert!(with(row(5, 7), none.clone()).blockers(1, &row(5, 7), &row(5, 7)).is_empty());
    }

    /// Whatever two sets have in common, their sketches do too, so ruling a
    /// transaction out by its sketch never misses one. And it rules most out.
    #[test]
    fn sketches_miss_nothing_that_meets() {
        let mut x = 0x9e3779b97f4a7c15u64;
        let mut next = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let mut set = |of: u64| -> Set {
            let mut s = Set::default();
            for _ in 0..next(3) + 1 {
                let (t, i) = (next(3) as u32 + 1, next(of));
                match next(12) {
                    0 | 1 => drop(s.rows.insert((t, i))),
                    2 => drop(s.under.insert((t, i))),
                    3 => drop(s.tables.insert(t)),
                    4 => drop(s.unique.insert((t, "u".into(), Entry::One(OrdVal(Value::Int(i as i64)))))),
                    5 => drop(s.refs.insert((t, i))),
                    6 => drop(s.places.insert((t, vec![(1, i)].into()))),
                    7 | 8 => drop(s.kept.insert((t, (1, i)))),
                    9 => s.scans.push(ScanNote { tag: t, srcs: Arc::default(), filters: Vec::new() }),
                    10 if i == 0 => s.ranges.push((t, Key::new(), 1)),
                    11 if i == 0 => s.all = true,
                    _ => s.wrote(&vec![(1, i), (2, i + 1), (3, i + 2)].into()),
                }
            }
            s
        };
        let (mut met, mut let_by) = (0, 0);
        for _ in 0..200_000 {
            let (a, b) = (set(4), set(4));
            let (sa, sb) = (a.sketch(), b.sketch());
            if reads_meet(&a, &b) {
                met += 1;
                assert!(sa.meets(&sb), "read {a:?} meets {b:?}");
            }
            if writes_meet(&a, &b) {
                // `blockers` looks at a transaction's `all` before its sketch.
                assert!(b.all || a.sketch_own().meets(&sb), "write {a:?} meets {b:?}");
            }
            if !a.ranges.is_empty() || a.all {
                assert!(b.is_empty() || sa.meets(&sb), "{a:?} may meet {b:?}");
            }
            let mut both = Hold::default();
            both.extend(a);
            both.extend(b);
            assert_eq!(both.sketch, both.set.sketch());
        }
        // Rows of a large table: few pairs of transactions share a bit by chance.
        for n in 0..10_000u64 {
            let (mut a, mut b) = (Set::default(), Set::default());
            a.rows.insert((7, n * 2));
            b.wrote(&vec![(1, n % 10), (2, n % 1000 + 5000), (7, n * 2 + 1)].into());
            let_by += u32::from(a.sketch().meets(&b.sketch()));
        }
        assert!(met > 20_000 && let_by < 400, "{met} {let_by}");
    }

    /// Those found by what they hold are those found by asking every open
    /// transaction, as up to 300 of them begin, take more and end; and few
    /// are asked that don't hold it.
    #[test]
    fn whoever_holds_a_thing_is_found_among_many() {
        let mut x = 0x2545f4914f6cdd1du64;
        let mut next = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let mut d = Db::in_memory();
        let (mut met, mut most, mut found, mut open) = (0, 0, 0, 0);
        for step in 0..60_000u64 {
            let mut set = || {
                let mut s = Set::default();
                let (t, i) = (next(3) as u32 + 1, next(400));
                match next(60) {
                    0..=29 => s.wrote(&vec![(1, i % 7), (2, i % 40), (3, i)].into()),
                    30..=39 => drop(s.rows.insert((t, i))),
                    40..=43 => drop(s.there.insert((t, i))),
                    44..=47 => drop(s.under.insert((2, i % 40))),
                    48..=49 => drop(s.kept.insert((3, (2, i % 40)))),
                    50..=51 => drop(s.refs.insert((t, i))),
                    52 => drop(s.places.insert((t, vec![(1, i)].into()))),
                    53..=54 => drop(s.unique.insert((t, "u".into(), Entry::One(OrdVal(Value::Int(i as i64)))))),
                    55 if i < 40 => drop(s.tables.insert(t)),
                    56 if i < 3 => s.all = true,
                    _ => {}
                }
                s
            };
            let (a, b) = (set(), set());
            let (conn, what) = (next(300), next(12));
            // First many begin, and then more end than begin, and so on.
            let grow = step / 5000 % 2 == 0;
            match what {
                0..=3 if grow || what == 0 => {
                    if !d.txns.contains_key(&conn) {
                        let mut t = Txn::default();
                        t.wrote.extend(a);
                        d.txns.insert(conn, t);
                    }
                }
                1..=3 => drop(d.txns.remove(conn)),
                4 if d.txns.contains_key(&conn) => d.txns.hold(conn, |t| t.wrote.extend(a)),
                5 if d.txns.contains_key(&conn) => d.txns.hold(conn, |t| t.locked.extend(a)),
                6 | 7 if d.txns.contains_key(&conn) => d.txns.hold(conn, |t| t.owes.extend(a)),
                // As one that settles what it owes, or commits a definition.
                8 if d.txns.contains_key(&conn) => {
                    let mut t = d.txns.remove(conn).unwrap();
                    t.owes = Hold::default();
                    if t.wrote.all {
                        t.wrote = Hold::default();
                    }
                    d.txns.insert(conn, t);
                }
                _ => {
                    let whole = d.txns.iter().any(|(c, t)| *c != conn && t.wrote.all);
                    assert_eq!(d.txns.whole_but(conn), whole);
                    for adds in [false, true] {
                        let every = d.blockers_by(&d.txns, conn, &a, &b, adds, true);
                        assert_eq!(d.blockers_by(&d.txns, conn, &a, &b, adds, whole), every, "{a:?} {b:?}");
                        met += usize::from(!every.is_empty());
                    }
                    // A change by id asks next to no one it needn't.
                    let mut w = Set::default();
                    w.wrote(&vec![(1, 3), (2, 13), (3, 100_000 + step)].into());
                    let mut k = w.sketch_own();
                    k.join(&row(3, 100_000 + step).sketch());
                    d.txns.each_with(&k, &Sketch::NONE, |_, t| found += usize::from(!t.wrote.all));
                    open += d.txns.len();
                }
            }
            most = most.max(d.txns.len());
        }
        println!("{met} met, {most} open at most, {found} asked for nothing of {open}");
        assert!(met > 3000 && most > 200 && found * 20 < open, "{met} met, {most} open, {found} of {open} asked for nothing");
    }
}

#[cfg(test)]
mod kept_tests {
    use super::*;

    /// A kept plan runs with its placeholders in it only for one row by a
    /// whole number, with expressions that do no more than evaluate their
    /// parts: what else reads a condition (the note of what a statement read,
    /// for others' transactions) needs the values in it.
    #[test]
    fn only_a_plain_change_by_id_runs_its_plan_as_kept() {
        let mut d = Db::in_memory();
        d.execute_all("CREATE TABLE t (n INT, w TEXT, KEY k (n)); INSERT INTO t (n, w) VALUES (1, 'a'), (2, 'b')").unwrap();
        let mut direct = |q: &str| {
            d.execute(q).unwrap();
            d.rows_kept(Some(&crate::sql::shaped(q).unwrap().fill)).is_some()
        };
        for q in ["UPDATE t SET n = n + 1 WHERE id = 1", "DELETE FROM t WHERE id = 9", "UPDATE t SET n = -n, w = 'x' WHERE id = 2 AND NOT (n > 5 OR w IS NULL)", "UPDATE t SET n = 3 WHERE id = 2 AND n BETWEEN 1 AND 2"] {
            assert!(direct(q), "{q}");
        }
        for q in [
            "UPDATE t SET n = n + 1 WHERE id = '1'", "UPDATE t SET n = n + 1 WHERE id = 1.5", "UPDATE t SET n = n + 1 WHERE id = 1.0", "UPDATE t SET n = n + 1 WHERE n = 1",
            "UPDATE t SET n = n + 1 WHERE id IN (1, 2)", "UPDATE t SET w = CONCAT(w, 'x') WHERE id = 1", "UPDATE t SET n = 1 WHERE id = 1 AND w LIKE 'a%'",
            "UPDATE t SET n = 1 WHERE id = 1 AND n IN (4, 5)", "UPDATE t SET n = (SELECT MAX(id) FROM t WHERE id < 5) WHERE id = 1",
        ] {
            assert!(!direct(q), "{q}");
        }
    }

    /// The next id is always past every row. If it ever weren't, a new row
    /// still must not be written over the one that is there.
    #[test]
    fn an_id_in_use_is_never_given() {
        let mut d = Db::in_memory();
        d.execute_all("CREATE TABLE t (n INT); INSERT INTO t (n) VALUES (1), (2), (3)").unwrap();
        let tag = d.st.tables["t"].tag;
        d.st.next_id.insert(tag, 2);
        d.execute("INSERT INTO t (n) VALUES (4)").unwrap();
        let all: Vec<String> = d.execute("SELECT id, n FROM t ORDER BY id").unwrap().rows().iter().map(|r| format!("{} {}", r[0], r[1])).collect();
        assert_eq!(all, ["1 1", "2 2", "3 3", "4 4"]);
    }

    /// With kept totals off, a kept plan reads the rows, also one that
    /// answered from the totals before. The two agree, so one total is made
    /// wrong here to tell which was read.
    #[test]
    fn a_kept_plan_leaves_totals_alone_while_they_are_off() {
        let mut d = Db::in_memory();
        d.execute_all("CREATE TABLE o (w TEXT); CREATE TABLE t IN o (n INT); INSERT INTO o (w) VALUES ('a'), ('b'); INSERT INTO t (o_id, n) VALUES (1, 5), (1, 6), (2, 7)").unwrap();
        let tag = d.st.tables["t"].tag;
        let o = d.st.tables["o"].tag;
        d.st.kept.update(&(tag, Key::from([(o, 1)])), || unreachable!(), |ty| ty.cols[0].1 = Some(1000));
        let mut sum = |on: bool| {
            d.set_kept(on);
            d.execute("SELECT SUM(n) FROM t WHERE o_id = 1").unwrap().rows()[0][0].to_string()
        };
        // With every kept plan checked, the ordinary way runs too: it goes by the setting as well.
        assert_eq!([true, true, false, false, true].map(&mut sum), ["1000", "1000", "11", "11", "1000"]);
    }

    /// What is kept for a table is used only for the table of that name as
    /// it is in the map (or a copy the same as it). A table of the same name
    /// that differs, as one being changed is, gets its own, worked out afresh
    /// and not kept in the other's place.
    #[test]
    fn what_is_kept_is_only_for_the_table_as_it_stands() {
        let mut d = Db::in_memory();
        d.execute("CREATE TABLE team (name TEXT)").unwrap();
        d.execute("CREATE TABLE member IN team (n INT)").unwrap();
        let names = |m: &Meta| m.vis.iter().map(|v| v.name.clone()).collect::<Vec<_>>();
        let tables = &d.st.tables;
        let here = &tables["member"];
        let first = tables.meta(here);
        assert_eq!(names(&first), ["id", "team_id", "n"]);
        assert_eq!(first.chain, ["team"]);
        // The same table again, and a copy the same as it: what was kept, not made again.
        assert!(Arc::ptr_eq(&first, &tables.meta(here)));
        let copy = here.clone();
        assert!(Arc::ptr_eq(&first, &tables.meta(&copy)));
        // A copy with another column: its own list, and the kept one stays as it was.
        let mut changed = Table::clone(&here);
        let mut extra = changed.columns[0].clone();
        extra.name = "extra".into();
        changed.columns.push(extra);
        let other = tables.meta(&changed);
        assert_eq!(names(&other), ["id", "team_id", "n", "extra"]);
        assert!(Arc::ptr_eq(&first, &tables.meta(here)));
        assert_eq!(names(&tables.meta(here)), ["id", "team_id", "n"]);
        // A table that isn't in the map at all.
        let mut stray = Table::clone(&here);
        stray.name = "stray".into();
        assert_eq!(names(&tables.meta(&stray)), ["id", "team_id", "n"]);
        assert!(!Arc::ptr_eq(&tables.meta(&stray), &tables.meta(&stray)));
        // Any change to the map forgets what was kept.
        d.execute("ALTER TABLE member ADD COLUMN m INT").unwrap();
        let after = d.st.tables.meta(&d.st.tables["member"]);
        assert!(!Arc::ptr_eq(&first, &after));
        assert_eq!(names(&after), ["id", "team_id", "n", "m"]);
    }

    /// A shape's plan is kept only if, with the first statement's values in,
    /// it is the plan made for that statement. A planner that gave something
    /// else for the shape (as one that read a value while planning would for
    /// some value) leaves the shape with no plan, and every statement of it
    /// planned by itself.
    #[test]
    fn a_shape_whose_plan_is_not_the_statements_is_not_kept() {
        let mut d = Db::in_memory();
        d.execute("CREATE TABLE t (a INT, b INT)").unwrap();
        d.execute("INSERT INTO t (a, b) VALUES (5, 1), (1, 5), (5, 5)").unwrap();
        let peel: fn(&Kept) -> Option<&query::Plan> = |k| match k {
            Kept::Query(p) => Some(p),
            _ => None,
        };
        let on_a = crate::sql::shaped("SELECT id FROM t WHERE a = 5").unwrap();
        let on_b = crate::sql::shaped("SELECT id FROM t WHERE b = 5").unwrap();
        let (Stmt::Select(qa), Stmt::Select(shape_b)) = (&on_a.stmt, &on_b.fill.shape.stmt) else { panic!() };
        let fresh = || query::plan(&d.st, qa);
        // The shape's planner plans the other query.
        let wrong = |_: &Stmt, v: &[Value]| Some(query::plan_shape(&d.st, shape_b, v));
        for _ in 0..3 {
            let got = d.kept_or(Some(&on_a.fill), &fresh, &wrong, &query::fill, Kept::Query, peel).unwrap();
            assert!(got == fresh().unwrap());
            assert_eq!(d.kept_plans(), (0, 1));
        }
        // With the shape's own planner the plan is kept, and filled is the statement's.
        let on_a7 = crate::sql::shaped("SELECT id FROM t WHERE a = 7").unwrap();
        let Stmt::Select(q7) = &on_a7.stmt else { panic!() };
        d.plans.write().unwrap().clear();
        let right = |s: &Stmt, v: &[Value]| match s {
            Stmt::Select(q) => Some(query::plan_shape(&d.st, q, v)),
            _ => None,
        };
        d.kept_or(Some(&on_a.fill), &fresh, &right, &query::fill, Kept::Query, peel).unwrap();
        assert_eq!(d.kept_plans(), (1, 0));
        // The kept plan is used: no plan is made for the statement, unless
        // BEENGA_KEPT_CHECK asks for one to compare.
        let made = std::cell::Cell::new(0);
        let counted = || {
            made.set(made.get() + 1);
            query::plan(&d.st, q7)
        };
        let got = d.kept_or(Some(&on_a7.fill), &counted, &right, &query::fill, Kept::Query, peel).unwrap();
        assert_eq!(made.get(), kept_check() as u32);
        assert!(got == query::plan(&d.st, q7).unwrap());
        // Reaching the tables to change them, by any way, is a change of
        // definitions: a plan kept before it isn't used after.
        let before = d.st.defs();
        let _ = d.st.tables.get("t");
        assert_eq!(d.st.defs(), before);
        let _ = d.st.tables.get_mut("t");
        assert_ne!(d.st.defs(), before);
        // A plan with a placeholder left in never gives rows.
        let unfilled = query::plan_shape(&d.st, shape_b, &on_b.fill.values).unwrap();
        assert!(query::run_planned(&d.st, unfilled).unwrap_err().to_string().contains("placeholder 1 has no value"));
    }

    /// A value in every place of every function there is, inside what reads
    /// a function's type (IF, CASE, COALESCE, arithmetic, a comparison): the
    /// plan kept from one value, with another in, is the plan made for that
    /// other. Taken from the planner's own list, so a new function is here
    /// as soon as it exists.
    #[test]
    fn a_plan_kept_from_one_value_is_the_plan_for_any_other() {
        let mut d = Db::in_memory();
        d.execute("CREATE TABLE t (a INT, p DECIMAL(8,3), s VARCHAR(20), KEY k (a))").unwrap();
        d.execute("INSERT INTO t (a, p, s) VALUES (1, 5.555, 'x')").unwrap();
        let sets: &[&[&str]] = &[&["0", "1", "2", "3", "7"], &["-0", "-1", "-2"], &["1.5", "2.0", "0.1"], &["'a'", "'2'", "'2026-01-01'", "''"]];
        let around = ["{} = 1", "IF(a = 1, 1, {}) + 0 = 1", "CASE WHEN a = 1 THEN 1 ELSE {} END * 1.5 > 0", "COALESCE({}, p, 1) = 1", "NULLIF({}, 1) + 1 = 2", "a = {}", "a IN (SELECT a FROM t WHERE p > {})"];
        let mut texts: Vec<String> = Vec::new();
        for (f, lo, hi) in query::FUNCS.iter().filter(|(f, _, _)| !f.starts_with('_')) {
            for n in [*lo, lo + 1, lo + 2] {
                if n > *hi || n == 0 {
                    continue;
                }
                for at in 0..n {
                    let args: Vec<&str> = (0..n).map(|i| if i == at { "{}" } else { ["p", "a", "2"][i % 3] }).collect();
                    texts.push(format!("{f}({})", args.join(", ")));
                }
            }
        }
        let functions = texts.len();
        texts.extend(["{}", "a + {}", "p * {}", "p / {}", "-{}", "a IN (1, {})", "a BETWEEN {} AND 5", "s LIKE {}", "CAST({} AS SIGNED)", "p - -{}"].map(String::from));
        let (mut compared, mut kept) = (0, 0);
        for call in &texts {
            for w in around {
                for having in [false, true] {
                    let cond = w.replace("{}", call);
                    let text = if having { format!("SELECT a FROM t GROUP BY a HAVING SUM({}) > 0", cond.replace("(SELECT a FROM t", "(SELECT 1 FROM t")) } else { format!("SELECT id FROM t WHERE {cond}") };
                    for values in sets {
                        let read = |v: &str| crate::sql::shaped(&text.replace("{}", v));
                        let Some(first) = read(values[0]).filter(|s| s.fill.shape.plannable) else { continue };
                        let Stmt::Select(shape) = &first.fill.shape.stmt else { panic!() };
                        let Ok(plan) = query::plan_shape(&d.st, shape, &first.fill.values) else { continue };
                        let Stmt::Select(q) = &first.stmt else { panic!() };
                        // Kept only if it is the first statement's plan.
                        if !query::plan(&d.st, q).is_ok_and(|p| query::fill(&plan, &first.fill.values).is_ok_and(|x| x == p)) {
                            continue;
                        }
                        kept += 1;
                        for v in &values[1..] {
                            let s = read(v).unwrap();
                            if s.fill.shape.id != first.fill.shape.id {
                                continue;
                            }
                            let Stmt::Select(q) = &s.stmt else { panic!() };
                            assert!(query::fill(&plan, &s.fill.values).unwrap() == query::plan(&d.st, q).unwrap(), "{text} kept from {} and used for {v}", values[0]);
                            compared += 1;
                        }
                    }
                }
            }
        }
        assert!(functions > 150 && kept > 2000 && compared > 4000, "{functions} calls, {kept} plans kept, {compared} compared");
        println!("{functions} calls, {kept} plans kept, {compared} compared");
    }
}
