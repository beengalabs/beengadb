//! A reader saw one part of a COMMIT, and after that not another part.
use beenga_engine::db::Conn;
use beenga_engine::sql::{parse, shaped, Stmt};
use beenga_engine::turns::Turns;
use beenga_engine::{Db, Error, Flush, Output};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};

fn once(db: &Turns<Db>, conn: Conn, sql: &str) -> Result<Output, Error> {
    let (stmt, fill) = match shaped(sql) {
        Some(s) => (s.stmt, Some(s.fill)),
        None => (parse(sql).unwrap().remove(0), None),
    };
    if let (Stmt::Select(_), Some(f)) = (&stmt, &fill) {
        if let Some(g) = db.small().unwrap().small_read(conn, &stmt, f) {
            return g.finish(f);
        }
    } else {
        let d = db.small().unwrap();
        let r = d.small(conn, &stmt, fill.as_ref()).or_else(|| if Db::was_busy() { d.small_or_wait(conn, &stmt, fill.as_ref()) } else { None });
        drop(d);
        if let Some(r) = r {
            return r;
        }
    }
    db.alone().unwrap().run_kept(conn, stmt, false, fill.as_ref())
}

fn number(db: &Turns<Db>, conn: Conn, sql: &str) -> i64 {
    match once(db, conn, sql).unwrap() {
        Output::Rows { rows, .. } => rows[0][0].to_string().parse().unwrap(),
        o => panic!("{o:?}"),
    }
}

/// One transaction at a time adds 1 to both rows (or adds to one and sets the
/// other). Whoever has seen it in the first, and only then looks at the
/// second, must see it there too.
fn seen_whole(second: fn(i64) -> String) {
    let path = std::env::temp_dir().join(format!("beenga-review-reads-{}-{}", std::process::id(), second(0).len()));
    let _ = std::fs::remove_file(&path);
    let db = Turns::new(Db::open(&path, Flush::Never).unwrap().0);
    once(&db, 0, "CREATE TABLE t (n INT NOT NULL)").unwrap();
    once(&db, 0, "INSERT INTO t (n) VALUES (0),(0)").unwrap();
    let (stop, reads, commits) = (AtomicBool::new(false), AtomicU64::new(0), AtomicU64::new(0));
    let bad = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        let (db, stop, reads, commits, bad) = (&db, &stop, &reads, &commits, &bad);
        s.spawn(move || {
            let mut i = 0;
            while !stop.load(SeqCst) {
                i += 1;
                for q in ["BEGIN".to_string(), "UPDATE t SET n = n + 1 WHERE id = 1".into(), second(i), "COMMIT".into()] {
                    once(db, 1, &q).unwrap();
                }
                commits.fetch_add(1, SeqCst);
            }
        });
        for c in 2..5 {
            s.spawn(move || {
                while !stop.load(SeqCst) {
                    let first = number(db, c, "SELECT n FROM t WHERE id = 1");
                    let then = number(db, c, "SELECT n FROM t WHERE id = 2");
                    reads.fetch_add(1, SeqCst);
                    if then < first {
                        bad.lock().unwrap().push((first, then));
                    }
                }
            });
        }
        let from = std::time::Instant::now();
        while from.elapsed().as_secs() < 3 && bad.lock().unwrap().is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        stop.store(true, SeqCst);
    });
    let small = db.read().unwrap().small_reads();
    let _ = std::fs::remove_file(&path);
    let bad = bad.into_inner().unwrap();
    println!("{commits:?} commits, {reads:?} pairs of reads, {small} reads beside writes, {} saw half", bad.len());
    assert!(bad.is_empty(), "(row 1, then row 2): {:?}", &bad[..bad.len().min(5)]);
}

#[test]
fn both_added_to() {
    seen_whole(|_| "UPDATE t SET n = n + 1 WHERE id = 2".into());
}

#[test]
fn one_added_to_and_one_set() {
    seen_whole(|i| format!("UPDATE t SET n = {i} WHERE id = 2"));
}
