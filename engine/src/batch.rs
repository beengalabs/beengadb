//! An INSERT of many rows, made ready before it has the database.
//!
//! The rows, their totals and their entry in the log are made while others
//! have the database. It is had alone only to look whether all is as it was,
//! to number the rows, and to put them in.
//!
//! Only what is plain comes here: values and no expressions, a table with no
//! owner, links, foreign keys, unique indexes, CHECKs or worked-out columns,
//! and rows that go after every one there is. The rest, whatever has to wait
//! and whatever is refused is left to `Db::insert`, and nothing was changed.

use super::*;
use crate::sql::InsertSource;

/// What making the rows needs of the database.
pub struct BatchFor {
    t: Arc<Table>,
    meta: Arc<Meta>,
    defs: (u64, u64),
}

pub struct Batch {
    t: Arc<Table>,
    defs: (u64, u64),
    rows: Vec<Row>,
    /// The entry in the log. Rows that were given no id are numbered from 0 in it.
    body: Vec<u8>,
    /// Where in `body` each row's id is.
    at: Vec<usize>,
    /// The ids given, each larger than the one before. None: they take the next ones.
    ids: Option<Vec<u64>>,
    tally: Tally,
    bounds: Vec<Option<(i128, i128)>>,
    bytes: i64,
}

impl Db {
    /// The table such an INSERT is for, if it may be one. For who shares the database.
    pub fn batch_for(&self, conn: Conn, stmt: &Stmt) -> Option<BatchFor> {
        let Stmt::Insert { table, source: InsertSource::Values(rows), on_dup: None, ignore: false, .. } = stmt else { return None };
        if rows.len() < 2 || !self.batches_on || self.txns.contains_key(&conn) {
            return None;
        }
        let t = self.st.tables.get(table)?;
        self.batch_table(t).then(|| BatchFor { t: t.clone(), meta: self.st.tables.meta(t), defs: self.st.defs() })
    }

    fn batch_table(&self, t: &Table) -> bool {
        t.parent.is_none()
            && t.also.is_empty()
            && t.keys.is_empty()
            && self.st.compiled.get(&t.tag).is_some_and(|c| c.sums.is_empty() && c.gens.is_empty() && c.checks.is_empty())
            && self.st.indexes.get(&t.tag).is_some_and(|l| !l.iter().any(|ix| ix.unique))
    }

    /// Put the rows in, with the database alone. None: something is in the
    /// way, nothing was changed, and the statement is to be run as others are.
    pub fn put_batch(&mut self, conn: Conn, b: Batch) -> Option<R<Output>> {
        let (tag, n) = (b.t.tag, b.rows.len() as u64);
        let st = &self.st;
        if b.defs != st.defs() || self.read_only || self.txns.contains_key(&conn) || self.wants.contains_key(&conn) || st.rows.ruled() || !st.open_rules.is_empty() || !st.tops.is_empty() {
            return None;
        }
        if let (Some(limit), Some(now)) = (self.size_limit, st.bytes.as_ref().map(Stored::all)) {
            if (now + b.bytes).max(0) as u64 > limit {
                return None;
            }
        }
        let next = st.next_id[&tag];
        // The next id is past every row there is. If it ever weren't, no row may be written over.
        if st.ids[&tag].last_in(..).is_some_and(|(id, _)| *id >= next) {
            return None;
        }
        let first = b.ids.as_ref().map_or(next, |ids| ids[0]);
        let last = b.ids.as_ref().map_or(next.checked_add(n - 1)?, |ids| ids[ids.len() - 1]);
        if first < next || last >= i64::MAX as u64 {
            return None;
        }
        let Batch { t, rows, mut body, at, ids, tally, bounds, bytes, .. } = b;
        let id = |i: usize| ids.as_ref().map_or(first + i as u64, |ids| ids[i]);
        if !self.txns.is_empty() {
            let (mut read, mut wrote) = (Set::default(), Set::default());
            for i in 0..rows.len() {
                read.rows.insert((tag, id(i)));
                wrote.wrote(&[(tag, id(i))][..].into());
            }
            if !self.blockers_as(conn, &read, &wrote, false).is_empty() {
                return None;
            }
        }
        if ids.is_none() {
            for (i, at) in at.iter().enumerate() {
                body[*at..at + 8].copy_from_slice(&id(i).to_le_bytes());
            }
        }
        // In the log first: refused there, nothing was changed.
        if let Some(log) = &self.log {
            match log.commit(body) {
                Ok(()) => {}
                // With its size in the message, as ever.
                Err(LogError::TooLarge(_)) => return None,
                Err(e) => return Some(Err(Error::Log(e))),
            }
        }
        let st = &mut self.st;
        let (map, indexes) = (st.ids.get_mut(&tag).expect("its ids"), st.indexes.get_mut(&tag).expect("its indexes"));
        for (i, row) in rows.into_iter().enumerate() {
            let id = ids.as_ref().map_or(first + i as u64, |ids| ids[i]);
            let key: Key = [(tag, id)][..].into();
            for ix in indexes.iter_mut() {
                let e = ix.entry(&key, &row);
                ix.map.insert_new((e, id), ());
            }
            map.insert_new(id, key.clone());
            st.rows.put_new(key, row);
        }
        *st.next_id.get_mut(&tag).expect("its next id") = last + 1;
        if let Some(all) = st.bounds.get_mut(&tag) {
            for (had, new) in all.iter_mut().zip(bounds) {
                if let Some((lo, hi)) = new {
                    *had = Some(had.map_or((lo, hi), |(l, h)| (l.min(lo), h.max(hi))));
                }
            }
        }
        if let Some(all) = st.bytes.as_mut() {
            *all.alone() += bytes;
        }
        st.kept.update(&(tag, Key::new()), || Tally::none(&t), |e| e.join(&tally));
        if !t.own_id() {
            self.last_ids.insert(conn, if ids.is_some() { last } else { first });
        }
        self.waits.remove(&conn);
        self.batched += 1;
        self.maybe_checkpoint();
        // MySQL gives the first of the ids it made; the last of those it was given.
        Some(Ok(Output::Done { affected: n, last_id: (!t.own_id()).then_some(if ids.is_some() { last } else { first }), matched: n }))
    }

