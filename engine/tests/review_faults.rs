//! Real faults found in a review of small writes and reads that run at once.

use beenga_engine::db::{Conn, Error};
use beenga_engine::log::{Medium, Mem};
use beenga_engine::sql::{parse, shaped, Fill, Stmt};
use beenga_engine::turns::Turns;
use beenga_engine::types::Value;
use beenga_engine::{Db, Output};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

fn exec(db: &Turns<Db>, conn: Conn, sql: &str) -> Result<Output, Error> {
    let (stmt, fill) = match shaped(sql) {
        Some(s) => (s.stmt, Some(s.fill)),
        None => (parse(sql).unwrap().remove(0), None),
    };
    if let (Stmt::Select(_), Some(f)) = (&stmt, &fill) {
        if let Some(g) = db.small().unwrap().small_read(conn, &stmt, f) {
            return g.finish(f);
        }
        if let Some(r) = db.read().unwrap().read_kept(conn, &stmt, Some(f)) {
            return r;
        }
    } else if let Some(r) = db.small().unwrap().small(conn, &stmt, fill.as_ref()) {
        return r;
    }
    db.alone().unwrap().run_kept(conn, stmt, false, fill.as_ref())
}

fn read_int(db: &Turns<Db>, conn: Conn, stmt: &Stmt, fill: &Fill) -> (i64, bool) {
    let got = db.small().unwrap().small_read(conn, stmt, fill);
    let (out, beside) = match got {
        Some(g) => (g.finish(fill).unwrap(), true),
        None => {
            // Re-plan after KEPT_USES (1,024) reads.
            let got = db.read().unwrap().read_kept(conn, stmt, Some(fill));
            let out = got
                .unwrap_or_else(|| db.alone().unwrap().run_kept(conn, stmt.clone(), false, Some(fill)))
                .unwrap();
            (out, false)
        }
    };
    match out {
        Output::Rows { rows, .. } => match &rows[0][0] {
            Value::Int(n) => (*n, beside),
            v => panic!("unexpected value: {v:?}"),
        },
        o => panic!("unexpected output: {o:?}"),
    }
}

/// Fault 1 (Isolation / Read Committed):
/// During `Db::small_commit`, deferred additions (`owed`) are written to
/// `st.rows` via `small_change` BEFORE `o.remove(conn)`, after appending
/// `Undo::Row` notes to `x.undo` WITHOUT adding those rows to `x.wrote`.
/// A concurrent single-id `Db::small_read` (`span.0 == span.1`) finds open
/// transactions via `blockers_in(o, conn, &read, &Set::default(), false)`.
/// `blockers_by` only checks `t.owes` against `wrote` (empty for reads),
/// never against `read`, so it misses the committing transaction and exposes
/// the newly applied `owed` row while the transaction's `wrote` row (and
/// later `owed` rows) are still reverted / unapplied.
///
/// Here writer T1 atomically increments rows 1..=300 (deferred additions ->
/// `T1.owed`) and sets row 301 to the round number (non-addition -> `T1.wrote`).
/// Readers read id=1 first and id=301 immediately after, both via single-id
/// `small_read`. Under Read Committed, since id=301 is read strictly after
/// id=1 and both only advance together in T1, `v1 > v301` is impossible.
#[test]
fn review_single_id_small_read_sees_half_committed_owed_transaction() {
    let db = Turns::new(Db::in_memory());
    let count = 301usize;
    exec(&db, 0, "CREATE TABLE a (n INT NOT NULL, moved INT NOT NULL)").unwrap();
    let vals = vec!["(0, 0)"; count].join(",");
    exec(&db, 0, &format!("INSERT INTO a (n, moved) VALUES {vals}")).unwrap();

    // Warm up kept plans so UPDATEs and single-id SELECTs run via small/small_read.
    for _ in 0..3 {
        exec(&db, 1, "UPDATE a SET n = n + 0 WHERE id = 1").unwrap();
        exec(&db, 1, "UPDATE a SET n = 0, moved = moved * 1 WHERE id = 301").unwrap();
        exec(&db, 2, "SELECT n FROM a WHERE id = 1").unwrap();
    }

    let q1 = shaped("SELECT n FROM a WHERE id = 1").unwrap();
    let q301 = shaped("SELECT n FROM a WHERE id = 301").unwrap();
    // Confirm both queries actually use small_read.
    assert_eq!(read_int(&db, 2, &q1.stmt, &q1.fill), (0, true));
    assert_eq!(read_int(&db, 2, &q301.stmt, &q301.fill), (0, true));

    let stop = AtomicBool::new(false);
    let anomalies = AtomicU64::new(0);
    let sample: Mutex<Option<(i64, i64)>> = Mutex::new(None);

    std::thread::scope(|s| {
        for reader in 2..=5u64 {
            let (db, q1, q301, stop, anomalies, sample) = (&db, &q1, &q301, &stop, &anomalies, &sample);
            s.spawn(move || {
                while !stop.load(SeqCst) {
                    let (v1, b1) = read_int(db, reader, &q1.stmt, &q1.fill);
                    let (v301, b301) = read_int(db, reader, &q301.stmt, &q301.fill);
                    if b1 && b301 && v1 > v301 {
                        anomalies.fetch_add(1, SeqCst);
                        let mut g = sample.lock().unwrap();
                        if g.is_none() {
                            *g = Some((v1, v301));
                        }
                        stop.store(true, SeqCst);
                        break;
                    }
                }
            });
        }

        for round in 1..=200i64 {
            if stop.load(SeqCst) {
                break;
            }
            let was = db.read().unwrap().small_made();
            exec(&db, 1, "BEGIN").unwrap();
            for id in 1..=300 {
                exec(&db, 1, &format!("UPDATE a SET n = n + 1 WHERE id = {id}")).unwrap();
            }
            exec(&db, 1, &format!("UPDATE a SET n = {round}, moved = moved * 1 WHERE id = 301")).unwrap();
            exec(&db, 1, "COMMIT").unwrap();
            assert!(
                db.read().unwrap().small_made() >= was + 303,
                "expected BEGIN + 301 UPDATEs + COMMIT to all run as small writes"
            );
        }
        stop.store(true, SeqCst);
    });

    let seen = anomalies.load(SeqCst);
    assert_eq!(
        seen, 0,
        "single-id small_read observed half-committed transaction ({seen} times, e.g. id=1 saw v1={:?} > id=301 saw v301)",
        *sample.lock().unwrap()
    );
}

