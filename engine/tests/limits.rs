//! Worked-out columns (`AS (...)`), CHECKs on a row, and CHECKs on
//! the total under each owner (`CHECK (SUM(amount) >= 0)`).

use beenga_engine::log::Mem;
use beenga_engine::*;

fn db() -> Db {
    let (db, _) = Db::open_on(Box::new(Mem::default())).unwrap();
    db
}

fn ok(db: &mut Db, s: &str) -> Output {
    db.execute(s).unwrap_or_else(|e| panic!("{s}: {e}"))
}

fn no(db: &mut Db, s: &str) -> String {
    match db.execute(s) {
        Ok(o) => panic!("accepted: {s} -> {o:?}"),
        Err(e) => e.to_string(),
    }
}

fn q(db: &mut Db, s: &str) -> Vec<String> {
    ok(db, s).rows().iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect()
}

fn reopen(db: Db) -> Db {
    let m = db.into_medium().unwrap();
    Db::open_on(m).unwrap().0
}

fn shop() -> Db {
    let mut d = db();
    d.execute_all(
        "CREATE TABLE customer (name TEXT NOT NULL);
         CREATE TABLE orders IN customer (status INT NOT NULL DEFAULT 1);
         CREATE TABLE line IN orders (
           qty INT NOT NULL CHECK (qty >= 0),
           price DECIMAL(10,2),
           amount DECIMAL(14,2) AS (qty * price) STORED,
           big INT GENERATED ALWAYS AS (CASE WHEN amount > 100 THEN 1 ELSE 0 END) VIRTUAL,
           CONSTRAINT priced CHECK (price > 0 OR price IS NULL));
         INSERT INTO customer (name) VALUES ('ann'), ('bob');
         INSERT INTO orders (customer_id) VALUES (1), (1), (2);
         INSERT INTO line (orders_id, qty, price) VALUES (1, 2, 10.50), (1, 3, NULL), (2, 10, 20.00), (3, 1, 0.99);",
    )
    .unwrap();
    d
}

#[test]
fn worked_out_columns() {
    let mut d = shop();
    assert_eq!(q(&mut d, "SELECT id, amount, big FROM line ORDER BY id"), vec!["1|21.00|0", "2|NULL|0", "3|200.00|1", "4|0.99|0"]);
    // A change to a part changes the worked-out column, and what reads it.
    ok(&mut d, "UPDATE line SET qty = 20 WHERE id = 1");
    assert_eq!(q(&mut d, "SELECT amount, big FROM line WHERE id = 1"), vec!["210.00|1"]);
    ok(&mut d, "UPDATE line SET price = 5 WHERE id = 2");
    assert_eq!(q(&mut d, "SELECT amount FROM line WHERE id = 2"), vec!["15.00"]);
    // Its total is kept like any column's.
    let (rows, kept) = d.select_counting("SELECT SUM(amount), SUM(big) FROM line WHERE customer_id = 1").unwrap();
    assert_eq!((rows[0][0].to_string(), rows[0][1].to_string(), kept > 0), ("425.00".into(), "2".into(), true));
    // And it comes back from the log.
    let mut d = reopen(d);
    assert_eq!(q(&mut d, "SELECT id, amount, big FROM line ORDER BY id"), vec!["1|210.00|1", "2|15.00|0", "3|200.00|1", "4|0.99|0"]);
    d.check_kept().unwrap();
    // Still worked out after the restart, not just stored.
    ok(&mut d, "UPDATE line SET qty = 21 WHERE id = 1");
    assert_eq!(q(&mut d, "SELECT amount, big FROM line WHERE id = 1"), vec!["220.50|1"]);
    ok(&mut d, "UPDATE line SET qty = 20 WHERE id = 1");
    assert_eq!(q(&mut d, "DESCRIBE line").iter().filter(|r| r.contains("worked out")).cloned().collect::<Vec<_>>(), vec![
        "amount|DECIMAL(14,2)|YES|NULL|worked out: qty * price",
        "big|INT|YES|NULL|worked out: CASE WHEN amount > 100 THEN 1 ELSE 0 END",
    ]);
    // An index and a unique index on a worked-out column.
    ok(&mut d, "CREATE INDEX a ON line (amount)");
    assert_eq!(q(&mut d, "SELECT id FROM line WHERE amount > 100 ORDER BY id"), vec!["1", "3"]);
    ok(&mut d, "CREATE TABLE pair (a INT, b INT, s INT AS (a + b), UNIQUE INDEX us (s))");
    ok(&mut d, "INSERT INTO pair (a, b) VALUES (1, 2)");
    assert!(no(&mut d, "INSERT INTO pair (a, b) VALUES (2, 1)").contains("unique"));
    // ON DUPLICATE KEY UPDATE finds the clash through the worked-out value.
    ok(&mut d, "INSERT INTO pair (a, b) VALUES (0, 3) ON DUPLICATE KEY UPDATE a = 10");
    assert_eq!(q(&mut d, "SELECT a, b, s FROM pair"), vec!["10|2|12"]);
}