    /// Such INSERTs so far. For checks.
    #[doc(hidden)]
    pub fn batches(&self) -> u64 {
        self.batched
    }

    /// Whether they are made (true, the default). For checks.
    #[doc(hidden)]
    pub fn set_batches(&mut self, on: bool) {
        self.batches_on = on;
    }
}

/// A plain value, or a number with a minus before it: that is read as two
/// things, and made one here as `query` does (`bind`).
fn literal(e: &Expr) -> Option<Value> {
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

impl BatchFor {
    /// Make the rows and what goes with them. None: it isn't as plain as it
    /// looked, or a value is refused, which the ordinary way says.
    pub fn make(self, stmt: &Stmt, zero_is_next: bool) -> Option<Batch> {
        let Stmt::Insert { cols, source: InsertSource::Values(given), .. } = stmt else { return None };
        let BatchFor { t, meta, defs } = self;
        let vis = &meta.vis;
        // Which places the values are for depends only on how many there are.
        let n = given[0].len();
        if n == 0 || given.iter().any(|r| r.len() != n) {
            return None;
        }
        let to = positions(&t, vis, cols.as_deref(), &[vec![Value::Null; n]]).ok().filter(|to| to.len() == n)?;
        let mut from: Vec<Option<usize>> = vec![None; vis.len()];
        to.iter().enumerate().for_each(|(k, i)| from[*i] = Some(k));
        let (mut rows, mut at, mut ids) = (Vec::with_capacity(given.len()), Vec::with_capacity(given.len()), Vec::new());
        let (mut tally, mut bounds, mut bytes) = (Tally::none(&t), vec![None; t.columns.len()], 0);
        let mut w = crate::catalog::Writer(Vec::with_capacity(given.len() * 64));
        ops_begin(&mut w, given.len());
        for r in given {
            // DEFAULT, and a column's name for its default, are for the other way.
            let below: Option<Vec<Value>> = if r.iter().all(|e| matches!(e, Expr::Lit(_))) { None } else { Some(r.iter().map(literal).collect::<Option<_>>()?) };
            let value = |i: usize| match (from[i], &below) {
                (Some(k), Some(all)) => Some(&all[k]),
                (Some(k), None) => if let Expr::Lit(v) = &r[k] { Some(v) } else { None },
                (None, _) => None,
            };
            let id = match value(0) {
                None | Some(Value::Null) => None,
                Some(v) if zero_is_next && fit(v, &ID_TYPE).is_ok_and(|v| v == Value::Int(0)) => None,
                Some(v) => Some(as_id(v, t.row_name()).ok().filter(|id| *id > 0)?),
            };
            if let Some(id) = id {
                // Each after the one before; all given, or none.
                if ids.len() != rows.len() || ids.last().is_some_and(|l| *l >= id) {
                    return None;
                }
                ids.push(id);
            } else if !ids.is_empty() {
                return None;
            }
            let row = stored_row(&t, vis, value).ok()?;
            let key: Key = [(t.tag, id.unwrap_or(0))][..].into();
            at.push(op_put(&mut w, &key, &row));
            tally.count(&row, true);
            for (b, v) in bounds.iter_mut().zip(&row) {
                if let Some(n) = number(v) {
                    *b = Some(b.map_or((n, n), |(lo, hi): (i128, i128)| (lo.min(n), hi.max(n))));
                }
            }
            bytes += row_bytes(&key, &row);
            rows.push(row);
        }
        Some(Batch { t, defs, rows, body: w.0, at, ids: (!ids.is_empty()).then_some(ids), tally, bounds, bytes })
    }
}