/// Variant of Fault 1 with ONLY deferred additions (no `wrote` rows at all):
/// During `small_commit`'s loop over `made`, row 1 is updated before row 300.
/// Because single-id `small_read` misses `T1.owes` in `blockers_in`, a reader
/// reading id=1 then id=300 observes `v1 > v300` (half a pure-addition txn).
#[test]
fn review_single_id_small_read_sees_half_committed_pure_addition_transaction() {
    let db = Turns::new(Db::in_memory());
    let count = 300usize;
    exec(&db, 0, "CREATE TABLE b (n INT NOT NULL)").unwrap();
    let vals = vec!["(0)"; count].join(",");
    exec(&db, 0, &format!("INSERT INTO b (n) VALUES {vals}")).unwrap();

    for _ in 0..3 {
        exec(&db, 1, "UPDATE b SET n = n + 0 WHERE id = 1").unwrap();
        exec(&db, 2, "SELECT n FROM b WHERE id = 1").unwrap();
    }

    let q1 = shaped("SELECT n FROM b WHERE id = 1").unwrap();
    let q300 = shaped("SELECT n FROM b WHERE id = 300").unwrap();
    assert_eq!(read_int(&db, 2, &q1.stmt, &q1.fill), (0, true));
    assert_eq!(read_int(&db, 2, &q300.stmt, &q300.fill), (0, true));

    let stop = AtomicBool::new(false);
    let anomalies = AtomicU64::new(0);
    let sample: Mutex<Option<(i64, i64)>> = Mutex::new(None);

    std::thread::scope(|s| {
        for reader in 2..=5u64 {
            let (db, q1, q300, stop, anomalies, sample) = (&db, &q1, &q300, &stop, &anomalies, &sample);
            s.spawn(move || {
                while !stop.load(SeqCst) {
                    let (v1, b1) = read_int(db, reader, &q1.stmt, &q1.fill);
                    let (v300, b300) = read_int(db, reader, &q300.stmt, &q300.fill);
                    if b1 && b300 && v1 > v300 {
                        anomalies.fetch_add(1, SeqCst);
                        let mut g = sample.lock().unwrap();
                        if g.is_none() {
                            *g = Some((v1, v300));
                        }
                        stop.store(true, SeqCst);
                        break;
                    }
                }
            });
        }

        for _ in 1..=200i64 {
            if stop.load(SeqCst) {
                break;
            }
            exec(&db, 1, "BEGIN").unwrap();
            for id in 1..=300 {
                exec(&db, 1, &format!("UPDATE b SET n = n + 1 WHERE id = {id}")).unwrap();
            }
            exec(&db, 1, "COMMIT").unwrap();
        }
        stop.store(true, SeqCst);
    });

    let seen = anomalies.load(SeqCst);
    assert_eq!(
        seen, 0,
        "single-id small_read observed half-committed pure-addition transaction ({seen} times, e.g. (v1, v300)={:?})",
        *sample.lock().unwrap()
    );
}

#[derive(Clone, Default)]
struct SharedMem(Arc<Mutex<Mem>>);