#[test]
fn worked_out_refusals() {
    let mut d = shop();
    for (sql, why) in [
        ("INSERT INTO line (orders_id, qty, amount) VALUES (1, 1, 5)", "amount is worked out from (qty * price): it can't be given"),
        ("UPDATE line SET amount = 5 WHERE id = 1", "amount is worked out: it can't be set"),
        ("CREATE TABLE t1 IN orders (a INT AS (id + 1))", "can't read id"),
        ("CREATE TABLE t2 IN orders (a INT AS (orders_id * 2))", "can't read orders_id"),
        ("CREATE TABLE t3 (a INT AS (b + 1), b INT AS (2))", "can't read b: it is worked out after"),
        ("CREATE TABLE t4 (a INT AS (a + 1))", "can't read a: it is worked out after"),
        ("CREATE TABLE t5 (a DOUBLE AS (RAND()))", "RAND()"),
        ("CREATE TABLE t6 (a TIMESTAMP AS (NOW()))", "NOW()"),
        ("CREATE TABLE t7 (a INT AS ((SELECT 1)))", "subquery"),
        ("CREATE TABLE t8 (b INT, a INT AS (SUM(b)))", ""),
        ("CREATE TABLE t9 (b INT, a INT DEFAULT 1 AS (b))", "worked out: it can't have a DEFAULT"),
        ("CREATE TABLE t10 (b INT, a INT AS (nope))", "no column nope"),
        ("CREATE TABLE t11 (b INT, a INT AS (b +))", ""),
    ] {
        let e = no(&mut d, sql);
        assert!(e.contains(why), "{sql}: {e}");
    }
    assert_eq!(q(&mut d, "SHOW TABLES"), vec!["customer", "line", "orders"]);
    // A worked-out value that doesn't fit is refused, never cut or rounded.
    ok(&mut d, "CREATE TABLE r (p DECIMAL(10,2), third DECIMAL(10,2) AS (p / 3), small TINYINT AS (p * 2))");
    assert!(no(&mut d, "INSERT INTO r (p) VALUES (1.00)").contains("third"));
    ok(&mut d, "INSERT INTO r (p) VALUES (3.00)");
    assert!(no(&mut d, "UPDATE r SET p = 300").contains("small"));
    assert_eq!(q(&mut d, "SELECT p, third, small FROM r"), vec!["3.00|1.00|6"]);
    // NOT NULL holds for a worked-out column too.
    ok(&mut d, "CREATE TABLE nn (p INT, d INT NOT NULL AS (p * 2))");
    assert!(no(&mut d, "INSERT INTO nn (p) VALUES (NULL)").contains("worked out as NULL"));
}

#[test]
fn row_checks() {
    let mut d = shop();
    let before = q(&mut d, "SELECT * FROM line ORDER BY id");
    for (sql, why) in [
        ("INSERT INTO line (orders_id, qty) VALUES (1, -1)", "check line_chk_1 is violated"),
        ("INSERT INTO line (orders_id, qty, price) VALUES (1, 1, 0)", "check priced is violated"),
        // One bad row in three: none go in.
        ("INSERT INTO line (orders_id, qty) VALUES (1, 1), (1, -5), (2, 2)", "line_chk_1"),
        ("UPDATE line SET qty = qty - 3 WHERE orders_id = 1", "line_chk_1"),
        ("UPDATE line SET price = -1 WHERE id = 3", "priced"),
    ] {
        let e = no(&mut d, sql);
        assert!(e.contains(why), "{sql}: {e}");
    }
    assert_eq!(q(&mut d, "SELECT * FROM line ORDER BY id"), before);
    d.check_kept().unwrap();
    // NULL lets a row in, as in MySQL: price IS NULL is allowed by the OR,
    // and a check that comes out NULL passes.
    ok(&mut d, "CREATE TABLE t (a INT CHECK (a > 0))");
    ok(&mut d, "INSERT INTO t (a) VALUES (NULL), (1)");
    assert!(no(&mut d, "INSERT INTO t (a) VALUES (0)").contains("t_chk_1"));
    // A check may read a worked-out column.
    ok(&mut d, "CREATE TABLE w (a INT, b INT AS (a * 2), CHECK (b < 10))");
    ok(&mut d, "INSERT INTO w (a) VALUES (4)");
    assert!(no(&mut d, "INSERT INTO w (a) VALUES (5)").contains("w_chk_1"));
    // Names: given, or table_chk_n in order; a name used twice is refused.
    assert!(no(&mut d, "CREATE TABLE x (a INT, CONSTRAINT priced CHECK (a > 0))").contains("already a check named priced"));
    assert!(no(&mut d, "CREATE TABLE x (a INT CHECK (a > 0), CONSTRAINT x_chk_1 CHECK (a < 9))").contains("already a check named x_chk_1"));
    // What a check can't read.
    for (sql, why) in [
        ("CREATE TABLE y IN orders (a INT, CHECK (orders_id > 0))", "can't read orders_id"),
        ("CREATE TABLE y (a INT, CHECK (id > 0))", "can't read id"),
        ("CREATE TABLE y (a INT, CHECK (a > (SELECT 1)))", "subquery"),
        ("CREATE TABLE y (a TIMESTAMP, CHECK (a < NOW()))", "NOW()"),
        ("CREATE TABLE y (a INT, CHECK (MAX(a) > 0))", "a check on totals is SUM(column)"),
    ] {
        let e = no(&mut d, sql);
        assert!(e.contains(why), "{sql}: {e}");
    }
    // Checks come back from the log.
    let mut d = reopen(d);
    assert!(no(&mut d, "INSERT INTO line (orders_id, qty) VALUES (1, -1)").contains("line_chk_1"));
}

