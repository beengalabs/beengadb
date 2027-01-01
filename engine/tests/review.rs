//! Faults a review found in small writes beside others, each
//! shown by a test that failed before its fix.

use beenga_engine::{Db, Error, Output};
use beenga_engine::sql::{parse, shaped};
use beenga_engine::turns::Turns;
use beenga_engine::log::{Medium, Mem};
use std::io;
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

fn ordinary(db: &Turns<Db>, conn: u64, sql: &str) -> Result<Output, Error> {
    let s = shaped(sql);
    match s {
        Some(s) => db.alone().unwrap().run_kept(conn, s.stmt, false, Some(&s.fill)),
        None => db.alone().unwrap().run_as(conn, parse(sql).unwrap().remove(0), false),
    }
}

fn small(db: &Turns<Db>, conn: u64, sql: &str) -> Result<Output, Error> {
    let s = shaped(sql);
    match s {
        Some(s) => db.small().unwrap().small(conn, &s.stmt, Some(&s.fill)).expect("must take the new path"),
        None => db.small().unwrap().small(conn, &parse(sql).unwrap().remove(0), None).expect("must take the new path"),
    }
}

#[test]
fn point_reads_do_not_observe_half_a_commit_of_deferred_additions() {
    let db = Turns::new(Db::open_on(Box::new(Mem::default())).unwrap().0);
    // As many as a read beside writes looks through.
    let count = 900;
    ordinary(&db, 0, "CREATE TABLE review_add (n INT NOT NULL)").unwrap();
    ordinary(&db, 0, &format!("INSERT INTO review_add (n) VALUES {}", vec!["(0)"; count].join(","))).unwrap();
    ordinary(&db, 0, "UPDATE review_add SET n = n + 1 WHERE id = 999999").unwrap();
    let first = shaped("SELECT n FROM review_add WHERE id = 1").unwrap();
    let last_sql = format!("SELECT n FROM review_add WHERE id = {count}");
    let last = shaped(&last_sql).unwrap();
    ordinary(&db, 2, "SELECT n FROM review_add WHERE id = 1").unwrap();
    ordinary(&db, 2, &last_sql).unwrap();
    small(&db, 1, "BEGIN").unwrap();
    for id in 1..=count {
        small(&db, 1, &format!("UPDATE review_add SET n = n + 1 WHERE id = {id}")).unwrap();
    }
    let start = Barrier::new(2);
    let observed = std::thread::scope(|scope| {
        scope.spawn(|| {
            start.wait();
            small(&db, 1, "COMMIT").unwrap();
        });
        start.wait();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let result = db.small().unwrap().small_read(2, &first.stmt, &first.fill)
                .expect("point read must take the new path").finish(&first.fill).unwrap();
            if result.rows()[0][0].to_string() == "1" {
                break db.small().unwrap().small_read(2, &last.stmt, &last.fill)
                    .expect("point read must take the new path").finish(&last.fill).unwrap().rows()[0][0].to_string();
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_micros(50));
        }
    });
    assert_eq!(observed, "1", "the first row was committed, but a later read saw the last row before the same transaction");
}

#[test]
fn automatic_timestamp_changes_still_check_foreign_keys() {
    let db = Turns::new(Db::open_on(Box::new(Mem::default())).unwrap().0);
    for sql in [
        "CREATE TABLE review_parent (stamp TIMESTAMP UNIQUE)",
        "CREATE TABLE review_child (n INT, stamp TIMESTAMP ON UPDATE CURRENT_TIMESTAMP, FOREIGN KEY (stamp) REFERENCES review_parent(stamp))",
        "INSERT INTO review_parent (stamp) VALUES ('2000-01-01 00:00:00')",
        "INSERT INTO review_child (n, stamp) VALUES (1, '2000-01-01 00:00:00')",
        "UPDATE review_child SET n = 1 WHERE id = 1",
    ] {
        ordinary(&db, 0, sql).unwrap();
    }
    let sql = "UPDATE review_child SET n = 2 WHERE id = 1";
    let normal = ordinary(&db, 0, sql);
    assert!(matches!(normal, Err(Error::Key(1452, _))), "control: {normal:?}");
    let result = match shaped(sql).and_then(|s| db.small().unwrap().small(0, &s.stmt, Some(&s.fill))) {
        Some(r) => r,
        None => ordinary(&db, 0, sql),
    };
    let live = ordinary(&db, 0, "SELECT * FROM review_child").unwrap();
    let medium = db.into_inner().unwrap().into_medium().unwrap();
    let replay = Turns::new(Db::open_on(medium).unwrap().0);
    let replayed = ordinary(&replay, 0, "SELECT * FROM review_child").unwrap();
    assert_eq!(live, replayed, "the same orphan is replayed from the log");
    assert!(matches!(result, Err(Error::Key(1452, _))), "small update accepted an orphan: {result:?}; replayed rows: {replayed:?}");
}

