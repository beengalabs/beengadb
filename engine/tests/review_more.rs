//! A read's panic stopped the database, and the next id went below a row.
use beenga_engine::db::{Conn, Paging};
use beenga_engine::log::{Disk, Medium, Mem};
use beenga_engine::sql::{parse, shaped};
use beenga_engine::turns::Turns;
use beenga_engine::{Db, Error, Flush, Output};
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn alone(db: &Turns<Db>, conn: Conn, sql: &str) -> Result<Output, Error> {
    let (stmt, fill) = match shaped(sql) {
        Some(s) => (s.stmt, Some(s.fill)),
        None => (parse(sql).unwrap().remove(0), None),
    };
    db.alone().unwrap().run_kept(conn, stmt, false, fill.as_ref())
}

fn write(db: &Turns<Db>, conn: Conn, sql: &str) -> Result<Output, Error> {
    let (stmt, fill) = match shaped(sql) {
        Some(s) => (s.stmt, Some(s.fill)),
        None => (parse(sql).unwrap().remove(0), None),
    };
    let r = {
        let d = db.small().unwrap();
        d.small(conn, &stmt, fill.as_ref()).or_else(|| if Db::was_busy() { d.small_or_wait(conn, &stmt, fill.as_ref()) } else { None })
    };
    r.unwrap_or_else(|| db.alone().unwrap().run_kept(conn, stmt, false, fill.as_ref()))
}