fn bank() -> Db {
    let mut d = db();
    d.execute_all(
        "CREATE TABLE account (name TEXT);
         CREATE TABLE txn IN account (amount DECIMAL(12,2) NOT NULL, note TEXT, CONSTRAINT no_overdraft CHECK (SUM(amount) >= 0));
         INSERT INTO account (name) VALUES ('a'), ('b');",
    )
    .unwrap();
    d
}

#[test]
fn checks_on_totals() {
    let mut d = bank();
    // From an empty account, a withdrawal is refused.
    assert!(no(&mut d, "INSERT INTO txn (account_id, amount) VALUES (1, -0.01)").contains("check no_overdraft is violated: the txn of account 1 would total -0.01"));
    ok(&mut d, "INSERT INTO txn (account_id, amount) VALUES (1, 100.00)");
    // One cent past the balance is refused; exactly to zero is allowed.
    no(&mut d, "INSERT INTO txn (account_id, amount) VALUES (1, -100.01)");
    ok(&mut d, "INSERT INTO txn (account_id, amount) VALUES (1, -100.00)");
    // Removing or shrinking the deposit that covers the withdrawal is refused.
    no(&mut d, "DELETE FROM txn WHERE id = 1");
    no(&mut d, "UPDATE txn SET amount = 99.99 WHERE id = 1");
    // Another account's money doesn't help.
    ok(&mut d, "INSERT INTO txn (account_id, amount) VALUES (2, 50)");
    no(&mut d, "INSERT INTO txn (account_id, amount) VALUES (1, -1)");
    // Moving a deposit out of an account leaves it overdrawn: refused.
    no(&mut d, "UPDATE txn SET account_id = 2 WHERE id = 1");
    // A statement is checked when it ends: two changes inside one that
    // pass through below zero and end at zero are allowed.
    ok(&mut d, "INSERT INTO txn (account_id, amount, note) VALUES (2, -20, 'x'), (2, -30, 'y')");
    ok(&mut d, "UPDATE txn SET amount = CASE WHEN note = 'x' THEN -50 ELSE 0 END WHERE account_id = 2 AND note IS NOT NULL");
    assert_eq!(q(&mut d, "SELECT account_id, SUM(amount) FROM txn GROUP BY account_id ORDER BY account_id"), vec!["1|0.00", "2|0.00"]);
    // A bulk change over every row: taking 1 off every amount is refused.
    no(&mut d, "UPDATE txn SET amount = amount - 1");
    // In a transaction, a refused statement leaves the earlier ones.
    ok(&mut d, "BEGIN");
    ok(&mut d, "INSERT INTO txn (account_id, amount) VALUES (1, 10)");
    no(&mut d, "INSERT INTO txn (account_id, amount) VALUES (1, -11)");
    ok(&mut d, "INSERT INTO txn (account_id, amount) VALUES (1, -10)");
    ok(&mut d, "COMMIT");
    // Deleting an account deletes its rows; nothing is left to check.
    ok(&mut d, "DELETE FROM account WHERE id = 2");
    let mut d = reopen(d);
    no(&mut d, "INSERT INTO txn (account_id, amount) VALUES (1, -1)");
    d.check_kept().unwrap();
    // Declarations.
    for (sql, why) in [
        ("CREATE TABLE t1 IN account (v INT, CHECK (SUM(v) >= 1))", "has a total of 0, which this check refuses"),
        ("CREATE TABLE t2 IN account (v INT, CHECK (SUM(v) < 0))", "has a total of 0"),
        ("CREATE TABLE t3 (v INT, CHECK (SUM(v) >= 0))", "isn't IN another table"),
        ("CREATE TABLE t4 IN account (v TEXT, CHECK (SUM(v) >= 0))", "adds whole numbers or decimals"),
        ("CREATE TABLE t5 IN account (v INT, CHECK (SUM(v) + 1 >= 0))", "a check on totals is SUM(column)"),
        ("CREATE TABLE t6 IN account (v INT, CHECK (SUM(v) >= v))", "a check on totals is SUM(column)"),
        ("CREATE TABLE t7 IN account (v INT, CHECK (SUM(DISTINCT v) >= 0))", "a check on totals is SUM(column)"),
        ("CREATE TABLE t8 IN account (v INT, CHECK (SUM(account_id) >= 0))", "adds a column of the table"),
    ] {
        let e = no(&mut d, sql);
        assert!(e.contains(why), "{sql}: {e}");
    }
    // A ceiling, and an overdraft limit, written either way round.
    ok(&mut d, "CREATE TABLE card IN account (spend INT, CHECK (SUM(spend) <= 1000), CHECK (-500 <= SUM(spend)))");
    ok(&mut d, "INSERT INTO card (account_id, spend) VALUES (1, 1000), (1, -1500)");
    no(&mut d, "INSERT INTO card (account_id, spend) VALUES (1, -1)");
    no(&mut d, "UPDATE card SET spend = 1 WHERE id = 2"); // total 1,001
    ok(&mut d, "UPDATE card SET spend = 1001 WHERE id = 1"); // total -499
}

