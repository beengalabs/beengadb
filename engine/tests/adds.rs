//! Transactions that only add to a row don't wait for each other.

use beenga_engine::sql::{parse, shaped};
use beenga_engine::{Db, Error, Mem, Output};

fn run_as(d: &mut Db, c: u64, sql: &str, locking: bool) -> Result<Output, Error> {
    match shaped(sql) {
        Some(s) => d.run_kept(c, s.stmt, locking, Some(&s.fill)),
        None => d.run_as(c, parse(sql).unwrap().remove(0), locking),
    }
}
fn run(d: &mut Db, c: u64, sql: &str) -> Result<Output, Error> {
    run_as(d, c, sql, false)
}
#[track_caller]
fn ok(d: &mut Db, c: u64, sql: &str) -> Output {
    run(d, c, sql).unwrap_or_else(|e| panic!("connection {c}: {sql}: {e}"))
}
#[track_caller]
fn waits(d: &mut Db, c: u64, sql: &str) -> Vec<u64> {
    match run(d, c, sql) {
        Err(Error::Blocked(on)) => on,
        o => panic!("connection {c}: {sql}: expected to wait, got {o:?}"),
    }
}
#[track_caller]
fn one(d: &mut Db, c: u64, sql: &str) -> String {
    match ok(d, c, sql) {
        Output::Rows { rows, .. } => rows.iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect::<Vec<_>>().join(","),
        o => panic!("{sql}: {o:?}"),
    }
}
fn affected(o: Output) -> u64 {
    match o {
        Output::Done { affected, .. } => affected,
        o => panic!("{o:?}"),
    }
}

const ADD: &str = "UPDATE item SET stock = stock + 1 WHERE id = 1";
const TAKE: &str = "UPDATE item SET stock = stock - 1 WHERE id = 1";
const BUY: &str = "UPDATE item SET stock = stock - 1 WHERE id = 1 AND stock >= 1";
const STOCK: &str = "SELECT stock FROM item WHERE id = 1";

/// Item 1 has 10 in stock, item 2 has 5; every shape used has a plan kept.
fn shop_on(d: Db) -> Db {
    shop_with(d, true)
}
fn shop_with(mut d: Db, checked: bool) -> Db {
    for s in [
        "CREATE TABLE shop (name TEXT, visits INT NOT NULL DEFAULT 0)",
        "CREATE TABLE item IN shop (stock INT NOT NULL, price DECIMAL(6,2), name TEXT, small TINYINT NOT NULL DEFAULT 0, code INT, CHECK (stock >= 0), INDEX by_stock (stock), UNIQUE INDEX by_code (code))",
        "CREATE TABLE sale IN shop ALSO item (qty INT)",
        "INSERT INTO shop (name) VALUES ('a'), ('b')",
        "INSERT INTO item (shop_id, stock, price, name, code) VALUES (1, 10, 1.50, 'pen', 1), (1, 5, 2.00, 'ink', 50)",
    ] {
        ok(&mut d, 0, &if checked { s.to_string() } else { s.replace("CHECK (stock >= 0), ", "") });
    }
    for s in [
        ADD,
        TAKE,
        BUY,
        "UPDATE item SET stock = 1 + stock WHERE id = 1",
        "UPDATE item SET price = price + 0.25 WHERE id = 1",
        "UPDATE item SET stock = stock - 1, price = price + 0.25 WHERE id = 1",
        "UPDATE item SET small = small + 1 WHERE id = 1",
        "UPDATE item SET code = code + 1 WHERE id = 1",
        "UPDATE item SET stock = stock * 2 WHERE id = 1",
        "UPDATE item SET stock = stock - 1 WHERE id = 1 AND stock <> 7",
        "UPDATE item SET stock = stock - 1 WHERE id = 1 AND name <> 'zzz'",
        "UPDATE shop SET visits = visits + 1 WHERE id = 1",
    ] {
        for _ in 0..3 {
            ok(&mut d, 0, s);
        }
    }
    ok(&mut d, 0, "UPDATE item SET stock = 10, price = 1.50, small = 0, code = 1 WHERE id = 1");
    ok(&mut d, 0, "UPDATE shop SET visits = 0 WHERE id = 1");
    d
}
fn shop() -> Db {
    shop_on(Db::in_memory())
}

