//! Plain reads share the database. `Db::read_as` runs a
//! SELECT through `&Db`, so many run at once; it gives None whenever the
//! read needs what another open transaction holds, and `run_as` then waits.

use beenga_engine::sql::parse;
use beenga_engine::{Db, Error, Output};
use std::time::Duration;

fn st(sql: &str) -> beenga_engine::sql::Stmt {
    let mut s = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(s.len(), 1, "{sql}");
    s.remove(0)
}

fn ok(d: &mut Db, c: u64, sql: &str) -> Output {
    d.run_as(c, st(sql), false).unwrap_or_else(|e| panic!("connection {c}: {sql}: {e}"))
}

fn lines(o: Output) -> Vec<String> {
    match o {
        Output::Rows { rows, .. } => rows.iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect(),
        o => panic!("{o:?}"),
    }
}

/// A shared read: its rows, or None if it must wait.
fn read(d: &Db, c: u64, sql: &str) -> Option<Vec<String>> {
    d.read_as(c, &st(sql)).map(|r| lines(r.unwrap_or_else(|e| panic!("connection {c}: {sql}: {e}"))))
}

fn shop() -> Db {
    let mut d = Db::in_memory();
    for s in [
        "CREATE TABLE customer (name TEXT, email TEXT, UNIQUE INDEX by_email (email))",
        "CREATE TABLE orders IN customer (total INT)",
        "CREATE TABLE product (name TEXT)",
        "CREATE TABLE line IN orders ALSO product (qty INT NOT NULL DEFAULT 1)",
        "INSERT INTO customer (name, email) VALUES ('ann', 'a@x'), ('bob', 'b@x'), ('cy', 'c@x')",
        "INSERT INTO orders (customer_id, total) VALUES (1, 10), (2, 20), (3, 30)",
        "INSERT INTO product (name) VALUES ('pen'), ('ink'), ('pad')",
        "INSERT INTO line (orders_id, product_id, qty) VALUES (1, 1, 1), (2, 2, 2)",
    ] {
        ok(&mut d, 0, s);
    }
    d
}

/// Every kind of read the engine plans, so the shared path is held to the
/// same answers as the statement run alone.
const READS: [&str; 14] = [
    "SELECT name FROM customer WHERE id = 2",
    "SELECT name FROM customer WHERE id = 99",
    "SELECT id, name, email FROM customer ORDER BY id",
    "SELECT name FROM customer WHERE email = 'b@x'",
    "SELECT total FROM orders WHERE customer_id = 2",
    "SELECT SUM(total) FROM orders WHERE customer_id = 2",
    "SELECT COUNT(*) FROM orders",
    "SELECT customer_id, SUM(total) FROM orders GROUP BY customer_id ORDER BY 1",
    "SELECT c.name, o.total FROM customer c JOIN orders o ON o.customer_id = c.id ORDER BY o.total DESC LIMIT 2",
    "SELECT MAX(total), MIN(total) FROM orders",
    "SELECT name FROM product WHERE id IN (SELECT product_id FROM line) ORDER BY 1",
    "SELECT qty FROM line WHERE id = 2",
    "SELECT 1 + 1",
    "SELECT COUNT(*) FROM customer c LEFT JOIN orders o ON o.customer_id = c.id",
];

#[test]
fn the_database_can_be_shared_between_threads() {
    fn shared<T: Send + Sync>() {}
    shared::<Db>();
}

#[test]
fn a_shared_read_gives_what_the_statement_alone_gives() {
    let mut d = shop();
    for q in READS {
        let alone = lines(ok(&mut d, 5, q));
        assert_eq!(read(&d, 5, q), Some(alone.clone()), "{q}");
        // The same inside the reader's own transaction, and beside another's
        // that touched nothing the read needs.
        ok(&mut d, 5, "BEGIN");
        assert_eq!(read(&d, 5, q), Some(alone), "{q}, in a transaction");
        ok(&mut d, 5, "ROLLBACK");
    }
    // A refusal comes back as the statement's own error, not as "wait".
    for q in ["SELECT nothing FROM customer", "SELECT * FROM no_such_table"] {
        let alone = d.run_as(5, st(q), false).unwrap_err().to_string();
        match d.read_as(5, &st(q)) {
            Some(Err(e)) => assert_eq!(e.to_string(), alone, "{q}"),
            o => panic!("{q}: {o:?}"),
        }
    }
}

#[test]
fn only_a_plain_select_is_a_shared_read_and_it_changes_nothing() {
    let mut d = shop();
    let before: Vec<Vec<String>> = READS.iter().map(|q| lines(ok(&mut d, 0, q))).collect();
    for q in [
        "UPDATE customer SET name = 'x' WHERE id = 1",
        "INSERT INTO product (name) VALUES ('cap')",
        "DELETE FROM line WHERE id = 1",
        "BEGIN",
        "COMMIT",
        "ROLLBACK",
        "CREATE TABLE z (n INT)",
        "DROP TABLE line",
        "EXPLAIN SELECT * FROM customer",
        "EXPLAIN ANALYZE SELECT * FROM customer",
        "SHOW TABLES",
        "DESCRIBE customer",
        "CHECKPOINT",
        "TRUNCATE TABLE line",
        "ALTER TABLE product ADD COLUMN price INT",
    ] {
        assert!(d.read_as(1, &st(q)).is_none(), "{q} ran as a shared read");
    }
    assert_eq!(d.open_transactions(), 0);
    let after: Vec<Vec<String>> = READS.iter().map(|q| lines(ok(&mut d, 0, q))).collect();
    assert_eq!(before, after);
}