/// A read that meets a damaged block: with the other reads it takes only its
/// own statement with it. Beside writes?
#[test]
fn a_read_that_panics_stops_no_one_else() {
    const PAGE: usize = beenga_engine::pages::PAGE;
    let dir = std::env::temp_dir().join(format!("beenga-review-damaged-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (log, pages) = (dir.join("log"), dir.join("pages"));
    let open = || Db::open_paged(Paging { check: 0, cache: 0, every: 0, ..Paging::new(&pages) }, |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0;
    let mut d = open();
    d.execute("CREATE TABLE t (n BIGINT, s TEXT)").unwrap();
    for i in 0..40 {
        d.execute(&format!("INSERT INTO t (n, s) VALUES {}", (0..500).map(|j| format!("({}, '{}')", i * 500 + j, "y".repeat(100))).collect::<Vec<_>>().join(", "))).unwrap();
    }
    d.checkpoint().unwrap();
    drop(d);
    let mut b = std::fs::read(&pages).unwrap();
    b[60 * PAGE + 700] ^= 1;
    for beside in [false, true] {
        // The same damaged file each time, with no mark left by the one before.
        std::fs::write(&pages, &b).unwrap();
        let _ = std::fs::remove_file(beenga_engine::pages::suspect_mark(&pages));
        let db = Turns::new(open());
        let ask = |id: u64| {
            let s = shaped(&format!("SELECT n FROM t WHERE id = {id}")).unwrap();
            if beside {
                let got = db.beside().unwrap().small_read(2, &s.stmt, &s.fill);
                if let Some(g) = got {
                    return g.finish(&s.fill).is_ok();
                }
            }
            let d = db.read().unwrap();
            d.read_kept(2, &s.stmt, Some(&s.fill)).unwrap().is_ok()
        };
        // Its plan is kept from the first on.
        alone(&db, 2, "SELECT n FROM t WHERE id = 1").unwrap();
        let hit = (1..=20_000).step_by(20).find(|id| catch_unwind(AssertUnwindSafe(|| ask(*id))).is_err()).expect("no read met the block");
        let after = db.read().map(|d| d.read_kept(3, &shaped("SELECT n FROM t WHERE id = 1").unwrap().stmt, None).unwrap().is_ok());
        println!("beside writes: {beside}. The read of id {hit} panicked. Another connection's read after it: {after:?}; a write: {:?}", db.alone().map(|_| "goes on"));
        if !beside {
            assert!(after.is_ok());
        } else {
            assert!(after.is_ok(), "one read of one damaged block stopped the whole database");
        }
    }
}

#[derive(Clone, Default)]
struct Slow(Arc<Mutex<Mem>>, Arc<Mutex<Duration>>);
impl Medium for Slow {
    fn read_all(&mut self) -> io::Result<Vec<u8>> {
        self.0.lock().unwrap().read_all()
    }
    fn append(&mut self, b: &[u8]) -> io::Result<()> {
        let d = *self.1.lock().unwrap();
        std::thread::sleep(d);
        self.0.lock().unwrap().append(b)
    }
    fn truncate(&mut self, n: u64) -> io::Result<()> {
        self.0.lock().unwrap().truncate(n)
    }
}

/// No chance in the order that matters: one that is to be refused (its id is
/// held by a SELECT ... FOR UPDATE) waits for its row's lock behind a write of
/// the log; meanwhile another inserts a lower id. The first then sets the next
/// id back below a row that is there, and a later INSERT writes over it.
#[test]
fn the_next_id_never_goes_below_a_row_that_is_there() {
    let m = Slow::default();
    let db = Turns::new(Db::open_on(Box::new(m.clone())).unwrap().0);
    alone(&db, 1, "CREATE TABLE t (who INT NOT NULL)").unwrap();
    alone(&db, 1, "INSERT INTO t (who) VALUES (0),(0),(0)").unwrap();
    // A plan for the UPDATE.
    for _ in 0..3 {
        write(&db, 1, "UPDATE t SET who = who + 1 WHERE id = 1").unwrap();
    }
    let tag = 1u64;
    let at = |t: u64, id: u64| (id ^ (t << 40)).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 54;
    // An id whose lock is row 1's too, whatever the table's tag.
    let far = (8..100_000).find(|x| (0..4).all(|t| at(t, *x) == at(t, 1))).or_else(|| (8..100_000).find(|x| at(tag, *x) == at(tag, 1))).unwrap();
    alone(&db, 9, "BEGIN").unwrap();
    let q = parse(&format!("SELECT * FROM t WHERE id = {far}")).unwrap().remove(0);
    db.alone().unwrap().run_as(9, q, true).unwrap();
    let low = db.read().unwrap().next_id("t").unwrap() + 1;
    *m.1.lock().unwrap() = Duration::from_millis(400);
    std::thread::scope(|s| {
        s.spawn(|| write(&db, 1, "UPDATE t SET who = who + 1 WHERE id = 1").unwrap());
        std::thread::sleep(Duration::from_millis(100));
        s.spawn(|| println!("the one held up: {:?}", write(&db, 2, &format!("INSERT INTO t (id, who) VALUES ({far}, 2)"))));
        std::thread::sleep(Duration::from_millis(100));
        s.spawn(|| println!("the lower id {low}: {:?}", write(&db, 3, &format!("INSERT INTO t (id, who) VALUES ({low}, 3)"))));
    });
    *m.1.lock().unwrap() = Duration::ZERO;
    db.alone().unwrap().stop_waiting(2);
    alone(&db, 9, "ROLLBACK").unwrap();
    println!("far {far}, next id {:?}", db.read().unwrap().next_id("t"));
    for _ in 0..2 {
        println!("{:?}", write(&db, 4, "INSERT INTO t (who) VALUES (4)"));
    }
    let r = format!("{:?}", alone(&db, 1, &format!("SELECT id, who FROM t WHERE id = {low}")).unwrap());
    let again = Turns::new(Db::open_on(Box::new(m.clone())).unwrap().0);
    let r2 = format!("{:?}", alone(&again, 1, &format!("SELECT id, who FROM t WHERE id = {low}")).unwrap());
    println!("row {low}: {r}\nfrom the log: {r2}");
    assert!(r.contains(&format!("[Int({low}), Int(3)]")), "connection 3's committed row was written over");
}