#[derive(Clone, Default)]
struct Failing(Arc<Mutex<(Mem, bool)>>);

impl Medium for Failing {
    fn read_all(&mut self) -> io::Result<Vec<u8>> {
        self.0.lock().unwrap().0.read_all()
    }
    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut m = self.0.lock().unwrap();
        if m.1 { return Err(io::Error::other("injected append failure")); }
        m.0.append(bytes)
    }
    fn truncate(&mut self, len: u64) -> io::Result<()> {
        self.0.lock().unwrap().0.truncate(len)
    }
}

#[test]
fn a_refused_small_insert_does_not_consume_the_id_sequence() {
    let medium = Failing::default();
    let db = Turns::new(Db::open_on(Box::new(medium.clone())).unwrap().0);
    ordinary(&db, 0, "CREATE TABLE review_ids (n INT)").unwrap();
    ordinary(&db, 0, "INSERT INTO review_ids (n) VALUES (1)").unwrap();
    medium.0.lock().unwrap().1 = true;
    // With the ordinary path this reservation is undone on log failure.
    let high = "INSERT INTO review_ids (id, n) VALUES (9223372036854775806, 9)";
    assert!(matches!(ordinary(&db, 0, high), Err(Error::Log(_))));
    medium.0.lock().unwrap().1 = false;
    let control = ordinary(&db, 0, "INSERT INTO review_ids (n) VALUES (2)").unwrap();
    assert!(matches!(control, Output::Done { last_id: Some(2), .. }), "ordinary failure restored the id: {control:?}");
    medium.0.lock().unwrap().1 = true;
    assert!(matches!(small(&db, 0, high), Err(Error::Log(_))));
    medium.0.lock().unwrap().1 = false;
    let replay = Turns::new(Db::open_on(Box::new(medium.0.lock().unwrap().0.clone())).unwrap().0);
    let replayed = ordinary(&replay, 0, "INSERT INTO review_ids (n) VALUES (3)").unwrap();
    assert!(matches!(replayed, Output::Done { last_id: Some(3), .. }), "replay has the original id sequence: {replayed:?}");
    let result = ordinary(&db, 0, "INSERT INTO review_ids (n) VALUES (3)").unwrap();
    assert!(matches!(result, Output::Done { last_id: Some(3), .. }), "failed INSERT changed the next id: {result:?}");
}

#[test]
fn the_small_read_row_budget_includes_undo_rows() {
    let db = Turns::new(Db::in_memory());
    ordinary(&db, 0, "CREATE TABLE review_budget (n INT)").unwrap();
    ordinary(&db, 0, &format!("INSERT INTO review_budget (n) VALUES {}", vec!["(1)"; 1500].join(","))).unwrap();
    let sql = "SELECT n FROM review_budget WHERE id BETWEEN 1 AND 1500";
    let query = shaped(sql).unwrap();
    ordinary(&db, 2, sql).unwrap();
    assert!(db.small().unwrap().small_read(2, &query.stmt, &query.fill).is_none(), "control: ordinary rows exceed the 1000-row budget");
    ordinary(&db, 1, "BEGIN").unwrap();
    ordinary(&db, 1, "DELETE FROM review_budget").unwrap();
    let got = db.small().unwrap().small_read(2, &query.stmt, &query.fill);
    let count = got.map(|g| g.finish(&query.fill).unwrap().rows().len());
    ordinary(&db, 1, "ROLLBACK").unwrap();
    assert_eq!(count, None, "undo rows exceeded the small-read budget while holding the transaction latch");
}