/// Starts from the state the claim is about: another connection has changes
/// that aren't committed. A shared read then gives exactly what `run_as`
/// gives: the committed rows where it needn't wait, None where it must.
#[test]
fn a_shared_read_never_shows_or_misses_what_isnt_committed() {
    let mut d = shop();
    // What a read is found to meet: with this off it waits for it.
    d.set_past(false);
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "UPDATE customer SET name = 'ann2', email = 'a2@x' WHERE id = 1");
    ok(&mut d, 1, "INSERT INTO orders (customer_id, total) VALUES (2, 5)");
    ok(&mut d, 1, "DELETE FROM line WHERE id = 2");
    for q in READS {
        let shared = d.read_as(2, &st(q));
        let alone = d.run_as(2, st(q), false);
        d.stop_waiting(2);
        match (shared, alone) {
            (None, Err(Error::Blocked(on))) => assert_eq!(on, vec![1], "{q}"),
            (Some(Ok(a)), Ok(b)) => assert_eq!(lines(a), lines(b), "{q}"),
            (a, b) => panic!("{q}: shared {a:?}, alone {b:?}"),
        }
    }
    // Each of these meets one thing connection 1 holds, and must wait: the
    // changed row, the table it is in, the unique value given and the one
    // taken away, the rows under an owner with a row added, a deleted row.
    for q in [
        "SELECT name FROM customer WHERE id = 1",
        "SELECT name FROM customer",
        "SELECT name FROM customer WHERE email = 'a@x'",
        "SELECT name FROM customer WHERE email = 'a2@x'",
        "SELECT total FROM orders WHERE customer_id = 2",
        "SELECT qty FROM line WHERE id = 2",
        "SELECT MAX(total) FROM orders",
    ] {
        assert_eq!(read(&d, 2, q), None, "{q} didn't wait");
    }
    // These don't wait, and show nothing of connection 1's: a row it didn't
    // touch, and kept totals with its changes taken away.
    assert_eq!(read(&d, 2, "SELECT name FROM customer WHERE id = 2"), Some(vec!["bob".to_string()]));
    assert_eq!(read(&d, 2, "SELECT SUM(total) FROM orders WHERE customer_id = 2"), Some(vec!["20".to_string()]));
    assert_eq!(read(&d, 2, "SELECT COUNT(*) FROM orders"), Some(vec!["3".to_string()]));
    // Connection 1 reads its own changes, shared or not.
    assert_eq!(read(&d, 1, "SELECT name FROM customer WHERE id = 1"), Some(vec!["ann2".to_string()]));
    assert_eq!(read(&d, 1, "SELECT SUM(total) FROM orders WHERE customer_id = 2"), Some(vec!["25".to_string()]));
    assert_eq!(read(&d, 1, "SELECT COUNT(*) FROM line"), Some(vec!["1".to_string()]));
    // A connection whose statement is waiting leaves its next try to run_as,
    // which knows who it waits for.
    assert!(matches!(d.run_as(2, st("SELECT name FROM customer WHERE id = 1"), false), Err(Error::Blocked(_))));
    assert_eq!(read(&d, 2, "SELECT name FROM customer WHERE id = 2"), None);
    d.stop_waiting(2);
    assert_eq!(read(&d, 2, "SELECT name FROM customer WHERE id = 2"), Some(vec!["bob".to_string()]));
    // Rolled back: nothing waits, and nothing of it is left.
    ok(&mut d, 1, "ROLLBACK");
    assert_eq!(read(&d, 2, "SELECT name FROM customer WHERE id = 1"), Some(vec!["ann".to_string()]));
    assert_eq!(read(&d, 2, "SELECT qty FROM line WHERE id = 2"), Some(vec!["2".to_string()]));
    // Committed: everyone reads it.
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "UPDATE customer SET name = 'ann3' WHERE id = 1");
    assert_eq!(read(&d, 2, "SELECT name FROM customer WHERE id = 1"), None);
    ok(&mut d, 1, "COMMIT");
    assert_eq!(read(&d, 2, "SELECT name FROM customer WHERE id = 1"), Some(vec!["ann3".to_string()]));
}

#[test]
fn a_change_to_a_definition_not_committed_holds_every_shared_read() {
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "CREATE TABLE z (n INT)");
    for q in READS {
        assert!(d.read_as(2, &st(q)).is_none(), "{q} ran beside an uncommitted CREATE TABLE");
    }
    assert_eq!(read(&d, 1, "SELECT name FROM customer WHERE id = 2"), Some(vec!["bob".to_string()]));
    ok(&mut d, 1, "ROLLBACK");
    assert_eq!(read(&d, 2, "SELECT name FROM customer WHERE id = 2"), Some(vec!["bob".to_string()]));
}

