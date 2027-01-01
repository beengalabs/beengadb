//! A long SELECT runs beside the writes, on what was put aside for it.
use beenga_engine::db::{Brief, Error, Output, Paging, Report};
use beenga_engine::sql::shaped;
use beenga_engine::{log::Disk, Db, Flush};
use std::time::Duration;

fn run(d: &mut Db, c: u64, sql: &str) -> Result<Output, Error> {
    let s = shaped(sql);
    match s {
        Some(s) => d.run_kept(c, s.stmt, false, Some(&s.fill)),
        None => d.run_as(c, beenga_engine::sql::parse(sql).unwrap().remove(0), false),
    }
}

#[track_caller]
fn ok(d: &mut Db, c: u64, sql: &str) -> Output {
    run(d, c, sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn show(o: Output) -> String {
    format!("{:?}", o.rows())
}

fn report(d: &mut Db, c: u64, sql: &str) -> Option<Report> {
    match shaped(sql) {
        Some(s) => d.report(c, &s.stmt, Some(&s.fill)),
        None => d.report(c, &beenga_engine::sql::parse(sql).unwrap()[0], None),
    }
}

struct Dir(std::path::PathBuf);
impl Dir {
    fn new(n: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("beenga-reports-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(dir: &Dir, every: u64) -> Db {
    let log = dir.0.join("db.log");
    Db::open_paged(Paging { every, ..Paging::new(dir.0.join("db.pages")) }, |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0
}

fn fill(d: &mut Db, rows: usize) {
    ok(d, 0, "CREATE TABLE sale (amount INT, note VARCHAR(20))");
    let l: Vec<String> = (0..rows).map(|i| format!("({i}, 'note {i}')")).collect();
    for l in l.chunks(5000) {
        ok(d, 0, &format!("INSERT INTO sale (amount, note) VALUES {}", l.join(",")));
    }
}

const SUM: &str = "SELECT COUNT(*), SUM(amount) FROM sale WHERE note LIKE 'note%'";

#[test]
fn a_checkpoint_and_a_report_take_turns() {
    let dir = Dir::new("turns");
    let mut d = open(&dir, 0);
    fill(&mut d, 500);
    ok(&mut d, 0, "CHECKPOINT");
    let was = show(ok(&mut d, 0, SUM));
    let r = report(&mut d, 1, SUM).unwrap();
    ok(&mut d, 2, "UPDATE sale SET amount = 0, note = 'x' WHERE id < 400");
    ok(&mut d, 2, "DELETE FROM sale WHERE id > 450");
    // Its blocks could be written over: a checkpoint waits, and no new report begins before it.
    assert!(run(&mut d, 0, "CHECKPOINT").is_err());
    assert!(!d.report_later() && report(&mut d, 3, SUM).is_some());
    assert!(matches!(d.begin_checkpoint_for(9), Err(Error::Blocked(on)) if on.is_empty()));
    assert!(d.report_later() && report(&mut d, 3, SUM).is_none());
    // Another that stops waiting is not the one that waits.
    d.stop_waiting(8);
    assert!(report(&mut d, 3, SUM).is_none());
    d.stop_waiting(9);
    assert!(report(&mut d, 3, SUM).is_some());
    assert_eq!(show(r.finish().unwrap().unwrap()), was);
    assert!(!d.reporting());
    // Its turn.
    let now = show(ok(&mut d, 0, SUM));
    let mut job = d.begin_checkpoint_for(9).unwrap();
    d.stop_waiting(9);
    assert!(d.report_later() && report(&mut d, 3, SUM).is_none(), "one is being written");
    job.write();
    d.finish_checkpoint(&mut job).unwrap();
    let r = report(&mut d, 3, SUM).unwrap();
    assert_eq!(show(r.finish().unwrap().unwrap()), now);
    d.check_indexes().unwrap();
    d.check_kept().unwrap();
    drop(d);
    assert_eq!(show(ok(&mut open(&dir, 0), 0, SUM)), now);
}

/// With reports one over another, what is put aside doesn't grow for ever:
/// no new one starts once an automatic checkpoint is due, and it is written.
#[test]
fn reports_one_over_another_leave_room_for_a_checkpoint() {
    let dir = Dir::new("room");
    let mut d = open(&dir, 100);
    fill(&mut d, 50);
    ok(&mut d, 0, "CHECKPOINT");
    let mut held = report(&mut d, 1, SUM);
    let mut refused = 0;
    for i in 0..400 {
        ok(&mut d, 2, &format!("UPDATE sale SET amount = {i} WHERE id = {}", 1 + i % 50));
        match report(&mut d, 1, SUM) {
            Some(r) => held = Some(r),
            None => {
                assert!(d.report_later());
                refused += 1;
                held = None;
                while d.fold(10) {}
            }
        }
    }
    assert!(refused >= 2, "{refused}");
    drop(held);
    ok(&mut d, 2, "UPDATE sale SET amount = 1 WHERE id = 1");
    assert!(d.changed() < 100, "{}", d.changed());
    // None was tried while a report ran, to be refused.
    assert!(d.page_note().is_none(), "{:?}", d.page_note());
}

/// An automatic checkpoint that comes due while a report runs isn't tried and
/// refused: it is written with the first change after the report.
#[test]
fn an_automatic_checkpoint_waits_for_the_report() {
    let dir = Dir::new("due");
    let mut d = open(&dir, 100);
    fill(&mut d, 20);
    ok(&mut d, 0, "CHECKPOINT");
    let r = report(&mut d, 1, SUM).unwrap();
    for i in 0..150 {
        ok(&mut d, 2, &format!("INSERT INTO sale (amount, note) VALUES ({i}, 'later')"));
    }
    assert!(d.changed() >= 150, "{}", d.changed());
    assert!(d.page_note().is_none(), "{:?}", d.page_note());
    drop(r);
    ok(&mut d, 2, "UPDATE sale SET amount = 1 WHERE id = 1");
    assert!(d.changed() < 10 && d.page_note().is_none(), "{}", d.changed());
}

/// Only reports that overlap count together.
#[test]
fn reports_one_after_another_are_not_held_back() {
    let dir = Dir::new("after");
    let mut d = open(&dir, 100);
    fill(&mut d, 50);
    ok(&mut d, 0, "CHECKPOINT");
    for i in 0..40 {
        ok(&mut d, 2, &format!("UPDATE sale SET amount = {i} WHERE id <= 5"));
        report(&mut d, 1, SUM).unwrap().finish().unwrap().unwrap();
        while d.fold(100) {}
    }
    assert!(d.changed() < 50, "{}", d.changed());
    let first = report(&mut d, 1, SUM).unwrap();
    assert!(report(&mut d, 1, SUM).is_some());
    drop(first);
}

#[test]
fn headers_and_errors_are_the_same() {
    let mut d = Db::in_memory();
    fill(&mut d, 20);
    for sql in ["SELECT Amount, NOTE AS Said, COUNT(*) FROM sale WHERE amount < 9 GROUP BY amount, note ORDER BY 1", "SELECT 10 / amount AS X, Amount + 1 FROM sale WHERE note <> 'a'", "SELECT nothing FROM sale", "SELECT amount FROM nowhere"] {
        let r = report(&mut d, 1, sql).unwrap().finish().unwrap();
        assert_eq!(format!("{r:?}"), format!("{:?}", run(&mut d, 1, sql)), "{sql}");
    }
}

/// Every map is back as it would be had no report run.
#[test]
fn nothing_is_left_apart() {
    let (one, two) = (Dir::new("apart"), Dir::new("whole"));
    let (mut d, mut e) = (open(&one, 0), open(&two, 0));
    for x in [&mut d, &mut e] {
        ok(x, 0, "CREATE TABLE shop (n INT)");
        ok(x, 0, "CREATE TABLE sale IN shop (amount INT, note VARCHAR(20))");
        ok(x, 0, "CREATE INDEX amount ON sale (amount)");
        ok(x, 0, "INSERT INTO shop (n) VALUES (1), (2)");
        for i in 0..60 {
            ok(x, 0, &format!("INSERT INTO sale (shop_id, amount, note) VALUES ({}, {i}, 'note')", 1 + i % 2));
        }
        ok(x, 0, "CHECKPOINT");
    }
    let mut held = Vec::new();
    for s in ["UPDATE sale SET amount = 100 WHERE id = 5", "DELETE FROM sale WHERE id = 6", "UPDATE sale SET shop_id = 2 WHERE id = 7", "INSERT INTO sale (shop_id, amount, note) VALUES (1, 7, 'new')", "UPDATE sale SET amount = 101 WHERE id = 5"] {
        held.push(report(&mut d, 1, SUM).unwrap());
        ok(&mut d, 0, s);
        ok(&mut e, 0, s);
    }
    drop(held);
    assert!(d.changed() < e.changed());
    while d.fold(2) {}
    // An entry made and taken out again between two reports leaves no mark: there may be a few less.
    assert!((e.changed() - 2..=e.changed()).contains(&d.changed()), "{} {}", d.changed(), e.changed());
}

#[test]
fn no_more_than_so_many_at_once() {
    let mut d = Db::in_memory();
    fill(&mut d, 10);
    let l: Vec<Report> = (0..20).map_while(|_| report(&mut d, 1, SUM)).collect();
    assert!(l.len() == 8 && d.report_later(), "{}", l.len());
    drop(l);
    assert!(!d.report_later());
}

/// What was put apart is one again once no report reads it: `changed` counts
/// all that differs from the pages, and nothing stays in between.
#[test]
fn it_is_put_together_again_a_little_at_a_time() {
    let dir = Dir::new("fold");
    let mut d = open(&dir, 0);
    fill(&mut d, 300);
    ok(&mut d, 0, "CHECKPOINT");
    ok(&mut d, 0, "UPDATE sale SET amount = 5 WHERE id <= 100");
    let before = d.changed();
    let r = report(&mut d, 1, SUM).unwrap();
    assert!(d.changed() == 0 && before >= 100);
    ok(&mut d, 0, "UPDATE sale SET amount = 6 WHERE id BETWEEN 50 AND 200");
    assert!(!d.fold(1000), "a report still reads it");
    drop(r);
    let mut n = 0;
    while d.fold(7) {
        n += 1;
        assert_eq!(show(ok(&mut d, 0, "SELECT COUNT(*), SUM(amount + 0) FROM sale WHERE amount IN (5, 6) AND id <= 200")), "[[Int(200), Dec { v: 1151, s: 0 }]]", "{n}");
    }
    assert!(n >= 10 && d.changed() >= 200, "{n} {}", d.changed());
}

#[test]
fn a_query_that_takes_long_says_so_and_is_stopped_at_its_limit() {
    let mut d = Db::in_memory();
    fill(&mut d, 60_000);
    let s = shaped(SUM).unwrap();
    let brief = |d: &Db, slice| d.read_brief(1, &s.stmt, Some(&s.fill), slice);
    assert!(matches!(brief(&d, Duration::from_secs(60)), Brief::Done(Ok(_))));
    assert!(matches!(brief(&d, Duration::from_micros(100)), Brief::Long));
    // Known now: not begun only to be given up.
    assert!(matches!(brief(&d, Duration::from_secs(60)), Brief::Long));
    // Its own limit is counted from when it was put aside.
    d.set_time_limit(Some(Duration::from_millis(2)));
    let r = d.report(1, &s.stmt, Some(&s.fill)).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    assert!(matches!(r.finish(), Some(Err(Error::TimedOut))));
    // A limit shorter than the slice is the one that stops it.
    assert!(matches!(brief(&d, Duration::from_millis(3)), Brief::Done(Err(Error::TimedOut))));
    d.set_time_limit(None);
    // Quick again once there is little to read.
    ok(&mut d, 0, "DELETE FROM sale WHERE id > 5");
    // Put together again, as the server does after each: the marks of the rows deleted go.
    while d.fold(2000) {}
    // On a busy machine one may take long all the same: one of many won't.
    assert!((0..200).any(|_| {
        assert!(d.report(1, &s.stmt, Some(&s.fill)).unwrap().finish().unwrap().is_ok());
        matches!(brief(&d, Duration::from_secs(60)), Brief::Done(Ok(_)))
    }));
}

/// Bulk rules made before a report are in what it reads, and those after aren't.
#[test]
fn a_report_has_the_rules_of_its_time() {
    let mut d = Db::in_memory();
    fill(&mut d, 2000);
    ok(&mut d, 0, "UPDATE sale SET amount = amount + 1");
    ok(&mut d, 0, "UPDATE sale SET amount = 9 WHERE id = 3");
    let was = show(ok(&mut d, 0, SUM));
    let r = report(&mut d, 1, SUM).unwrap();
    ok(&mut d, 0, "UPDATE sale SET amount = amount * 0");
    ok(&mut d, 0, "UPDATE sale SET amount = amount + 2");
    let now = show(ok(&mut d, 0, SUM));
    assert_eq!(show(r.finish().unwrap().unwrap()), was);
    while d.fold(100) {}
    assert_eq!(show(ok(&mut d, 0, SUM)), now);
    d.check_indexes().unwrap();
    d.check_kept().unwrap();
}
