//! An id was given twice, and a committed row written over.
use beenga_engine::db::{Conn, Error};
use beenga_engine::sql::{parse, shaped, Stmt};
use beenga_engine::turns::Turns;
use beenga_engine::{Db, Flush, Output};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::Barrier;

fn once(db: &Turns<Db>, conn: Conn, sql: &str) -> Result<Output, Error> {
    let (stmt, fill) = match shaped(sql) {
        Some(s) => (s.stmt, Some(s.fill)),
        None => (parse(sql).unwrap().remove(0), None),
    };
    if !matches!(stmt, Stmt::Select(_)) {
        let d = db.small().unwrap();
        let r = d.small(conn, &stmt, fill.as_ref()).or_else(|| if Db::was_busy() { d.small_or_wait(conn, &stmt, fill.as_ref()) } else { None });
        drop(d);
        if let Some(r) = r {
            return r;
        }
    }
    db.alone().unwrap().run_kept(conn, stmt, false, fill.as_ref())
}

fn count(db: &Turns<Db>) -> u64 {
    match once(db, 0, "SELECT COUNT(*) FROM t").unwrap() {
        Output::Rows { rows, .. } => rows[0][0].to_string().parse().unwrap(),
        o => panic!("{o:?}"),
    }
}

fn show(db: &Turns<Db>, sql: &str) -> String {
    format!("{:?}", once(db, 0, sql))
}

/// One connection inserts without an id, another gives the id that is next.
/// Whoever is second must get another id, or be refused.
#[test]
fn an_insert_never_writes_over_a_committed_row() {
    let path = std::env::temp_dir().join(format!("beenga-review-ids-{}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let db = Turns::new(Db::open(&path, Flush::Never).unwrap().0);
    once(&db, 0, "CREATE TABLE t (who INT NOT NULL)").unwrap();
    let (stop, round) = (AtomicBool::new(false), AtomicU64::new(0));
    let (go, done) = (Barrier::new(3), Barrier::new(3));
    let results = std::sync::Mutex::new(Vec::new());
    let from = std::time::Instant::now();
    let mut bad = None;
    let mut others = 0;
    std::thread::scope(|s| {
        for who in [1u64, 2] {
            let (db, stop, round, go, done, results) = (&db, &stop, &round, &go, &done, &results);
            s.spawn(move || loop {
                go.wait();
                if stop.load(SeqCst) {
                    return;
                }
                let next = round.load(SeqCst);
                let sql = if who == 1 { "INSERT INTO t (who) VALUES (1)".to_string() } else { format!("INSERT INTO t (id, who) VALUES ({next}, 2)") };
                // So that each comes first about as often.
                for _ in 0..(next.wrapping_mul(0x9E37_79B9) >> 7) % 400 {
                    if who == 2 { std::hint::spin_loop() }
                }
                let r = once(db, who, &sql);
                results.lock().unwrap().push((who, r));
                done.wait();
            });
        }
        let mut n = 0u64;
        while bad.is_none() && n < 1500 && from.elapsed().as_secs() < 30 {
            n += 1;
            let next = db.read().unwrap().next_id("t").unwrap();
            let before = count(&db);
            round.store(next, SeqCst);
            go.wait();
            done.wait();
            let r = std::mem::take(&mut *results.lock().unwrap());
            let made = r.iter().filter(|(_, r)| r.is_ok()).count() as u64;
            let after = count(&db);
            others += u64::from(made == 1);
            if after - before != made {
                bad = Some((n, format!("{r:?}"), made, after - before, show(&db, &format!("SELECT id, who FROM t WHERE id >= {next}"))));
            }
        }
        println!("{n} rounds, in {others} one was refused");
        stop.store(true, SeqCst);
        go.wait();
    });
    let _ = std::fs::remove_file(&path);
    assert!(bad.is_none(), "round, answers, rows said to be made, rows made, what is there: {bad:#?}");
}