// ---- Random: refusals are exact both ways ----------------------------------------

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Every change the check lets through leaves every account at or above
/// its floor (worked out from the rows of a database without the check),
/// and every change it refuses would have taken one below.
#[test]
fn random_floor_is_exact() {
    let (mut accepted, mut refused, mut other) = (0, 0, 0);
    for seed in 1..=12u64 {
        let mut r = Rng(seed.wrapping_mul(0x2545F4914F6CDD1D));
        let with = "CREATE TABLE branch (n INT); CREATE TABLE account IN branch (n INT);
                    CREATE TABLE txn IN account (amount INT, tag TEXT, CONSTRAINT f CHECK (SUM(amount) >= -50))";
        let without = "CREATE TABLE branch (n INT); CREATE TABLE account IN branch (n INT); CREATE TABLE txn IN account (amount INT, tag TEXT)";
        let (mut d, mut plain) = (db(), db());
        d.execute_all(with).unwrap();
        plain.execute_all(without).unwrap();
        for s in ["INSERT INTO branch (n) VALUES (1), (2)", "INSERT INTO account (branch_id, n) VALUES (1, 1), (1, 2), (2, 3), (2, 4)"] {
            d.execute(s).unwrap();
            plain.execute(s).unwrap();
        }
        for _ in 0..600 {
            let a = 1 + r.below(4);
            let s = match r.below(9) {
                0..=2 => format!("INSERT INTO txn (account_id, amount, tag) VALUES ({a}, {}, '{}')", r.below(120) as i64 - 60, ["x", "y"][r.below(2) as usize]),
                3 => format!("DELETE FROM txn WHERE id = {}", 1 + r.below(300)),
                4 => format!("UPDATE txn SET amount = {} WHERE id = {}", r.below(120) as i64 - 60, 1 + r.below(300)),
                5 => format!("UPDATE txn SET amount = amount {} {} WHERE {}", ["+", "-", "*"][r.below(3) as usize], r.below(5), ["account_id = 1", "branch_id = 2", "tag = 'x'", "1 = 1"][r.below(4) as usize]),
                6 => format!("UPDATE txn SET account_id = {a} WHERE id = {}", 1 + r.below(300)),
                7 => format!("UPDATE account SET branch_id = {} WHERE id = {a}", 1 + r.below(2)),
                _ => format!("DELETE FROM txn WHERE amount > {} AND account_id = {a}", r.below(60)),
            };
            plain.execute("BEGIN").unwrap();
            let p = plain.execute(&s);
            let floor_ok = q(&mut plain, "SELECT COUNT(*) FROM (SELECT account_id, SUM(amount) AS t FROM txn GROUP BY account_id) x WHERE t < -50") == vec!["0"];
            match d.execute(&s) {
                Ok(_) => {
                    assert!(p.is_ok() && floor_ok, "seed {seed}: accepted but breaks the floor: {s}");
                    plain.execute("COMMIT").unwrap();
                    accepted += 1;
                }
                Err(e) if e.to_string().contains("check f is violated") => {
                    assert!(p.is_ok() && !floor_ok, "seed {seed}: refused but keeps the floor: {s}");
                    plain.execute("ROLLBACK").unwrap();
                    refused += 1;
                }
                Err(e) => {
                    assert!(p.is_err(), "seed {seed}: refused for another reason only with the check: {s}: {e}");
                    plain.execute("ROLLBACK").unwrap();
                    other += 1;
                }
            }
            assert_eq!(q(&mut d, "SELECT * FROM txn ORDER BY id"), q(&mut plain, "SELECT * FROM txn ORDER BY id"), "seed {seed} after {s}");
        }
        d.check_kept().unwrap();
    }
    println!("{accepted} accepted, {refused} refused by the floor, {other} refused for other reasons");
    assert!(accepted > 3000 && refused > 500, "{accepted} {refused}");
}

