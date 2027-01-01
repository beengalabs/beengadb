//! A size limit for each database and a time limit for each statement.

use beenga_engine::log::Mem;
use beenga_engine::*;
use std::time::Duration;

fn db() -> Db {
    Db::open_on(Box::new(Mem::default())).unwrap().0
}

fn ok(d: &mut Db, s: &str) -> Output {
    d.execute(s).unwrap_or_else(|e| panic!("{s}: {e}"))
}

fn count(d: &mut Db, s: &str) -> String {
    match ok(d, s) {
        Output::Rows { rows, .. } => rows[0][0].to_string(),
        o => panic!("{o:?}"),
    }
}

/// A short statement under a time limit. On a busy machine it can be stopped
/// too, rightly, so it gets more tries; a limit that isn't each statement's
/// own would stop every one of them.
fn soon(d: &mut Db, s: &str) -> Output {
    for _ in 0..50 {
        match d.execute(s) {
            Err(Error::TimedOut) => {}
            r => return r.unwrap_or_else(|e| panic!("{s}: {e}")),
        }
    }
    panic!("{s}: stopped 50 times");
}

fn soon_count(d: &mut Db, s: &str) -> String {
    match soon(d, s) {
        Output::Rows { rows, .. } => rows[0][0].to_string(),
        o => panic!("{o:?}"),
    }
}

/// A long statement is stopped every time, and at least once in 10 tries
/// within `bound`: the others may have waited for a busy machine.
fn stopped(d: &mut Db, s: &str, bound: Duration) {
    let mut took = Vec::new();
    for _ in 0..10 {
        let t0 = std::time::Instant::now();
        let r = d.execute(s);
        took.push(t0.elapsed());
        assert!(matches!(r, Err(Error::TimedOut)), "{s}: {r:?} after {took:?}");
        if took[took.len() - 1] < bound {
            return;
        }
    }
    panic!("{s}: stopped, but only after {took:?}");
}

/// The byte count kept as rows change equals counting them all again.
fn counted_right(d: &mut Db) {
    assert_eq!(d.data_bytes().unwrap(), d.count_bytes(), "the count kept drifted from the rows");
}

#[test]
fn writes_past_the_size_limit_are_refused_and_change_nothing() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE t (s TEXT)");
    d.set_size_limit(Some(20_000));
    let mut n = 0;
    let err = loop {
        match d.execute("INSERT INTO t (s) VALUES (REPEAT('x', 900))") {
            Ok(_) => n += 1,
            Err(e) => break e,
        }
        assert!(n < 100, "never refused");
    };
    assert!(matches!(err, Error::Full(_)), "{err}");
    assert!(err.to_string().starts_with("The table is full"), "{err}");
    assert!(d.data_bytes().unwrap() <= 20_000);
    assert_eq!(count(&mut d, "SELECT COUNT(*) FROM t"), n.to_string());
    // A statement of many rows is refused whole.
    let before = d.data_bytes();
    assert!(d.execute("INSERT INTO t (s) VALUES ('a'), ('b'), (REPEAT('y', 5000))").is_err());
    assert_eq!(d.data_bytes(), before);
    assert_eq!(count(&mut d, "SELECT COUNT(*) FROM t"), n.to_string());
    // An UPDATE that grows rows is refused; one that shrinks them goes on.
    assert!(d.execute("UPDATE t SET s = REPEAT('z', 5000) WHERE id = 1").is_err());
    ok(&mut d, "UPDATE t SET s = 'small' WHERE id = 1");
    // Deletes go on, and make room again.
    ok(&mut d, "DELETE FROM t WHERE id <= 3");
    ok(&mut d, "INSERT INTO t (s) VALUES (REPEAT('x', 900))");
    // Inside a transaction too; a rollback gives the bytes back.
    let before = d.data_bytes();
    ok(&mut d, "BEGIN");
    ok(&mut d, "INSERT INTO t (s) VALUES ('t')");
    assert!(d.execute("INSERT INTO t (s) VALUES (REPEAT('w', 9000))").is_err());
    ok(&mut d, "ROLLBACK");
    assert_eq!(d.data_bytes(), before);
    counted_right(&mut d);
    // No limit: nothing is refused.
    d.set_size_limit(None);
    ok(&mut d, "INSERT INTO t (s) VALUES (REPEAT('x', 50000))");
    // Already past a limit, as after a restart with a lower one: what grows
    // is refused, what shrinks goes on, though it leaves the data past the
    // limit still (found by a deliberate break).
    d.set_size_limit(Some(10_000));
    assert!(d.data_bytes().unwrap() > 40_000);
    assert!(matches!(d.execute("INSERT INTO t (s) VALUES ('a')"), Err(Error::Full(_))));
    ok(&mut d, "UPDATE t SET s = 'small' WHERE id = 4");
    ok(&mut d, "DELETE FROM t WHERE id = 5");
    assert!(d.data_bytes().unwrap() > 10_000);
    counted_right(&mut d);
}

#[test]
fn the_byte_count_follows_every_kind_of_change() {
    let mut d = db();
    d.set_size_limit(Some(u64::MAX));
    assert_eq!(d.data_bytes(), Some(0));
    for s in [
        "CREATE TABLE c (name TEXT)",
        "CREATE TABLE o IN c (total DECIMAL(10,2), placed DATE)",
        "INSERT INTO c (name) VALUES ('ann'), ('bob'), (NULL)",
        "INSERT INTO o (c_id, total, placed) VALUES (1, 5, '2026-01-01'), (1, 6, NULL), (2, 7, '2026-02-02')",
        "UPDATE c SET name = 'a much longer name than before' WHERE id = 1",
        "UPDATE o SET c_id = 2 WHERE id = 1",
        "DELETE FROM c WHERE id = 1",
        "BEGIN",
        "INSERT INTO c (name) VALUES ('rolled back')",
        "DELETE FROM o",
        "ROLLBACK",
    ] {
        ok(&mut d, s);
        counted_right(&mut d);
    }
    ok(&mut d, "DROP TABLE o");
    counted_right(&mut d);
    ok(&mut d, "BEGIN");
    ok(&mut d, "DROP TABLE c");
    assert_eq!(d.data_bytes(), Some(0));
    ok(&mut d, "ROLLBACK");
    counted_right(&mut d);
    assert!(d.data_bytes().unwrap() > 0);
}