/// Short statements under a time limit get more tries when stopped: on a
/// busy machine that is right. A deadline that outlived its statement would
/// stop every try.
fn soon<T>(what: &str, mut run: impl FnMut() -> Result<T, Error>) -> T {
    for _ in 0..50 {
        match run() {
            Err(Error::TimedOut) => {}
            r => return r.unwrap_or_else(|e| panic!("{what}: {e}")),
        }
    }
    panic!("{what}: stopped 50 times");
}

#[test]
fn a_shared_read_that_runs_too_long_is_stopped() {
    let mut d = Db::in_memory();
    ok(&mut d, 0, "CREATE TABLE t (n INT)");
    let values: Vec<String> = (0..2000).map(|i| format!("({i})")).collect();
    for _ in 0..10 {
        ok(&mut d, 0, &format!("INSERT INTO t (n) VALUES {}", values.join(",")));
    }
    d.set_time_limit(Some(Duration::from_millis(50)));
    // Stopped every time, and at least once in 10 tries within 2 seconds:
    // the others may have waited for a busy machine.
    let mut took = Vec::new();
    while took.last().is_none_or(|t| *t >= Duration::from_secs(2)) {
        assert!(took.len() < 10, "stopped, but only after {took:?}");
        let t0 = std::time::Instant::now();
        match d.read_as(1, &st("SELECT COUNT(*) FROM t a JOIN t b ON a.n + b.n = -1")) {
            Some(Err(Error::TimedOut)) => took.push(t0.elapsed()),
            o => panic!("{o:?}"),
        }
    }
    let short = |d: &Db| lines(soon("a short shared read", || d.read_as(1, &st("SELECT COUNT(*) FROM t")).expect("not a shared read")));
    // The limit is for each statement: short reads go on, and with the limit
    // gone nothing of the old deadline is left on this thread.
    for _ in 0..5 {
        assert_eq!(short(&d), vec!["20000".to_string()]);
    }
    // A statement's deadline ends with it. What runs on this thread later
    // outside any statement (a count for a check, here) isn't stopped by it
    // (a deliberate break that left the deadline behind wasn't caught).
    for shared in [true, false] {
        if shared {
            assert_eq!(short(&d), vec!["20000".to_string()]);
        } else {
            assert_eq!(lines(soon("a short statement", || d.run_as(1, st("SELECT COUNT(*) FROM t"), false))), vec!["20000".to_string()]);
        }
        std::thread::sleep(Duration::from_millis(80));
        let (rows, _) = d.select_counting("SELECT COUNT(*) FROM t a JOIN t b ON a.id = b.id").unwrap_or_else(|e| panic!("after a {} statement: {e}", if shared { "shared" } else { "plain" }));
        assert_eq!(rows[0][0].to_string(), "20000");
    }
    d.set_time_limit(None);
    assert_eq!(read(&d, 1, "SELECT COUNT(*) FROM t a JOIN t b ON a.id = b.id"), Some(vec!["20000".to_string()]));
}

/// Readers on different threads at the same moment, each with changes of
/// its own not committed: each must see its own changes and no one else's.
/// Fails if what belongs to the running statement (whose it is, what it
/// read) were shared between threads.
#[test]
fn readers_at_once_each_see_their_own_changes_only() {
    let mut d = shop();
    for (c, customer, add) in [(1u64, 1, 7), (2, 2, 5)] {
        ok(&mut d, c, "BEGIN");
        ok(&mut d, c, &format!("INSERT INTO orders (customer_id, total) VALUES ({customer}, {add})"));
    }
    let d = &d;
    // (connection, what it sees for customer 1, for customer 2, for all orders)
    let want = [(1u64, Some("17"), Some("20"), Some("4")), (2, Some("10"), Some("25"), Some("4")), (3, Some("10"), Some("20"), Some("3"))];
    let rounds = 3000;
    std::thread::scope(|s| {
        for (c, one, two, count) in want {
            s.spawn(move || {
                for i in 0..rounds {
                    let got = (
                        read(d, c, "SELECT SUM(total) FROM orders WHERE customer_id = 1"),
                        read(d, c, "SELECT SUM(total) FROM orders WHERE customer_id = 2"),
                        read(d, c, "SELECT COUNT(*) FROM orders"),
                    );
                    let f = |v: Option<&str>| v.map(|x| vec![x.to_string()]);
                    assert_eq!(got, (f(one), f(two), f(count)), "connection {c}, round {i}");
                    // Rows another connection added and hasn't committed aren't there.
                    let other = if c == 1 { 2 } else { 1 };
                    assert_eq!(read(d, c, &format!("SELECT total FROM orders WHERE customer_id = {other}")), Some(vec![if other == 1 { "10" } else { "20" }.to_string()]), "connection {c}, round {i}");
                }
            });
        }
    });
}