impl Medium for SharedMem {
    fn read_all(&mut self) -> io::Result<Vec<u8>> {
        self.0.lock().unwrap().read_all()
    }
    fn append(&mut self, b: &[u8]) -> io::Result<()> {
        self.0.lock().unwrap().append(b)
    }
    fn truncate(&mut self, n: u64) -> io::Result<()> {
        self.0.lock().unwrap().truncate(n)
    }
}

/// Fault 2 (State divergence on log refusal):
/// `Db::small_insert` advances `self.st.next_id` before calling `small_make`.
/// If `log.commit` refuses an autocommit INSERT, `small_insert` returns the
/// `Error::Log` without rolling back `next_id`, whereas the `Alone` path
/// (`Db::insert` + `Db::commit`) undoes `next_id` on log refusal and log
/// replay does not have the refused insert.
#[test]
fn review_small_insert_log_refusal_leaks_next_id() {
    let m = SharedMem::default();
    let db = Turns::new(Db::open_on(Box::new(m.clone())).unwrap().0);
    exec(&db, 1, "CREATE TABLE t (n INT NOT NULL)").unwrap();
    exec(&db, 1, "INSERT INTO t (n) VALUES (1)").unwrap();
    assert_eq!(db.read().unwrap().next_id("t"), Some(2));

    // Refuse the very next log append (auto-assigned id).
    m.0.lock().unwrap().fail_append_after = Some(0);
    let ins_auto = parse("INSERT INTO t (n) VALUES (99)").unwrap().remove(0);
    let r = db
        .small()
        .unwrap()
        .small(1, &ins_auto, None)
        .expect("auto-id INSERT should run as small write");
    assert!(matches!(r, Err(Error::Log(_))), "expected log error, got {r:?}");
    let live_after_auto = db.read().unwrap().next_id("t");

    // Also test explicit id.
    m.0.lock().unwrap().fail_append_after = Some(0);
    let ins = parse("INSERT INTO t (id, n) VALUES (500, 99)").unwrap().remove(0);
    let r = db
        .small()
        .unwrap()
        .small(1, &ins, None)
        .expect("INSERT should run as small write");
    assert!(matches!(r, Err(Error::Log(_))), "expected log error, got {r:?}");

    // Nothing should have changed when the log refused either insert.
    let live_next = db.read().unwrap().next_id("t");
    let replayed = Db::open_on(Box::new(m.clone())).unwrap().0;
    let replayed_next = replayed.next_id("t");
    assert_eq!(
        (live_after_auto, live_next),
        (replayed_next, replayed_next),
        "small_insert leaked next_id on log refusal: after_auto={live_after_auto:?}, after_explicit={live_next:?}, replayed={replayed_next:?}"
    );
}

/// Fault 3 (Contention on transactional additions omits `BUSY = true`, forcing
/// `Alone` and poisoning `Shape::not_small` server-wide):
/// When a transactional `UPDATE t SET n = n + 1 WHERE id = ?` meets another
/// transaction holding row 1, `Db::small_add` returns `None` without setting
/// `BUSY = true` or calling `small_wait`. In `Base::beside`, `!Db::was_busy()`
/// causes `shape.was_small(false)`, so after 8 conflicts the shape stops
/// running beside others for 63 out of every 64 statements across all clients.
#[test]
fn review_transactional_addition_contention_fails_to_set_busy_and_poisons_shape() {
    let db = Turns::new(Db::in_memory());
    exec(&db, 1, "CREATE TABLE t (n INT NOT NULL)").unwrap();
    exec(&db, 1, "INSERT INTO t (n) VALUES (10)").unwrap();

    // Use unique table/text so the global Shape cache starts fresh.
    exec(&db, 1, "CREATE TABLE t_add_busy (n INT NOT NULL)").unwrap();
    exec(&db, 1, "INSERT INTO t_add_busy (n) VALUES (10)").unwrap();
    for _ in 0..3 {
        exec(&db, 1, "UPDATE t_add_busy SET n = n + 1 WHERE id = 1").unwrap();
        exec(&db, 1, "UPDATE t_add_busy SET n = 10 WHERE id = 1").unwrap();
    }

    // Conn 1 holds row 1 with a non-addition write.
    exec(&db, 1, "BEGIN").unwrap();
    exec(&db, 1, "UPDATE t_add_busy SET n = 20 WHERE id = 1").unwrap();

    // Conn 2 opens a transaction and tries an addition on row 1.
    exec(&db, 2, "BEGIN").unwrap();
    let s = shaped("UPDATE t_add_busy SET n = n + 1 WHERE id = 1").unwrap();
    let r = db.small().unwrap().small(2, &s.stmt, Some(&s.fill));
    assert!(r.is_none(), "should not succeed while conn 1 holds row 1");
    assert!(
        Db::was_busy(),
        "transactional addition blocked by another txn failed to set Db::was_busy() (small_add returned None directly)"
    );
}
