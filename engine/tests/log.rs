//! The log: a crash at every byte, damage at every byte, and a disk that
//! fails part-way through a write.

use beenga_engine::log::Mem;
use beenga_engine::*;
use std::io;
use std::sync::{Arc, Mutex};

/// A medium the test can still see after the database has taken it.
#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Mem>>);

impl Medium for Shared {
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

fn open_bytes(b: &[u8]) -> Result<(Db, Recovery), Error> {
    Db::open_on(Box::new(Mem { bytes: b.to_vec(), ..Default::default() }))
}

use beenga_engine::log::Recovery;

/// Everything a database holds, as text.
fn snapshot(db: &mut Db) -> Vec<String> {
    let mut out = Vec::new();
    let names: Vec<String> = db.tables().map(|t| t.name.clone()).collect();
    for n in names {
        out.push(format!("table {n}: {:?}", db.table(&n).unwrap()));
        for r in db.execute(&format!("SELECT * FROM `{n}` ORDER BY id")).unwrap().rows() {
            out.push(r.iter().map(|v| format!("{v:?}")).collect::<Vec<_>>().join("|"));
        }
    }
    out
}

/// A log of a dozen transactions of every kind, with the state after each
/// and the file length after each.
fn history() -> (Vec<u8>, Vec<Vec<String>>, Vec<usize>) {
    let m = Shared::default();
    let (mut db, _) = Db::open_on(Box::new(m.clone())).unwrap();
    let mut states = vec![snapshot(&mut db)];
    let mut ends = vec![m.0.lock().unwrap().bytes.len()];
    let steps = [
        "CREATE TABLE customer (name VARCHAR(20) NOT NULL, born DATE, credit DECIMAL(8,2) DEFAULT 0)",
        "CREATE TABLE product (title TEXT, price DOUBLE, live BOOL)",
        "CREATE TABLE orders IN customer (placed TIMESTAMP, n BIGINT)",
        "CREATE TABLE line IN orders ALSO product (qty SMALLINT UNSIGNED NOT NULL)",
        "INSERT INTO customer (name, born, credit) VALUES ('Ásta', '1990-02-28', 12.5), ('Bo', NULL, -3)",
        "INSERT INTO product (title, price, live) VALUES ('pen', 1.25, true), ('', -0.0, false)",
        "INSERT INTO orders (customer_id, placed, n) VALUES (1, '2026-12-16 10:00:00.000001', -9223372036854775808), (2, NULL, 9223372036854775807)",
        "BEGIN; INSERT INTO line (orders_id, product_id, qty) VALUES (1, 1, 65535); INSERT INTO line (orders_id, product_id, qty) VALUES (2, 2, 0); COMMIT",
        "UPDATE orders SET customer_id = 2 WHERE id = 1",
        "DELETE FROM customer WHERE id = 1",
        "CREATE TABLE note (body TEXT)",
        "DROP TABLE note",
        "UPDATE customer SET credit = credit * 2, name = 'Bö'",
    ];
    for s in steps {
        db.execute_all(s).unwrap_or_else(|e| panic!("{s}: {e}"));
        states.push(snapshot(&mut db));
        ends.push(m.0.lock().unwrap().bytes.len());
    }
    let bytes = m.0.lock().unwrap().bytes.clone();
    (bytes, states, ends)
}

#[test]
fn reopening_gives_back_every_state() {
    let (bytes, states, _) = history();
    let (mut db, rec) = open_bytes(&bytes).unwrap();
    assert_eq!(rec.dropped_tail_bytes, 0);
    assert_eq!(rec.transactions as usize, states.len() - 1);
    assert_eq!(&snapshot(&mut db), states.last().unwrap());
}

#[test]
fn a_crash_at_every_byte() {
    let (bytes, states, ends) = history();
    let mut mid_frame = 0;
    for cut in 0..=bytes.len() {
        let (mut db, rec) = open_bytes(&bytes[..cut]).unwrap_or_else(|e| panic!("cut at {cut}: {e}"));
        // The transactions that fit whole.
        let whole = ends.iter().filter(|e| **e <= cut).count().saturating_sub(1);
        let whole = if cut < 16 { 0 } else { whole };
        assert_eq!(snapshot(&mut db), states[whole], "cut at {cut}");
        assert_eq!(rec.transactions as usize, whole);
        let expected_drop = if cut < 16 { cut } else { cut - ends[whole] };
        assert_eq!(rec.dropped_tail_bytes as usize, expected_drop, "cut at {cut}");
        if expected_drop > 0 && cut >= 16 {
            mid_frame += 1;
        }
        // It takes a new change, and keeps it after another reopen.
        if cut % 7 == 0 || cut == bytes.len() {
            let m = Shared::default();
            m.0.lock().unwrap().bytes = bytes[..cut].to_vec();
            let (mut db, _) = Db::open_on(Box::new(m.clone())).unwrap();
            db.execute("CREATE TABLE after_crash (x INT)").unwrap();
            db.execute("INSERT INTO after_crash (x) VALUES (7)").unwrap();
            drop(db);
            let (mut db, rec) = Db::open_on(Box::new(m)).unwrap();
            assert_eq!(rec.dropped_tail_bytes, 0);
            assert_eq!(db.execute("SELECT x FROM after_crash").unwrap().rows()[0][0], Value::Int(7));
        }
    }
    eprintln!("crash: {} cuts of a {}-byte log, {mid_frame} inside a frame", bytes.len() + 1, bytes.len());
    assert!(mid_frame > 500, "only {mid_frame} cuts landed inside a frame");
}

#[test]
fn damage_at_every_byte_is_refused_or_drops_only_the_last_write() {
    let (bytes, states, ends) = history();
    let last_start = ends[ends.len() - 2];
    let (mut refused, mut tail) = (0, 0);
    for i in 0..bytes.len() {
        for flip in [0x01u8, 0x80, 0xFF] {
            let mut b = bytes.clone();
            b[i] ^= flip;
            let m = Shared::default();
            m.0.lock().unwrap().bytes = b.clone();
            match Db::open_on(Box::new(m.clone())) {
                Err(_) => {
                    refused += 1;
                    assert_eq!(m.0.lock().unwrap().bytes, b, "a refused open changed the file (byte {i})");
                }
                Ok((mut db, rec)) => {
                    // Only damage inside the last transaction can pass as an unfinished write.
                    assert!(i >= last_start, "damage at byte {i} was accepted");
                    assert_eq!(rec.transactions as usize, states.len() - 2);
                    assert_eq!(snapshot(&mut db), states[states.len() - 2]);
                    tail += 1;
                }
            }
        }
    }
    assert!(refused > 3 * last_start - 10, "refused {refused}");
    eprintln!("damage: {refused} refused, {tail} read as an unfinished last write");
}

#[test]
fn a_disk_that_fails_part_way_through_a_write() {
    let (bytes, states, _) = history();
    let committed = states.last().unwrap().clone();
    let stmt = "INSERT INTO customer (name) VALUES ('new one')";
    // How long that write is.
    let m = Shared::default();
    m.0.lock().unwrap().bytes = bytes.clone();
    let (mut db, _) = Db::open_on(Box::new(m.clone())).unwrap();
    db.execute(stmt).unwrap();
    let frame_len = m.0.lock().unwrap().bytes.len() - bytes.len();
    drop(db);

    for written in 0..=frame_len + 1 {
        for truncate_fails in [false, true] {
            let m = Shared::default();
            m.0.lock().unwrap().bytes = bytes.clone();
            let (mut db, _) = Db::open_on(Box::new(m.clone())).unwrap();
            {
                let mut g = m.0.lock().unwrap();
                g.fail_append_after = Some(written);
                g.fail_truncate = truncate_fails;
            }
            assert!(matches!(db.execute(stmt), Err(Error::Log(_))), "written {written}");
            assert_eq!(snapshot(&mut db), committed, "a failed write is visible (written {written})");
            if truncate_fails && written > 0 {
                // The half frame couldn't be taken back: no more writes until reopened.
                assert!(db.execute("INSERT INTO customer (name) VALUES ('x')").is_err());
            } else {
                // The half frame was taken back, so the next write works.
                assert_eq!(m.0.lock().unwrap().bytes, bytes, "the half frame was left (written {written})");
            }
            m.0.lock().unwrap().fail_truncate = false;
            drop(db);
            let (mut db, _) = Db::open_on(Box::new(m.clone())).unwrap();
            let after = snapshot(&mut db);
            if truncate_fails && written >= frame_len {
                // Every byte reached the disk and the disk said it failed. The
                // change is there after a restart: the case every database has.
                assert_ne!(after, committed);
            } else {
                assert_eq!(after, committed, "written {written}, truncate fails {truncate_fails}");
            }
        }
    }
}

#[test]
fn not_a_log() {
    assert!(matches!(open_bytes(b"hello world, this is not a log file"), Err(Error::Log(_))));
    assert!(matches!(open_bytes(b"BEENGA02xxxxxxxx"), Err(Error::Log(_))), "an older kind of log isn't this engine's");
    assert!(matches!(open_bytes(b"x"), Err(Error::Log(_))));
    let (_, rec) = open_bytes(b"BEENG").unwrap();
    assert_eq!(rec.dropped_tail_bytes, 5, "a crash while the header was written");
    let (_, rec) = open_bytes(b"").unwrap();
    assert_eq!(rec.transactions, 0);
}

#[test]
fn a_real_file() {
    let dir = std::env::temp_dir().join(format!("beenga-engine-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db.log");
    let _ = std::fs::remove_file(&path);
    {
        let (mut db, _) = Db::open(&path, Flush::System).unwrap();
        db.execute_all("CREATE TABLE t (s TEXT); INSERT INTO t (s) VALUES ('kept')").unwrap();
    }
    // A crash in the middle of the next write.
    let mut b = std::fs::read(&path).unwrap();
    let good = b.len();
    b.extend([9, 0, 0, 0, 1]);
    std::fs::write(&path, &b).unwrap();
    let (mut db, rec) = Db::open(&path, Flush::System).unwrap();
    assert_eq!(rec.dropped_tail_bytes, 5);
    assert_eq!(std::fs::metadata(&path).unwrap().len() as usize, good);
    assert_eq!(db.execute("SELECT s FROM t").unwrap().rows()[0][0], Value::Text("kept".into()));
    std::fs::remove_dir_all(&dir).unwrap();
}