#[test]
fn additions_to_one_row_dont_wait_and_all_count() {
    let mut d = shop_on(Db::open_on(Box::new(Mem::default())).unwrap().0);
    for c in 1..=8 {
        ok(&mut d, c, "BEGIN");
        assert_eq!(affected(ok(&mut d, c, if c % 2 == 0 { ADD } else { TAKE })), 1);
        ok(&mut d, c, "UPDATE item SET stock = stock - 1, price = price + 0.25 WHERE id = 1");
        ok(&mut d, c, "UPDATE item SET stock = 1 + stock WHERE id = 1");
    }
    assert_eq!(d.owed(), 8);
    // Others see the row as it is committed, at once; one on its own adds too.
    assert_eq!(one(&mut d, 9, STOCK), "10");
    ok(&mut d, 9, ADD);
    assert_eq!(one(&mut d, 9, STOCK), "11");
    for c in 1..=8 {
        ok(&mut d, c, if c == 3 { "ROLLBACK" } else { "COMMIT" });
    }
    // 4 added, 3 of 4 took, 1 on its own.
    assert_eq!(one(&mut d, 9, "SELECT stock, price FROM item WHERE id = 1"), "12|3.25");
    assert_eq!(one(&mut d, 9, "SELECT SUM(stock) FROM item WHERE shop_id = 1"), "17");
    d.check_kept().unwrap();
    d.check_indexes().unwrap();
    let (mut again, _) = Db::open_on(d.into_medium().unwrap()).unwrap();
    assert_eq!(one(&mut again, 0, "SELECT stock, price FROM item WHERE id = 1"), "12|3.25");
    again.check_kept().unwrap();
}

/// A counter read back: each transaction sees its own number, and none the same.
#[test]
fn a_row_read_back_is_its_own() {
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 2, "BEGIN");
    ok(&mut d, 1, ADD);
    ok(&mut d, 2, ADD);
    // Neither has seen the row: whoever reads first has it, the other added after.
    assert_eq!(one(&mut d, 1, STOCK), "11");
    assert_eq!(waits(&mut d, 2, STOCK), [1]);
    assert_eq!(one(&mut d, 3, STOCK), "10", "what is committed, for one who changed nothing");
    // The second wants the row to itself now, to put its addition in: a third lines up behind it.
    assert_eq!(waits(&mut d, 3, ADD), [2]);
    ok(&mut d, 1, ADD);
    assert_eq!(one(&mut d, 1, STOCK), "12");
    ok(&mut d, 1, "COMMIT");
    assert_eq!(one(&mut d, 2, STOCK), "13");
    ok(&mut d, 2, "COMMIT");
    // One that commits without reading waits for the one that has the row.
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 2, "BEGIN");
    ok(&mut d, 1, ADD);
    ok(&mut d, 2, ADD);
    assert_eq!(one(&mut d, 1, STOCK), "14");
    assert_eq!(waits(&mut d, 2, "COMMIT"), [1]);
    assert!(d.in_transaction_of(2));
    ok(&mut d, 1, "ROLLBACK");
    ok(&mut d, 2, "COMMIT");
    assert_eq!(one(&mut d, 0, STOCK), "14");
}

