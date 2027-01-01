//! With a page file, taking back n rows cost
//! n times n. The limits are far above what it takes and far below what it took.
use beenga_engine::db::Paging;
use beenga_engine::log::{Disk, Flush};
use beenga_engine::Db;
use std::time::Instant;

fn paged(name: &str) -> Db {
    let dir = std::env::temp_dir().join(format!("beenga-second-undo-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("db.log");
    Db::open_paged(Paging { every: 0, ..Paging::new(dir.join("db.pages")) }, |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0
}

fn many(n: usize) -> String {
    format!("INSERT INTO t (n) VALUES {}", vec!["(1)"; n].join(","))
}

/// The same rollback at doubling sizes, after a checkpoint and without one.
#[test]
fn rollback_of_an_insert_after_a_checkpoint() {
    for base in [false, true] {
        for n in [1000usize, 2000, 4000, 8000, 16000] {
            let mut d = paged(&format!("a{base}{n}"));
            d.execute("CREATE TABLE t (n INT NOT NULL)").unwrap();
            d.execute(&many(1000)).unwrap();
            if base {
                d.checkpoint().unwrap();
            }
            d.execute("BEGIN").unwrap();
            let t = Instant::now();
            d.execute(&many(n)).unwrap();
            let put = t.elapsed();
            let t = Instant::now();
            d.execute("ROLLBACK").unwrap();
            let back = t.elapsed();
            eprintln!("checkpoint {base}, {n} rows: put in {put:?}, taken back {back:?}");
            assert!(back.as_secs() < 3, "{n} rows taken back in {back:?}");
        }
    }
}

/// Rolling back one row, after the end of the table was deleted.
#[test]
fn rollback_of_one_row_past_a_deleted_tail() {
    for gone in [0u64, 10_000, 20_000, 40_000] {
        let mut d = paged(&format!("b{gone}"));
        d.execute("CREATE TABLE t (n INT NOT NULL)").unwrap();
        d.execute(&many(50_000)).unwrap();
        d.checkpoint().unwrap();
        d.execute(&format!("DELETE FROM t WHERE id > {}", 50_000 - gone)).unwrap();
        let t = Instant::now();
        for _ in 0..5 {
            d.execute("BEGIN").unwrap();
            d.execute("INSERT INTO t (n) VALUES (1)").unwrap();
            d.execute("ROLLBACK").unwrap();
        }
        let one = t.elapsed() / 5;
        eprintln!("{gone} deleted at the end: one rollback {one:?}");
        assert!(one.as_millis() < 10, "{one:?}");
    }
}

/// A statement refused at its last row, and one stopped by nothing: a time
/// limit says nothing of taking back.
#[test]
fn a_refused_insert_after_a_checkpoint() {
    for base in [false, true] {
        let mut d = paged(&format!("c{base}"));
        d.execute("CREATE TABLE t (n INT NOT NULL CHECK (n > 0))").unwrap();
        d.execute(&many(1000)).unwrap();
        if base {
            d.checkpoint().unwrap();
        }
        d.set_time_limit(Some(std::time::Duration::from_secs(1)));
        let t = Instant::now();
        let r = d.execute(&format!("{}, (0)", many(8000)));
        assert!(r.is_err());
        let took = t.elapsed();
        eprintln!("checkpoint {base}: 8,000 rows and one refused: {took:?}, time limit 1 s");
        assert!(took.as_secs() < 5, "{took:?}");
    }
}

/// An UPDATE of rows, rolled back, in a table whose end was deleted since the checkpoint.
#[test]
fn rollback_of_an_update_with_a_deleted_tail() {
    let mut d = paged("d");
    d.execute("CREATE TABLE t (n INT NOT NULL, c VARCHAR(20))").unwrap();
    d.execute(&many(50_000)).unwrap();
    d.checkpoint().unwrap();
    d.execute("DELETE FROM t WHERE id > 30000").unwrap();
    d.execute("BEGIN").unwrap();
    d.execute("UPDATE t SET c = CONCAT('x', id) WHERE id <= 500").unwrap();
    let t = Instant::now();
    d.execute("ROLLBACK").unwrap();
    let back = t.elapsed();
    eprintln!("500 rows changed, 20,000 deleted at the end: rollback {back:?}");
    assert!(back.as_secs() < 1, "{back:?}");
}

/// What it is for: the next id is past every row there is, whoever put it in,
/// and one that was given back is given again.
#[test]
fn the_next_id_after_a_rollback_is_past_every_row() {
    for base in [false, true] {
        let mut d = paged(&format!("e{base}"));
        d.execute("CREATE TABLE t (n INT NOT NULL)").unwrap();
        d.execute(&many(10)).unwrap();
        if base {
            d.checkpoint().unwrap();
        }
        let mut run = |conn: u64, sql: &str| {
            let s = beenga_engine::sql::parse(sql).unwrap().remove(0);
            d.run_as(conn, s, false).unwrap()
        };
        let next = |run: &mut dyn FnMut(u64, &str) -> beenga_engine::Output| match run(3, "INSERT INTO t (n) VALUES (9)") {
            beenga_engine::Output::Done { last_id, .. } => last_id.unwrap(),
            _ => unreachable!(),
        };
        run(1, "BEGIN");
        run(1, "INSERT INTO t (n) VALUES (1), (1), (1)");
        run(1, "ROLLBACK");
        assert_eq!(next(&mut run), 11, "given back");
        run(1, "BEGIN");
        run(1, "INSERT INTO t (id, n) VALUES (500, 1), (90, 1), (700, 1)");
        run(2, "INSERT INTO t (id, n) VALUES (60, 2), (40, 2)");
        run(1, "INSERT INTO t (n) VALUES (1), (1)");
        run(1, "ROLLBACK");
        assert_eq!(next(&mut run), 61, "past another's");
        assert_eq!(next(&mut run), 62);
    }
}