#[test]
fn a_statement_past_the_time_limit_is_stopped_and_changes_nothing() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE t (n INT)");
    let mut values = String::new();
    for i in 0..2000 {
        values += &format!("{}({i})", if i == 0 { "" } else { "," });
    }
    for _ in 0..10 {
        ok(&mut d, &format!("INSERT INTO t (n) VALUES {values}"));
    }
    d.set_time_limit(Some(Duration::from_millis(50)));
    // A join of 20,000 rows with itself: 400 million pairs.
    stopped(&mut d, "SELECT COUNT(*) FROM t a JOIN t b ON a.n + b.n = -1", Duration::from_secs(2));
    // Short statements still run.
    assert_eq!(soon_count(&mut d, "SELECT COUNT(*) FROM t"), "20000");
    // A change that runs too long is undone whole.
    let err = d.execute("UPDATE t SET n = n + 1 WHERE n IN (SELECT b.n FROM t b WHERE b.n = t.n + 100000)").unwrap_err();
    assert!(matches!(err, Error::TimedOut), "{err}");
    assert_eq!(soon_count(&mut d, "SELECT SUM(n) FROM t"), (10 * (0..2000).sum::<i64>()).to_string());
    // The limit is for each statement, not for the connection.
    for _ in 0..5 {
        soon_count(&mut d, "SELECT COUNT(*) FROM t WHERE n > 5");
    }
    d.set_time_limit(None);
    assert_eq!(count(&mut d, "SELECT COUNT(*) FROM t a JOIN t b ON a.id = b.id"), "20000");
}

/// The time goes in changing rows, not in finding them: one row found by
/// its id, with 100,000 rows it owns to delete or move. An UPDATE was found
/// of every row running past the limit, before rows changed counted.
#[test]
fn a_change_of_many_rows_found_at_once_is_stopped_too() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE team (name TEXT)");
    ok(&mut d, "CREATE TABLE member IN team (n INT)");
    ok(&mut d, "INSERT INTO team (name) VALUES ('a'), ('b')");
    let values: Vec<String> = (0..2000).map(|i| format!("(1, {i})")).collect();
    for _ in 0..50 {
        ok(&mut d, &format!("INSERT INTO member (team_id, n) VALUES {}", values.join(",")));
    }
    d.set_time_limit(Some(Duration::from_millis(5)));
    for sql in ["DELETE FROM team WHERE id = 1", "UPDATE team SET name = 'c' WHERE id = 1 OR id = 2", "UPDATE member SET team_id = 2 WHERE team_id = 1"] {
        if sql.contains("name") {
            // Two rows: well inside the limit.
            soon(&mut d, sql);
            continue;
        }
        stopped(&mut d, sql, Duration::from_millis(500));
        d.set_time_limit(None);
        assert_eq!(count(&mut d, "SELECT COUNT(*) FROM member WHERE team_id = 1"), "100000", "{sql} undone whole");
        assert_eq!(count(&mut d, "SELECT COUNT(*) FROM team"), "2");
        d.set_time_limit(Some(Duration::from_millis(5)));
    }
}

/// Adding to every row is one rule, made in a moment, but the first after a
/// start looks at each row for the smallest and largest value. That is
/// stopped too, and forgets the half it saw.
#[test]
fn the_first_look_at_every_row_before_a_bulk_change_is_stopped_too() {
    // From the page file, as a server starts: replaying the log looks at every row anyway.
    let dir = std::env::temp_dir().join(format!("beenga-first-look-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let open = || {
        let log = dir.join("data");
        Db::open_paged(beenga_engine::db::Paging::new(dir.join("data.pages")), move |_| Ok(Box::new(beenga_engine::log::Disk::open(&log, Flush::Never)?) as Box<dyn Medium + Send>)).unwrap().0
    };
    let mut d = open();
    ok(&mut d, "CREATE TABLE t (n TINYINT)");
    let values = vec!["(1)"; 2000].join(",");
    for _ in 0..100 {
        ok(&mut d, &format!("INSERT INTO t (n) VALUES {values}"));
    }
    // The last row leaves no room for 100 more.
    ok(&mut d, "INSERT INTO t (n) VALUES (100)");
    ok(&mut d, "CHECKPOINT");
    drop(d);
    let mut d = open();
    d.set_time_limit(Some(Duration::from_millis(1)));
    // One that fits: one that doesn't goes row by row, and is stopped there.
    stopped(&mut d, "UPDATE t SET n = n + 1", Duration::from_millis(500));
    d.set_time_limit(None);
    assert!(d.execute("UPDATE t SET n = n + 100").is_err(), "a look cut short was taken for a whole one");
    // The first after one refused goes row by row, the next is a rule again.
    ok(&mut d, "UPDATE t SET n = n + 1");
    ok(&mut d, "UPDATE t SET n = n + 1");
    assert_eq!(count(&mut d, "SELECT SUM(n) FROM t"), (200_000 * 3 + 102).to_string());
    assert_eq!(d.bulk_rules(), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}