/// Every way of reading the row gives a transaction its own addition.
#[test]
fn its_own_reads_count_what_it_added() {
    for (sql, want) in [
        (STOCK, "11"),
        ("SELECT id FROM item WHERE stock = 11", "1"),
        ("SELECT MAX(stock) FROM item", "11"),
        ("SELECT stock FROM item WHERE shop_id = 1 ORDER BY id", "11,5"),
        ("SELECT SUM(stock) FROM item", "16"),
        ("SELECT SUM(stock) FROM item WHERE shop_id = 1", "16"),
        ("SELECT AVG(stock), COUNT(*) FROM item WHERE shop_id = 1", "8.0000|2"),
        ("SELECT shop_id, SUM(stock) FROM item GROUP BY shop_id", "1|16"),
        ("SELECT s.name, i.stock FROM shop s JOIN item i ON i.shop_id = s.id WHERE i.id = 1", "a|11"),
        ("SELECT (SELECT stock FROM item WHERE id = 1)", "11"),
    ] {
        for shared in [true, false] {
            let mut d = shop();
            ok(&mut d, 1, "BEGIN");
            ok(&mut d, 1, ADD);
            let by_sharing = match shaped(sql) {
                Some(q) if shared => d.read_kept(1, &q.stmt, Some(&q.fill)),
                _ if shared => d.read_as(1, &parse(sql).unwrap()[0]),
                _ => None,
            };
            let got = match by_sharing {
                Some(Ok(Output::Rows { rows, .. })) => rows.iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect::<Vec<_>>().join(","),
                Some(o) => panic!("{o:?}"),
                None => one(&mut d, 1, sql),
            };
            assert_eq!(got, want, "{sql}");
            ok(&mut d, 1, "ROLLBACK");
            assert_eq!(one(&mut d, 1, STOCK), "10", "{sql}");
            d.check_kept().unwrap();
        }
    }
    // Read back, it is a change like any other: others' totals leave it out.
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, ADD);
    assert_eq!(one(&mut d, 1, STOCK), "11");
    assert_eq!(one(&mut d, 1, "SELECT SUM(stock) FROM item WHERE shop_id = 1"), "16");
    assert_eq!(one(&mut d, 2, "SELECT SUM(stock) FROM item WHERE shop_id = 1"), "15");
    // Totals don't take the row: others go on adding.
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, ADD);
    assert_eq!(one(&mut d, 1, "SELECT SUM(stock) FROM item WHERE shop_id = 1"), "16");
    ok(&mut d, 2, "BEGIN");
    ok(&mut d, 2, ADD);
    assert_eq!(one(&mut d, 2, "SELECT SUM(stock) FROM item WHERE shop_id = 1"), "16");
    assert_eq!(one(&mut d, 3, "SELECT SUM(stock) FROM item WHERE shop_id = 1"), "15");
    assert_eq!(d.owed(), 2);
}

/// Every kind of change by the transaction itself, after it added to the row.
#[test]
fn its_own_changes_see_what_it_added() {
    for (sql, stock) in [
        ("UPDATE item SET stock = stock * 2 WHERE id = 1", "22"),
        ("UPDATE item SET stock = stock * 2", "22"),
        ("UPDATE item SET stock = stock * 2 WHERE stock = 11", "22"),
        ("UPDATE item SET stock = 3 WHERE id = 1", "3"),
        ("UPDATE item SET name = 'x' WHERE id = 1", "11"),
        ("UPDATE item SET shop_id = 2 WHERE id = 1", "11"),
        ("UPDATE item i JOIN shop s ON s.id = i.shop_id SET i.stock = i.stock + 5 WHERE i.id = 1", "16"),
        ("DELETE FROM item WHERE id = 1", ""),
        ("DELETE FROM item WHERE stock = 11", ""),
        ("DELETE FROM shop WHERE id = 1", ""),
        ("INSERT INTO item (id, shop_id, stock) VALUES (1, 1, 1) ON DUPLICATE KEY UPDATE stock = stock + 100", "111"),
        ("INSERT INTO item (shop_id, stock) SELECT 2, stock FROM item WHERE id = 1", "11"),
        ("INSERT INTO sale (shop_id, item_id, qty) VALUES (1, 1, 1)", "11"),
        ("CREATE INDEX by_name ON item (name)", "11"),
    ] {
        let mut d = shop();
        ok(&mut d, 1, "BEGIN");
        ok(&mut d, 1, ADD);
        ok(&mut d, 1, sql);
        assert_eq!(one(&mut d, 1, STOCK), stock, "{sql}");
        if sql.contains("SELECT 2") {
            assert_eq!(one(&mut d, 1, "SELECT stock FROM item WHERE shop_id = 2"), "11");
        }
        ok(&mut d, 1, "COMMIT");
        assert_eq!(one(&mut d, 2, STOCK), stock, "{sql}");
        d.check_kept().unwrap();
        d.check_indexes().unwrap();
    }
}