/// A log written by an early server (body version 1, before worked-out
/// columns and checks): it still opens, with its rows, comments and index.
/// Made with that server over its MySQL protocol: two tables, five inserts,
/// an update and a delete.
#[test]
fn step3_log_still_opens() {
    let tmp = std::env::temp_dir().join(format!("beenga-step3-{}.log", std::process::id()));
    std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/step3.log"), &tmp).unwrap();
    let (mut d, _) = Db::open(&tmp, Flush::Never).unwrap();
    assert_eq!(q(&mut d, "SELECT * FROM customer"), vec!["1|ann|oslo"]);
    assert_eq!(q(&mut d, "SELECT * FROM orders ORDER BY id"), vec!["1|1|10.50|2026-01-02", "2|1|3.25|NULL"]);
    assert_eq!(d.table("customer").unwrap().comment.as_deref(), Some("people"));
    assert_eq!(d.index_defs("orders"), vec![("t".to_string(), vec!["total".to_string()], false)]);
    d.check_kept().unwrap();
    // New writes go on in the new version, and both read back together.
    ok(&mut d, "CREATE TABLE extra IN orders (n INT, m INT AS (n * 2), CHECK (n > 0))");
    ok(&mut d, "INSERT INTO extra (orders_id, n) VALUES (1, 4)");
    drop(d);
    let (mut d, _) = Db::open(&tmp, Flush::Never).unwrap();
    assert_eq!(q(&mut d, "SELECT n, m FROM extra"), vec!["4|8"]);
    assert!(no(&mut d, "INSERT INTO extra (orders_id, n) VALUES (1, 0)").contains("extra_chk_1"));
    std::fs::remove_file(&tmp).unwrap();
}

/// SHOW CREATE TABLE writes worked-out columns and checks so that running
/// its text makes the same table again.
#[cfg(feature = "server")]
#[test]
fn show_create_table_keeps_worked_out_and_checks() {
    let mut d = shop();
    ok(&mut d, "CREATE TABLE txn IN orders (amount DECIMAL(12,2) NOT NULL, CONSTRAINT floor CHECK (SUM(amount) >= -10))");
    let text = |d: &Db, t: &str| beenga_engine::server::create_text(d.table(t).unwrap(), &d.index_defs(t));
    let line = text(&d, "line");
    assert!(line.contains("`amount` DECIMAL(14,2) AS (qty * price) STORED") && line.contains("CONSTRAINT `line_chk_1` CHECK (qty >= 0)") && line.contains("CONSTRAINT `priced` CHECK (price > 0 OR price IS NULL)"), "{line}");
    let mut e = db();
    for t in ["customer", "orders", "line", "txn"] {
        ok(&mut e, &text(&d, t));
        assert_eq!(text(&e, t), text(&d, t));
    }
    ok(&mut e, "INSERT INTO customer (name) VALUES ('x')");
    ok(&mut e, "INSERT INTO orders (customer_id) VALUES (1)");
    ok(&mut e, "INSERT INTO line (orders_id, qty, price) VALUES (1, 3, 2.00)");
    assert_eq!(q(&mut e, "SELECT amount, big FROM line"), vec!["6.00|0"]);
    assert!(no(&mut e, "INSERT INTO line (orders_id, qty) VALUES (1, -1)").contains("line_chk_1"));
    assert!(no(&mut e, "INSERT INTO txn (orders_id, amount) VALUES (1, -10.01)").contains("floor"));
}