/// Every kind of change by another waits for those adding, and then counts them.
#[test]
fn others_changes_wait_for_additions() {
    for sql in [
        "UPDATE item SET stock = stock * 2 WHERE id = 1",
        "UPDATE item SET stock = stock * 2",
        "UPDATE item SET stock = stock * 2 WHERE shop_id = 1",
        "UPDATE item SET name = 'x' WHERE id = 1",
        "UPDATE item SET shop_id = 2 WHERE id = 1",
        "DELETE FROM item WHERE id = 1",
        "DELETE FROM shop WHERE id = 1",
        "ALTER TABLE item ADD COLUMN more INT",
        "DROP TABLE sale",
        "CHECKPOINT",
    ] {
        let mut d = shop();
        ok(&mut d, 1, "BEGIN");
        ok(&mut d, 1, ADD);
        assert_eq!(waits(&mut d, 2, sql), [1], "{sql}");
        ok(&mut d, 1, "COMMIT");
        assert_eq!(one(&mut d, 3, STOCK), "11", "{sql}");
        if sql != "CHECKPOINT" {
            ok(&mut d, 2, sql);
        }
        d.check_kept().unwrap();
        d.check_indexes().unwrap();
    }
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, ADD);
    // A locking read gives what no one can still change.
    ok(&mut d, 2, "BEGIN");
    assert!(matches!(run_as(&mut d, 2, STOCK, true), Err(Error::Blocked(on)) if on == [1]));
    ok(&mut d, 1, "COMMIT");
    run_as(&mut d, 2, STOCK, true).unwrap();
    assert_eq!(waits(&mut d, 3, ADD), [2], "and holds the row against additions");
    // The one that locked it adds in place.
    ok(&mut d, 2, ADD);
    assert_eq!(d.owed(), 0);
    // A row that only links to the one added to, or sits under it, doesn't wait.
    ok(&mut d, 2, "COMMIT");
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, TAKE);
    ok(&mut d, 1, "UPDATE shop SET visits = visits + 1 WHERE id = 1");
    ok(&mut d, 1, "INSERT INTO sale (shop_id, item_id, qty) VALUES (1, 1, 1)");
    assert_eq!(d.owed(), 2, "nor does it take the row for itself");
    ok(&mut d, 2, "INSERT INTO sale (shop_id, item_id, qty) VALUES (1, 1, 1)");
    ok(&mut d, 1, "COMMIT");
    assert_eq!(one(&mut d, 1, "SELECT visits FROM shop WHERE id = 1"), "1");
}

#[test]
fn limits_hold_whoever_commits() {
    // A CHECK: 10 in stock, 10 taken and not committed, and the next waits.
    let mut d = shop();
    for c in 1..=10 {
        ok(&mut d, c, "BEGIN");
        ok(&mut d, c, TAKE);
    }
    assert_eq!(waits(&mut d, 11, TAKE), (1..=10).collect::<Vec<_>>());
    ok(&mut d, 1, "ROLLBACK");
    ok(&mut d, 11, TAKE);
    for c in 2..=10 {
        ok(&mut d, c, "COMMIT");
    }
    assert_eq!(one(&mut d, 0, STOCK), "0");
    assert!(matches!(run(&mut d, 0, TAKE), Err(Error::Refused(m)) if m.contains("check")));
    // One transaction by itself is held to it too, at once.
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, ADD);
    ok(&mut d, 1, TAKE);
    assert!(run(&mut d, 1, TAKE).is_err());
    ok(&mut d, 1, "COMMIT");
    assert_eq!(one(&mut d, 0, STOCK), "0");
    // What another may add isn't there to take.
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, ADD);
    assert!(run(&mut d, 2, TAKE).is_err());
    ok(&mut d, 1, "ROLLBACK");

    // WHERE: true whoever commits, or it waits; none left is no row.
    let mut d = shop();
    ok(&mut d, 0, "UPDATE item SET stock = 2 WHERE id = 1");
    for c in 1..=2 {
        ok(&mut d, c, "BEGIN");
        assert_eq!(affected(ok(&mut d, c, BUY)), 1);
    }
    assert_eq!(d.owed(), 2);
    assert_eq!(waits(&mut d, 3, BUY), [1, 2]);
    ok(&mut d, 1, "COMMIT");
    ok(&mut d, 2, "COMMIT");
    assert_eq!(affected(ok(&mut d, 3, BUY)), 0);
    // It asks about what the transaction itself took.
    ok(&mut d, 0, "UPDATE item SET stock = 1 WHERE id = 1");
    ok(&mut d, 1, "BEGIN");
    assert_eq!(affected(ok(&mut d, 1, BUY)), 1);
    assert_eq!(affected(ok(&mut d, 1, BUY)), 0);
    ok(&mut d, 1, "COMMIT");
    assert_eq!(one(&mut d, 0, STOCK), "0");

    // The same with no CHECK behind it.
    let mut d = shop_with(Db::in_memory(), false);
    ok(&mut d, 0, "UPDATE item SET stock = 2 WHERE id = 1");
    for c in 1..=2 {
        ok(&mut d, c, "BEGIN");
        assert_eq!(affected(ok(&mut d, c, BUY)), 1);
    }
    assert_eq!(waits(&mut d, 3, BUY), [1, 2]);
    ok(&mut d, 1, "COMMIT");
    ok(&mut d, 2, "COMMIT");
    assert_eq!(affected(ok(&mut d, 3, BUY)), 0);
    // And from above: another may take it past what the WHERE allows.
    let few = "UPDATE item SET stock = stock + 1 WHERE id = 1 AND stock <= 0";
    ok(&mut d, 3, few);
    ok(&mut d, 0, "UPDATE item SET stock = 0 WHERE id = 1");
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, ADD);
    assert_eq!(waits(&mut d, 3, few), [1]);

    // The column's own range, both ways.
    let mut d = shop();
    let up = "UPDATE item SET small = small + 1 WHERE id = 1";
    ok(&mut d, 0, "UPDATE item SET small = 126 WHERE id = 1");
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, up);
    assert_eq!(waits(&mut d, 2, up), [1]);
    ok(&mut d, 1, "COMMIT");
    assert!(run(&mut d, 2, up).is_err());
    assert_eq!(one(&mut d, 0, "SELECT small FROM item WHERE id = 1"), "127");
}

/// A change to many rows at once, kept as one rule, and additions.
#[test]
fn a_bulk_change_and_additions() {
    let make = || {
        let mut d = Db::in_memory();
        ok(&mut d, 0, "CREATE TABLE t (n INT NOT NULL)");
        ok(&mut d, 0, &format!("INSERT INTO t (n) VALUES {}", vec!["(10)"; 5000].join(",")));
        for _ in 0..3 {
            ok(&mut d, 0, "UPDATE t SET n = n + 0 WHERE id = 9");
            ok(&mut d, 0, "UPDATE t SET n = n + 1 WHERE id = 7");
        }
        ok(&mut d, 0, "UPDATE t SET n = 10 WHERE id = 7");
        ok(&mut d, 1, "BEGIN");
        ok(&mut d, 1, "UPDATE t SET n = n + 1 WHERE id = 7");
        assert_eq!(d.owed(), 1);
        d
    };
    // By the one that added: its addition comes first.
    let mut d = make();
    ok(&mut d, 1, "UPDATE t SET n = n * 2");
    assert!(d.bulk_rules() > 0, "a rule, or this shows nothing");
    assert_eq!(one(&mut d, 1, "SELECT n FROM t WHERE id = 7"), "22");
    ok(&mut d, 1, "COMMIT");
    assert_eq!(one(&mut d, 0, "SELECT n FROM t WHERE id = 7"), "22");
    assert_eq!(one(&mut d, 0, "SELECT SUM(n) FROM t"), "100002");
    d.check_kept().unwrap();
    // By another: it waits.
    let mut d = make();
    assert_eq!(waits(&mut d, 2, "UPDATE t SET n = n * 2"), [1]);
    ok(&mut d, 1, "COMMIT");
    ok(&mut d, 2, "UPDATE t SET n = n * 2");
    assert_eq!(one(&mut d, 0, "SELECT n FROM t WHERE id = 7"), "22");
    // On top of a rule committed before, and not over one that isn't.
    ok(&mut d, 2, "BEGIN");
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "UPDATE t SET n = n + 1 WHERE id = 7");
    ok(&mut d, 1, "COMMIT");
    ok(&mut d, 2, "UPDATE t SET n = n * 2");
    assert_eq!(waits(&mut d, 1, "UPDATE t SET n = n + 1 WHERE id = 7"), [2]);
    ok(&mut d, 2, "ROLLBACK");
    assert_eq!(one(&mut d, 0, "SELECT n FROM t WHERE id = 7"), "23");
    d.check_kept().unwrap();
}

/// What isn't an addition, or can't be told to hold, takes the row as before.
#[test]
fn other_changes_take_the_row() {
    for sql in [
        "UPDATE item SET stock = stock * 2 WHERE id = 1",
        "UPDATE item SET code = code + 1 WHERE id = 1",
        "UPDATE item SET stock = stock - 1 WHERE id = 1 AND stock <> 7",
        "UPDATE item SET stock = stock + 0 WHERE id = 1",
    ] {
        let mut d = shop();
        ok(&mut d, 1, "BEGIN");
        ok(&mut d, 1, sql);
        assert_eq!(d.owed(), 0, "{sql}");
        if !sql.contains("+ 0") {
            assert_eq!(waits(&mut d, 2, sql), [1], "{sql}");
        }
    }
    // A condition on something no addition changes is fine.
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "UPDATE item SET stock = stock - 1 WHERE id = 1 AND name <> 'zzz'");
    assert_eq!(d.owed(), 1);
    // NULL and something is NULL.
    let mut d = shop();
    ok(&mut d, 0, "UPDATE item SET price = NULL WHERE id = 1");
    ok(&mut d, 1, "BEGIN");
    assert_eq!(affected(ok(&mut d, 1, "UPDATE item SET price = price + 0.25 WHERE id = 1")), 0);
    assert_eq!(d.owed(), 0);
}

/// Someone who wants the row to themselves gets it, however many keep adding.
#[test]
fn no_one_new_adds_ahead_of_one_who_waits() {
    let set = "UPDATE item SET stock = 100 WHERE id = 1";
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, ADD);
    assert_eq!(waits(&mut d, 2, set), [1]);
    ok(&mut d, 3, "BEGIN");
    assert_eq!(waits(&mut d, 3, ADD), [2]);
    assert_eq!(waits(&mut d, 4, ADD), [2], "on its own too");
    ok(&mut d, 1, ADD);
    ok(&mut d, 1, "COMMIT");
    let ends = d.ends();
    ok(&mut d, 2, set);
    assert!(d.ends() > ends, "those held back are told");
    ok(&mut d, 3, ADD);
    ok(&mut d, 3, "COMMIT");
    ok(&mut d, 4, ADD);
    assert_eq!(one(&mut d, 0, STOCK), "102");
    // One that gives up holds no one back.
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, ADD);
    waits(&mut d, 2, set);
    d.stop_waiting(2);
    ok(&mut d, 4, ADD);
    // Waiting for each other through that is found out.
    ok(&mut d, 3, "BEGIN");
    ok(&mut d, 3, "UPDATE item SET name = 'n' WHERE id = 2");
    waits(&mut d, 2, set);
    assert_eq!(waits(&mut d, 3, ADD), [2]);
    assert!(matches!(run(&mut d, 1, "UPDATE item SET name = 'm' WHERE id = 2"), Err(Error::Deadlock)));
}

#[test]
fn a_time_stamped_column_is_stamped() {
    let mut d = Db::in_memory();
    ok(&mut d, 0, "CREATE TABLE c (n INT, at TIMESTAMP(6) NULL ON UPDATE CURRENT_TIMESTAMP(6))");
    ok(&mut d, 0, "INSERT INTO c (n) VALUES (0)");
    let add = "UPDATE c SET n = n + 1 WHERE id = 1";
    for _ in 0..3 {
        ok(&mut d, 0, add);
    }
    let before = one(&mut d, 0, "SELECT at FROM c WHERE id = 1");
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, add);
    assert_eq!(d.owed(), 1);
    assert_eq!(one(&mut d, 0, "SELECT at FROM c WHERE id = 1"), before);
    ok(&mut d, 1, "COMMIT");
    assert!(one(&mut d, 0, "SELECT at FROM c WHERE id = 1") > before);
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }
}

/// Connections add, read back, set, sell and roll back at random. Kept
/// totals agree with rows, a counter read back is never given twice, stock
/// never goes below 0, the log replays, and running what was committed one
/// transaction after another, in the order of the commits, gives the same
/// rows and the same answers for every row read after it was added to.
#[test]
fn random_additions_come_to_one_after_another() {
    let (mut apart, mut blocked, mut deadlocks, mut read_back) = (0u64, 0u64, 0u64, 0u64);
    for seed in 1..=60u64 {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut d = shop_on(Db::open_on(Box::new(Mem::default())).unwrap().0);
        // Without the CHECK, and with every change made whatever its WHERE: each held as it
        // ran, before others that committed first.
        let mut plain = shop_with(Db::in_memory(), false);
        plain.set_adds(false);
        let mut waiting: Vec<Option<String>> = vec![None; 7];
        // What each open transaction ran: the statement, rows changed, and an answer that must stand.
        let mut ran: Vec<Vec<(String, u64, Option<String>)>> = vec![Vec::new(); 7];
        let mut added = [[false; 3]; 7];
        for _ in 0..600 {
            let c = 1 + r.below(6);
            let i = 1 + r.below(2);
            let s = waiting[c as usize].take().unwrap_or_else(|| match r.below(20) {
                0..=2 => "BEGIN".into(),
                3 | 4 => "COMMIT".into(),
                5 if r.below(2) == 0 => "ROLLBACK".into(),
                5..=8 => format!("UPDATE item SET stock = stock - {} WHERE id = {i}", 1 + r.below(4)),
                9..=11 => format!("UPDATE item SET stock = stock + {} WHERE id = {i}", 1 + r.below(4)),
                12 | 13 => format!("UPDATE item SET stock = stock - {n} WHERE id = {i} AND stock >= {n}", n = 1 + r.below(4)),
                14 if r.below(3) == 0 => format!("UPDATE item SET stock = {} WHERE id = {i}", r.below(12)),
                14 | 15 => format!("INSERT INTO sale (shop_id, item_id, qty) VALUES (1, {i}, 1)"),
                16 => "SELECT SUM(stock) FROM item WHERE shop_id = 1".into(),
                17 if r.below(3) == 0 => "UPDATE item SET stock = stock + 1".into(),
                _ => format!("SELECT stock FROM item WHERE id = {i}"),
            });
            let open = d.in_transaction_of(c);
            match run(&mut d, c, &s) {
                Err(Error::Blocked(_)) => {
                    blocked += 1;
                    if r.below(5) == 0 && s != "COMMIT" {
                        d.stop_waiting(c);
                    } else {
                        waiting[c as usize] = Some(s);
                    }
                }
                Err(Error::Deadlock) => {
                    deadlocks += 1;
                    ran[c as usize].clear();
                    added[c as usize] = [false; 3];
                }
                Err(_) => {}
                Ok(o) => {
                    let me = &mut ran[c as usize];
                    let id = s.split(" id = ").nth(1).map(|x| x.as_bytes()[0] - b'0');
                    match &o {
                        Output::Rows { rows, .. } => {
                            // Read after its own change: no one else can change it before the commit.
                            if let Some(id) = id.filter(|id| open && added[c as usize][*id as usize]) {
                                read_back += 1;
                                let _ = id;
                                me.push((s.clone(), 0, Some(format!("{rows:?}"))));
                            } else if s.contains("SUM") {
                                d.set_kept(false);
                                match d.run_as(c, parse(&s).unwrap().remove(0), false) {
                                    Ok(Output::Rows { rows: from_rows, .. }) => assert_eq!(&from_rows, rows, "seed {seed}: {s}"),
                                    Err(Error::Deadlock) => {
                                        me.clear();
                                        added[c as usize] = [false; 3];
                                    }
                                    _ => {}
                                }
                                d.stop_waiting(c);
                                d.set_kept(true);
                            }
                        }
                        Output::Done { affected, .. } if !matches!(s.as_str(), "BEGIN" | "COMMIT" | "ROLLBACK") => {
                            if *affected > 0 {
                                me.push((s.split(" AND ").next().unwrap().to_string(), *affected, None));
                            }
                            if s.starts_with("UPDATE") && *affected > 0 {
                                match id {
                                    Some(id) => added[c as usize][id as usize] = true,
                                    None => added[c as usize] = [true; 3],
                                }
                            }
                        }
                        _ => {}
                    }
                    if s == "ROLLBACK" {
                        me.clear();
                    }
                    if !d.in_transaction_of(c) {
                        for (s, n, answer) in me.drain(..) {
                            match run(&mut plain, 0, &s).unwrap_or_else(|e| panic!("seed {seed}: {s}, one after another: {e}")) {
                                Output::Rows { rows, .. } => assert_eq!(Some(format!("{rows:?}")), answer, "seed {seed}: {s}"),
                                Output::Done { affected, .. } => assert_eq!(affected, n, "seed {seed}: {s}"),
                            }
                        }
                        added[c as usize] = [false; 3];
                    }
                }
            }
            apart += d.owed() as u64;
            assert_eq!(one(&mut d, 9, "SELECT COUNT(*) FROM shop"), "2");
            if let Some(Ok(Output::Rows { rows, .. })) = d.read_as(9, &parse("SELECT id FROM item WHERE stock < 0").unwrap()[0]) {
                assert!(rows.is_empty(), "seed {seed}: stock below 0");
            }
        }
        for c in 1..=6 {
            let _ = run(&mut d, c, "ROLLBACK");
        }
        assert_eq!(d.owed(), 0);
        d.check_kept().unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        d.check_indexes().unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        let all = "SELECT id, stock FROM item ORDER BY id";
        let live = one(&mut d, 0, all);
        assert_eq!(live, one(&mut plain, 0, all), "seed {seed}: not what one after another gives");
        let (mut again, _) = Db::open_on(d.into_medium().unwrap()).unwrap();
        assert_eq!(one(&mut again, 0, all), live, "seed {seed}: the log gives other rows");
    }
    println!("{apart} kept apart, {blocked} waited, {deadlocks} deadlocks, {read_back} read back");
    assert!(apart > 5000 && blocked > 1000 && deadlocks > 50 && read_back > 500, "{apart} {blocked} {deadlocks} {read_back}");
}

/// A condition or a CHECK on a row's text is asked of the text it has, though
/// an addition with neither never looks at it.
#[test]
fn what_is_asked_of_a_rows_text_is_asked_of_its_text() {
    let mut d = shop_with(Db::in_memory(), false);
    let named = |is: &str| format!("UPDATE item SET stock = stock - 1 WHERE id = 1 AND name {is}");
    // Twice first, so each has a plan kept and can be an addition.
    for _ in 0..2 {
        assert_eq!(affected(ok(&mut d, 0, &named("IS NULL"))), 0);
        assert_eq!(affected(ok(&mut d, 0, &named("IS NOT NULL"))), 1);
    }
    for c in 1..=2 {
        ok(&mut d, c, "BEGIN");
        assert_eq!(affected(ok(&mut d, c, &named("IS NOT NULL"))), 1);
    }
    assert_eq!(d.owed(), 2, "neither waited for the other");
    ok(&mut d, 2, "ROLLBACK");
    ok(&mut d, 1, "COMMIT");
    ok(&mut d, 1, "BEGIN");
    assert_eq!(affected(ok(&mut d, 1, &named("IS NULL"))), 0, "its name is pen");
    ok(&mut d, 1, "COMMIT");
    assert_eq!(one(&mut d, 0, STOCK), "7");

    let mut d = Db::in_memory();
    ok(&mut d, 0, "CREATE TABLE item (stock INT NOT NULL, name TEXT, CHECK (name IS NOT NULL))");
    ok(&mut d, 0, "INSERT INTO item (stock, name) VALUES (10, 'pen')");
    ok(&mut d, 0, TAKE);
    ok(&mut d, 0, TAKE);
    for c in 1..=2 {
        ok(&mut d, c, "BEGIN");
        ok(&mut d, c, TAKE);
    }
    assert_eq!(d.owed(), 2, "neither waited for the other");
    ok(&mut d, 1, "COMMIT");
    ok(&mut d, 2, "COMMIT");
    assert_eq!(one(&mut d, 0, STOCK), "6");
}
