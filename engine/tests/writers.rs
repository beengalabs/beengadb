//! Many writers. Connections' transactions are open side by side;
//! each holds what it has written (and what SELECT ... FOR UPDATE read)
//! until it ends. A statement that meets what another holds changes nothing
//! and is blocked; one that would wait for ever is a deadlock.

use beenga_engine::sql::parse;
use beenga_engine::{Db, Error, Mem, Output};

fn st(sql: &str) -> beenga_engine::sql::Stmt {
    let mut s = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(s.len(), 1, "{sql}");
    s.remove(0)
}

fn run(d: &mut Db, c: u64, sql: &str) -> Result<Output, Error> {
    d.run_as(c, st(sql), false)
}

fn ok(d: &mut Db, c: u64, sql: &str) -> Output {
    run(d, c, sql).unwrap_or_else(|e| panic!("connection {c}: {sql}: {e}"))
}

/// The connections a statement waits for; it must be blocked.
fn waits(d: &mut Db, c: u64, sql: &str) -> Vec<u64> {
    match run(d, c, sql) {
        Err(Error::Blocked(on)) => on,
        other => panic!("connection {c}: {sql}: expected to wait, got {other:?}"),
    }
}

fn rows(d: &mut Db, c: u64, sql: &str) -> Vec<String> {
    match ok(d, c, sql) {
        Output::Rows { rows, .. } => rows.iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect(),
        o => panic!("{sql}: {o:?}"),
    }
}

fn shop_on(mut d: Db) -> Db {
    for s in [
        "CREATE TABLE customer (name TEXT, email TEXT, UNIQUE INDEX by_email (email))",
        "CREATE TABLE orders IN customer (total INT)",
        "CREATE TABLE product (name TEXT)",
        "CREATE TABLE line IN orders ALSO product (qty INT NOT NULL DEFAULT 1)",
        "CREATE TABLE account (name TEXT)",
        "CREATE TABLE entry IN account (amount INT, CONSTRAINT no_overdraft CHECK (SUM(amount) >= 0))",
        "INSERT INTO customer (name, email) VALUES ('ann', 'a@x'), ('bob', 'b@x'), ('cy', 'c@x')",
        "INSERT INTO orders (customer_id, total) VALUES (1, 10), (2, 20), (3, 30)",
        "INSERT INTO product (name) VALUES ('pen'), ('ink'), ('pad')",
        "INSERT INTO line (orders_id, product_id, qty) VALUES (1, 1, 1), (2, 2, 2)",
        "INSERT INTO account (name) VALUES ('a1'), ('a2')",
        "INSERT INTO entry (account_id, amount) VALUES (1, 100), (2, 100)",
    ] {
        ok(&mut d, 0, s);
    }
    d
}

fn shop() -> Db {
    shop_on(Db::in_memory())
}

#[test]
fn transactions_that_change_different_rows_dont_wait() {
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 2, "BEGIN");
    ok(&mut d, 1, "UPDATE customer SET name = 'ann2' WHERE id = 1");
    ok(&mut d, 2, "UPDATE customer SET name = 'bob2' WHERE id = 2");
    ok(&mut d, 2, "INSERT INTO orders (customer_id, total) VALUES (2, 5)");
    ok(&mut d, 1, "INSERT INTO orders (customer_id, total) VALUES (1, 7)");
    // A connection without a transaction changes a third row at once.
    ok(&mut d, 3, "UPDATE customer SET name = 'cy2' WHERE id = 3");
    assert_eq!(d.open_transactions(), 2);
    ok(&mut d, 2, "COMMIT");
    ok(&mut d, 1, "COMMIT");
    assert_eq!(rows(&mut d, 0, "SELECT name FROM customer ORDER BY id"), ["ann2", "bob2", "cy2"]);
    assert_eq!(rows(&mut d, 0, "SELECT customer_id, total FROM orders WHERE id > 3 ORDER BY id"), ["2|5", "1|7"]);
}

#[test]
fn a_row_another_transaction_changed_waits_and_nothing_changes() {
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "UPDATE customer SET name = 'one' WHERE id = 1");
    assert_eq!(waits(&mut d, 2, "UPDATE customer SET name = 'two' WHERE id = 1"), [1]);
    // The blocked statement changed nothing, in a transaction or not.
    assert_eq!(rows(&mut d, 1, "SELECT name FROM customer WHERE id = 1"), ["one"]);
    ok(&mut d, 2, "BEGIN");
    ok(&mut d, 2, "UPDATE customer SET name = 'bob2' WHERE id = 2");
    assert_eq!(waits(&mut d, 2, "UPDATE customer SET name = 'x' WHERE id IN (2, 1)"), [1]);
    assert_eq!(rows(&mut d, 2, "SELECT name FROM customer WHERE id = 2"), ["bob2"], "only the blocked statement is undone");
    ok(&mut d, 1, "COMMIT");
    ok(&mut d, 2, "UPDATE customer SET name = 'two' WHERE id = 1");
    ok(&mut d, 2, "COMMIT");
    assert_eq!(rows(&mut d, 0, "SELECT name FROM customer WHERE id <= 2 ORDER BY id"), ["two", "bob2"]);
}

#[test]
fn reads_see_only_what_is_committed_and_hold_nothing() {
    let mut d = shop();
    // What a read is found to meet: with this off it waits for it.
    d.set_past(false);
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "UPDATE customer SET name = 'secret' WHERE id = 1");
    // A read of the changed row waits; a read of another row doesn't.
    assert_eq!(waits(&mut d, 2, "SELECT name FROM customer WHERE id = 1"), [1]);
    assert_eq!(rows(&mut d, 2, "SELECT name FROM customer WHERE id = 2"), ["bob"]);
    // A scan of the table waits for any change to it.
    waits(&mut d, 2, "SELECT name FROM customer");
    // EXPLAIN ANALYZE runs the query, and its counts would show the change: it waits too.
    // A plain EXPLAIN reads no rows and doesn't.
    assert_eq!(waits(&mut d, 2, "EXPLAIN ANALYZE SELECT name FROM customer"), [1]);
    assert!(!rows(&mut d, 2, "EXPLAIN SELECT name FROM customer").is_empty());
    // A row deleted and not committed is still there for others: a read waits rather than miss it.
    ok(&mut d, 1, "DELETE FROM customer WHERE id = 3");
    assert_eq!(waits(&mut d, 2, "SELECT name FROM customer WHERE id = 3"), [1]);
    // So does a row put and not committed, though others don't find it yet.
    ok(&mut d, 1, "INSERT INTO customer (name, email) VALUES ('new', 'n@x')");
    assert_eq!(waits(&mut d, 2, "SELECT name FROM customer WHERE id = 4"), [1]);
    ok(&mut d, 1, "ROLLBACK");
    assert_eq!(rows(&mut d, 2, "SELECT name FROM customer ORDER BY id"), ["ann", "bob", "cy"]);
    // A transaction that has only read holds no one up.
    ok(&mut d, 2, "BEGIN");
    assert_eq!(rows(&mut d, 2, "SELECT COUNT(*) FROM orders o JOIN customer c ON c.id = o.customer_id").len(), 1);
    ok(&mut d, 1, "UPDATE customer SET name = 'ann3' WHERE id = 1");
    ok(&mut d, 1, "DELETE FROM orders WHERE id = 3");
    assert_eq!(d.open_transactions(), 1);
    ok(&mut d, 2, "COMMIT");
}

#[test]
fn rows_under_an_owner() {
    let mut d = shop();
    // What a read is found to meet: with this off it waits for it.
    d.set_past(false);
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "INSERT INTO orders (customer_id, total) VALUES (1, 99)");
    // Reading customer 1's orders waits; customer 2's don't.
    assert_eq!(waits(&mut d, 2, "SELECT total FROM orders WHERE customer_id = 1"), [1]);
    assert_eq!(rows(&mut d, 2, "SELECT total FROM orders WHERE customer_id = 2"), ["20"]);
    // Deleting customer 1 would take the new order with it: it waits.
    assert_eq!(waits(&mut d, 2, "DELETE FROM customer WHERE id = 1"), [1]);
    // Another order for customer 1 doesn't meet the first.
    ok(&mut d, 2, "INSERT INTO orders (customer_id, total) VALUES (1, 5)");
    ok(&mut d, 1, "COMMIT");
    assert_eq!(rows(&mut d, 2, "SELECT total FROM orders WHERE customer_id = 1 ORDER BY id"), ["10", "99", "5"]);
    // An owner deleted and not committed: adding under it waits.
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "DELETE FROM customer WHERE id = 3");
    assert_eq!(waits(&mut d, 2, "INSERT INTO orders (customer_id, total) VALUES (3, 1)"), [1]);
    // Moving an order under customer 3 waits too.
    assert_eq!(waits(&mut d, 2, "UPDATE orders SET customer_id = 3 WHERE id = 2"), [1]);
    ok(&mut d, 1, "ROLLBACK");
    ok(&mut d, 2, "INSERT INTO orders (customer_id, total) VALUES (3, 1)");
}

#[test]
fn answers_from_kept_totals_see_only_what_is_committed() {
    let mut d = shop();
    ok(&mut d, 0, "CREATE TOP LIST biggest ON customer BY SUM(orders.total)");
    let (by_owner, whole, top, many) = (
        "SELECT SUM(total), COUNT(*) FROM orders WHERE customer_id = 1",
        "SELECT COUNT(*), SUM(total) FROM orders",
        "SELECT customer_id, SUM(total) FROM orders GROUP BY customer_id ORDER BY SUM(total) DESC LIMIT 1",
        "SELECT orders_id, SUM(qty) FROM line WHERE customer_id = 1 GROUP BY orders_id",
    );
    for s in [by_owner, whole, top, many] {
        assert!(d.select_counting(s).unwrap().1 > 0, "answered from kept totals or the top list: {s}");
    }
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "INSERT INTO orders (customer_id, total) VALUES (1, 1000)");
    ok(&mut d, 1, "INSERT INTO line (orders_id, product_id, qty) VALUES (1, 3, 5)");
    // Others get the committed totals at once, without waiting; the
    // transaction itself sees its own changes.
    assert_eq!(rows(&mut d, 2, by_owner), ["10|1"]);
    assert_eq!(rows(&mut d, 1, by_owner), ["1010|2"]);
    assert_eq!(rows(&mut d, 2, whole), ["3|60"]);
    assert_eq!(rows(&mut d, 1, whole), ["4|1060"]);
    // A top list, and many places under one owner, wait instead.
    assert_eq!(waits(&mut d, 2, top), [1]);
    assert_eq!(waits(&mut d, 2, many), [1]);
    // A second transaction's changes are taken away for each reader.
    ok(&mut d, 3, "BEGIN");
    ok(&mut d, 3, "DELETE FROM orders WHERE id = 3");
    ok(&mut d, 3, "INSERT INTO orders (customer_id, total) VALUES (1, 7)");
    assert_eq!(rows(&mut d, 2, whole), ["3|60"]);
    assert_eq!(rows(&mut d, 1, whole), ["4|1060"]);
    assert_eq!(rows(&mut d, 3, whole), ["3|37"]);
    // A statement that fails inside a transaction leaves nothing behind.
    assert!(run(&mut d, 3, "INSERT INTO orders (customer_id, total) VALUES (2, 1), (99, 1)").is_err());
    assert_eq!(rows(&mut d, 2, whole), ["3|60"]);
    ok(&mut d, 1, "ROLLBACK");
    assert_eq!(rows(&mut d, 2, whole), ["3|60"]);
    assert_eq!(rows(&mut d, 3, whole), ["3|37"]);
    ok(&mut d, 3, "COMMIT");
    assert_eq!(rows(&mut d, 2, whole), ["3|37"]);
    assert_eq!(rows(&mut d, 2, by_owner), ["17|2"]);
    assert_eq!(rows(&mut d, 2, top), ["2|20"]);
    // A change in place.
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "UPDATE orders SET total = 5 WHERE id = 2");
    assert_eq!(rows(&mut d, 2, "SELECT SUM(total) FROM orders WHERE customer_id = 2"), ["20"]);
    assert_eq!(rows(&mut d, 1, "SELECT SUM(total) FROM orders WHERE customer_id = 2"), ["5"]);
    ok(&mut d, 1, "COMMIT");
    assert_eq!(rows(&mut d, 2, "SELECT SUM(total) FROM orders WHERE customer_id = 2"), ["5"]);
    d.check_kept().unwrap();
    // A place only another transaction's rows make: to others it isn't there.
    ok(&mut d, 0, "INSERT INTO customer (name, email) VALUES ('dan', 'd@x')");
    let grouped = "SELECT customer_id, COUNT(*), SUM(total) FROM orders WHERE customer_id = 4 GROUP BY customer_id";
    assert!(d.select_counting(grouped).unwrap().1 > 0, "answered from kept totals: {grouped}");
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "INSERT INTO orders (customer_id, total) VALUES (4, 9)");
    assert_eq!(rows(&mut d, 2, grouped), Vec::<String>::new());
    assert_eq!(rows(&mut d, 1, grouped), ["4|1|9"]);
    ok(&mut d, 1, "ROLLBACK");
    // An owner put and not committed: reading its totals waits.
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "INSERT INTO customer (name, email) VALUES ('new', 'n@x')");
    assert_eq!(waits(&mut d, 2, "SELECT COUNT(*) FROM orders WHERE customer_id = 5"), [1]);
    ok(&mut d, 1, "ROLLBACK");
}

#[test]
fn unique_values_are_held() {
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "INSERT INTO customer (name, email) VALUES ('dee', 'd@x')");
    // The same value from another connection waits, rather than be refused
    // for a row that may never be committed.
    assert_eq!(waits(&mut d, 2, "INSERT INTO customer (name, email) VALUES ('dee2', 'd@x')"), [1]);
    // A value given up and not committed is held too.
    ok(&mut d, 1, "UPDATE customer SET email = 'a2@x' WHERE id = 1");
    assert_eq!(waits(&mut d, 2, "INSERT INTO customer (name, email) VALUES ('ann2', 'a@x')"), [1]);
    // Other values don't wait.
    ok(&mut d, 2, "INSERT INTO customer (name, email) VALUES ('eve', 'e@x')");
    ok(&mut d, 1, "ROLLBACK");
    ok(&mut d, 2, "INSERT INTO customer (name, email) VALUES ('dee2', 'd@x')");
    let e = run(&mut d, 2, "INSERT INTO customer (name, email) VALUES ('ann2', 'a@x')").unwrap_err();
    assert!(matches!(e, Error::Key(1062, _)), "committed, the clash is a refusal, MySQL's duplicate entry: {e:?}");
}

#[test]
fn links_with_also_are_held() {
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "INSERT INTO line (orders_id, product_id) VALUES (3, 3)");
    // Product 3 has a link not yet committed: deleting it waits.
    assert_eq!(waits(&mut d, 2, "DELETE FROM product WHERE id = 3"), [1]);
    ok(&mut d, 1, "ROLLBACK");
    ok(&mut d, 2, "DELETE FROM product WHERE id = 3");
    // The other way: a product deleted and not committed can't be linked to yet.
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "DELETE FROM line WHERE id = 1");
    ok(&mut d, 1, "DELETE FROM product WHERE id = 1");
    assert_eq!(waits(&mut d, 2, "INSERT INTO line (orders_id, product_id) VALUES (3, 1)"), [1]);
    ok(&mut d, 1, "ROLLBACK");
    ok(&mut d, 2, "INSERT INTO line (orders_id, product_id) VALUES (3, 1)");
    // A line deleted and not committed still links to its product.
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "DELETE FROM line WHERE id = 2");
    assert_eq!(waits(&mut d, 2, "DELETE FROM product WHERE id = 2"), [1]);
    ok(&mut d, 1, "ROLLBACK");
    assert!(run(&mut d, 2, "DELETE FROM product WHERE id = 2").is_err(), "the line is back: product 2 can't go");
}

#[test]
fn checks_on_totals_see_no_one_elses_uncommitted_rows() {
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "INSERT INTO entry (account_id, amount) VALUES (1, -60)");
    // Both would pass alone; together the total would be -20. The second waits.
    assert_eq!(waits(&mut d, 2, "INSERT INTO entry (account_id, amount) VALUES (1, -60)"), [1]);
    // Another account's total is another place.
    ok(&mut d, 2, "INSERT INTO entry (account_id, amount) VALUES (2, -60)");
    ok(&mut d, 1, "COMMIT");
    let e = run(&mut d, 2, "INSERT INTO entry (account_id, amount) VALUES (1, -60)").unwrap_err();
    assert!(e.to_string().contains("no_overdraft"), "{e}");
    assert_eq!(rows(&mut d, 0, "SELECT SUM(amount) FROM entry WHERE account_id = 1"), ["40"]);
}

#[test]
fn select_for_update_holds_what_it_read() {
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    d.run_as(1, st("SELECT name FROM customer WHERE id = 1"), true).unwrap();
    assert_eq!(waits(&mut d, 2, "UPDATE customer SET name = 'x' WHERE id = 1"), [1]);
    ok(&mut d, 2, "UPDATE customer SET name = 'y' WHERE id = 2");
    // Plain reads of it don't wait: nothing was changed.
    assert_eq!(rows(&mut d, 2, "SELECT name FROM customer WHERE id = 1"), ["ann"]);
    // All the rows under one owner.
    d.run_as(1, st("SELECT total FROM orders WHERE customer_id = 3"), true).unwrap();
    assert_eq!(waits(&mut d, 2, "INSERT INTO orders (customer_id, total) VALUES (3, 1)"), [1]);
    ok(&mut d, 2, "INSERT INTO orders (customer_id, total) VALUES (2, 1)");
    ok(&mut d, 1, "COMMIT");
    ok(&mut d, 2, "UPDATE customer SET name = 'x' WHERE id = 1");
    // Outside a transaction, it holds nothing after the statement.
    d.run_as(3, st("SELECT name FROM customer WHERE id = 1"), true).unwrap();
    ok(&mut d, 2, "UPDATE customer SET name = 'z' WHERE id = 1");
}

#[test]
fn two_transactions_waiting_for_each_other_is_a_deadlock() {
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 2, "BEGIN");
    ok(&mut d, 1, "UPDATE customer SET name = 'a1' WHERE id = 1");
    ok(&mut d, 2, "UPDATE customer SET name = 'b2' WHERE id = 2");
    ok(&mut d, 2, "INSERT INTO orders (customer_id, total) VALUES (2, 77)");
    assert_eq!(waits(&mut d, 1, "UPDATE customer SET name = 'b1' WHERE id = 2"), [2]);
    // Connection 2 now waiting for 1 would wait for ever.
    match run(&mut d, 2, "UPDATE customer SET name = 'a2' WHERE id = 1") {
        Err(Error::Deadlock) => {}
        other => panic!("expected a deadlock, got {other:?}"),
    }
    assert!(!d.in_transaction_of(2), "the transaction is rolled back");
    assert_eq!(rows(&mut d, 1, "SELECT COUNT(*) FROM orders WHERE total = 77"), ["0"]);
    ok(&mut d, 1, "UPDATE customer SET name = 'b1' WHERE id = 2");
    ok(&mut d, 1, "COMMIT");
    assert_eq!(rows(&mut d, 0, "SELECT name FROM customer WHERE id <= 2 ORDER BY id"), ["a1", "b1"]);
    // Three in a ring.
    for c in 1..=3 {
        ok(&mut d, c, "BEGIN");
        ok(&mut d, c, &format!("UPDATE orders SET total = {c} WHERE id = {c}"));
    }
    waits(&mut d, 1, "UPDATE orders SET total = 0 WHERE id = 2");
    waits(&mut d, 2, "UPDATE orders SET total = 0 WHERE id = 3");
    assert!(matches!(run(&mut d, 3, "UPDATE orders SET total = 0 WHERE id = 1"), Err(Error::Deadlock)));
    // A wait that ended isn't counted: 2 waited for 3, which has gone.
    ok(&mut d, 2, "UPDATE orders SET total = 0 WHERE id = 3");
    ok(&mut d, 2, "COMMIT");
    ok(&mut d, 1, "UPDATE orders SET total = 0 WHERE id = 2");
    ok(&mut d, 1, "COMMIT");
}

#[test]
fn a_wait_on_a_transaction_that_ended_isnt_a_deadlock_later() {
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 2, "BEGIN");
    ok(&mut d, 1, "UPDATE customer SET name = 'a' WHERE id = 1");
    ok(&mut d, 2, "UPDATE customer SET name = 'b' WHERE id = 2");
    // 1 waits for 2, and doesn't try again before 2 starts over.
    assert_eq!(waits(&mut d, 1, "UPDATE customer SET name = 'a' WHERE id = 2"), [2]);
    ok(&mut d, 2, "COMMIT");
    ok(&mut d, 2, "BEGIN");
    // 2 waiting for 1 now is a wait, not a deadlock: 1 no longer waits for 2.
    assert_eq!(waits(&mut d, 2, "UPDATE customer SET name = 'b' WHERE id = 1"), [1]);
    ok(&mut d, 1, "COMMIT");
    ok(&mut d, 2, "UPDATE customer SET name = 'b' WHERE id = 1");
    ok(&mut d, 2, "COMMIT");
}

#[test]
fn a_wait_given_up_isnt_a_deadlock_later() {
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 2, "BEGIN");
    ok(&mut d, 1, "UPDATE customer SET name = 'a' WHERE id = 1");
    ok(&mut d, 2, "UPDATE customer SET name = 'b' WHERE id = 2");
    waits(&mut d, 1, "UPDATE customer SET name = 'a' WHERE id = 2");
    // Connection 1 gives up (the server's lock_wait), then does something else.
    d.stop_waiting(1);
    waits(&mut d, 2, "UPDATE customer SET name = 'b' WHERE id = 1");
}

#[test]
fn ids_are_given_back_only_if_no_one_took_a_later_one() {
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    let id = |o: Output| match o {
        Output::Done { last_id: Some(i), .. } => i,
        o => panic!("{o:?}"),
    };
    assert_eq!(id(ok(&mut d, 1, "INSERT INTO product (name) VALUES ('a')")), 4);
    assert_eq!(id(ok(&mut d, 2, "INSERT INTO product (name) VALUES ('b')")), 5);
    ok(&mut d, 1, "ROLLBACK");
    // 4 can't be given again without the next one clashing with 5's row.
    assert_eq!(id(ok(&mut d, 3, "INSERT INTO product (name) VALUES ('c')")), 6);
    // Alone, a rollback gives its ids back.
    ok(&mut d, 1, "BEGIN");
    assert_eq!(id(ok(&mut d, 1, "INSERT INTO product (name) VALUES ('d')")), 7);
    ok(&mut d, 1, "ROLLBACK");
    assert_eq!(id(ok(&mut d, 1, "INSERT INTO product (name) VALUES ('d')")), 7);
    // A blocked statement gives its ids back.
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "UPDATE product SET name = 'held' WHERE id = 1");
    waits(&mut d, 2, "INSERT INTO line (orders_id, product_id) VALUES (1, 1)");
    assert_eq!(id(ok(&mut d, 2, "INSERT INTO line (orders_id, product_id) VALUES (1, 2)")), 3);
    ok(&mut d, 1, "COMMIT");
}

#[test]
fn a_checkpoint_waits_for_every_open_transaction() {
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "UPDATE customer SET name = 'x' WHERE id = 1");
    assert_eq!(waits(&mut d, 2, "CHECKPOINT"), [1]);
    ok(&mut d, 1, "COMMIT");
    // With no transaction open it runs (this database keeps no pages, so it's refused for that).
    let e = run(&mut d, 2, "CHECKPOINT").unwrap_err();
    assert!(e.to_string().contains("keeps no pages"), "{e}");
}

#[test]
fn a_change_to_a_table_definition_holds_everything() {
    let mut d = shop();
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "CREATE TABLE note (body TEXT)");
    waits(&mut d, 2, "SELECT name FROM customer WHERE id = 1");
    waits(&mut d, 2, "INSERT INTO product (name) VALUES ('x')");
    // Even what only reads the catalogue: the new table isn't committed.
    waits(&mut d, 2, "SHOW TABLES");
    waits(&mut d, 2, "DESCRIBE note");
    waits(&mut d, 2, "SELECT 1");
    ok(&mut d, 1, "ROLLBACK");
    ok(&mut d, 2, "INSERT INTO product (name) VALUES ('x')");
    // And waits for any transaction that holds anything.
    ok(&mut d, 2, "BEGIN");
    ok(&mut d, 2, "UPDATE product SET name = 'y' WHERE id = 1");
    assert_eq!(waits(&mut d, 1, "CREATE INDEX by_name ON product (name)"), [2]);
    assert!(d.index_defs("product").is_empty(), "nothing changed");
    ok(&mut d, 2, "COMMIT");
    ok(&mut d, 1, "CREATE INDEX by_name ON product (name)");
    // A definition change refused only because of rows not yet committed
    // waits, rather than be refused for rows that may never be.
    ok(&mut d, 2, "BEGIN");
    ok(&mut d, 2, "UPDATE product SET name = 'y' WHERE id = 2");
    assert_eq!(waits(&mut d, 1, "CREATE UNIQUE INDEX one_name ON product (name)"), [2]);
    ok(&mut d, 2, "ROLLBACK");
    ok(&mut d, 1, "CREATE UNIQUE INDEX one_name ON product (name)");
}

// ---- Random: many connections, then the log replayed -----------------------------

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

fn everything(d: &mut Db) -> Vec<Vec<String>> {
    [
        "SELECT id, name, email FROM customer ORDER BY id",
        "SELECT id, customer_id, total FROM orders ORDER BY id",
        "SELECT id, name FROM product ORDER BY id",
        "SELECT id, orders_id, product_id, qty FROM line ORDER BY id",
        "SELECT id, account_id, amount FROM entry ORDER BY id",
        "SELECT account_id, SUM(amount) FROM entry GROUP BY account_id ORDER BY account_id",
    ]
    .iter()
    .map(|s| rows(d, 0, s))
    .collect()
}

/// Connections run random statements side by side, each blocked one tried
/// again later. Replaying the log in commit order gives the same rows, the
/// kept totals agree with the rows, and no total a CHECK watches is broken.
#[test]
fn random_writers_then_the_log_replayed() {
    let (mut blocked, mut deadlocks, mut commits, mut ran, mut compared) = (0u64, 0u64, 0u64, 0u64, 0u64);
    for seed in 1..=12u64 {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut d = shop_on(Db::open_on(Box::new(Mem::default())).unwrap().0);
        let conns = 5u64;
        // A statement waiting to be tried again, for each connection.
        let mut pending: Vec<Option<String>> = vec![None; conns as usize + 1];
        for _ in 0..1500 {
            let c = 1 + r.below(conns);
            let s = match pending[c as usize].take() {
                Some(s) => s,
                None => {
                    let (cu, o, p, a) = (1 + r.below(6), 1 + r.below(12), 1 + r.below(5), 1 + r.below(3));
                    // Transactions long enough to wait for one another.
                    match r.below(16) {
                        0 | 1 => "BEGIN".into(),
                        2 if r.below(3) == 0 => "ROLLBACK".into(),
                        2 | 3 if r.below(2) == 0 => "COMMIT".into(),
                        2 | 3 => format!("UPDATE product SET name = 'q' WHERE id = {p}"),
                        4 => format!("INSERT INTO customer (name, email) VALUES ('n', '{}@x')", r.below(20)),
                        5 => format!("INSERT INTO orders (customer_id, total) VALUES ({cu}, {})", r.below(100)),
                        6 => format!("INSERT INTO line (orders_id, product_id, qty) VALUES ({o}, {p}, {})", 1 + r.below(5)),
                        7 => format!("UPDATE orders SET total = total + 1 WHERE id = {o}"),
                        8 => format!("UPDATE orders SET customer_id = {cu} WHERE id = {o}"),
                        9 => format!("DELETE FROM line WHERE id = {}", 1 + r.below(20)),
                        10 => format!("DELETE FROM {} WHERE id = {}", ["orders", "customer", "product"][r.below(3) as usize], 1 + r.below(8)),
                        11 => format!("INSERT INTO entry (account_id, amount) VALUES ({a}, {})", r.below(80) as i64 - 50),
                        12 => format!("UPDATE customer SET email = '{}@x' WHERE id = {cu}", r.below(20)),
                        13 => format!("SELECT total FROM orders WHERE customer_id = {cu}"),
                        14 => format!("INSERT INTO product (name) VALUES ('p{}')", r.below(9)),
                        _ => [
                            format!("SELECT SUM(amount), COUNT(*) FROM entry WHERE account_id = {a}"),
                            format!("SELECT SUM(total), COUNT(*) FROM orders WHERE customer_id = {cu}"),
                            "SELECT SUM(total), COUNT(*) FROM orders".to_string(),
                            format!("SELECT SUM(qty), COUNT(*) FROM line WHERE orders_id = {o}"),
                        ][r.below(4) as usize].clone(),
                    }
                }
            };
            ran += 1;
            match run(&mut d, c, &s) {
                Err(Error::Blocked(on)) => {
                    assert!(!on.contains(&c), "a connection never waits for itself");
                    blocked += 1;
                    // Tried again later, or given up now and then.
                    if r.below(4) != 0 {
                        pending[c as usize] = Some(s);
                    } else {
                        d.stop_waiting(c);
                    }
                }
                Err(Error::Deadlock) => {
                    deadlocks += 1;
                    assert!(!d.in_transaction_of(c));
                }
                Ok(_) if s == "COMMIT" => commits += 1,
                // A total from kept totals, taken without waiting, must be what
                // reading the rows gives this connection, when that doesn't wait.
                Ok(Output::Rows { rows: from_kept, .. }) if s.contains("SUM(") => {
                    d.set_kept(false);
                    let from_rows = run(&mut d, c, &s);
                    d.set_kept(true);
                    match from_rows {
                        Ok(Output::Rows { rows, .. }) => {
                            assert_eq!(rows, from_kept, "seed {seed}: connection {c}: {s}");
                            compared += 1;
                        }
                        Err(Error::Blocked(_)) => d.stop_waiting(c),
                        Err(Error::Deadlock) => deadlocks += 1,
                        other => panic!("seed {seed}: {s}: {other:?}"),
                    }
                }
                _ => {}
            }
        }
        for c in 1..=conns {
            ok(&mut d, c, "COMMIT");
        }
        d.check_kept().unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        let live = everything(&mut d);
        for (a, s) in rows(&mut d, 0, "SELECT account_id, SUM(amount) FROM entry GROUP BY account_id").iter().zip(0..) {
            let total: i64 = a.split('|').nth(1).unwrap().parse().unwrap();
            assert!(total >= 0, "seed {seed}: account {s}: {a}");
        }
        let m = d.into_medium().unwrap();
        let (mut again, _) = Db::open_on(m).unwrap_or_else(|e| panic!("seed {seed}: the log doesn't replay: {e}"));
        assert_eq!(everything(&mut again), live, "seed {seed}: replaying the log gives other rows");
        again.check_kept().unwrap();
    }
    println!("{ran} statements, {blocked} blocked, {deadlocks} deadlocks, {commits} commits, {compared} totals compared with the rows");
    assert!(blocked > 500 && deadlocks > 10 && commits > 500 && compared > 300, "{blocked} {deadlocks} {commits} {compared}");
}

// ---- Pages and restarts ----------------------------------------------------------

struct Dir(std::path::PathBuf);
impl Dir {
    fn new(name: &str) -> Dir {
        let p = std::env::temp_dir().join(format!("beenga-writers-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_paged(dir: &Dir, every: u64) -> Db {
    use beenga_engine::db::Paging;
    use beenga_engine::log::Disk;
    let pages = dir.0.join("db.pages");
    let log = dir.0.join("db.log");
    let p = Paging { path: pages.clone(), cache: 1 << 20, every, ..Paging::new(pages) };
    Db::open_paged(p, |_| Ok(Box::new(Disk::open(&log, beenga_engine::Flush::Never)?))).unwrap().0
}

/// An automatic checkpoint never writes another connection's uncommitted
/// rows to the page file, and a database dropped with transactions open
/// (a crash) comes back with exactly what was committed.
#[test]
fn checkpoints_and_restarts_keep_only_what_was_committed() {
    let dir = Dir::new("restart");
    let mut d = shop_on(open_paged(&dir, 1));
    assert_eq!(d.changed(), 0, "every commit checkpoints at once here");
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "INSERT INTO product (name) VALUES ('never committed')");
    ok(&mut d, 1, "UPDATE customer SET name = 'never' WHERE id = 1");
    ok(&mut d, 2, "INSERT INTO product (name) VALUES ('committed')");
    assert!(d.changed() > 0, "the commit didn't checkpoint: a transaction is open elsewhere");
    assert!(d.page_note().is_none(), "no checkpoint was tried, so none failed: {:?}", d.page_note());
    ok(&mut d, 3, "BEGIN");
    ok(&mut d, 3, "UPDATE customer SET name = 'bob3' WHERE id = 2");
    ok(&mut d, 3, "COMMIT");
    drop(d); // connection 1's transaction is still open
    let mut d = open_paged(&dir, 1);
    assert!(d.replayed() >= 2, "the commits after the last checkpoint come from the log: {}", d.replayed());
    assert_eq!(rows(&mut d, 0, "SELECT name FROM product ORDER BY id"), ["pen", "ink", "pad", "committed"]);
    assert_eq!(rows(&mut d, 0, "SELECT name FROM customer WHERE id <= 2 ORDER BY id"), ["ann", "bob3"]);
    d.check_kept().unwrap();
    // Once the last open transaction ends, the next commit checkpoints.
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "INSERT INTO product (name) VALUES ('later')");
    ok(&mut d, 2, "INSERT INTO product (name) VALUES ('meanwhile')");
    assert!(d.changed() > 0);
    ok(&mut d, 1, "COMMIT");
    assert_eq!(d.changed(), 0, "checkpointed when the last transaction committed");
    drop(d);
    let mut d = open_paged(&dir, 1);
    assert_eq!(d.replayed(), 0);
    assert_eq!(rows(&mut d, 0, "SELECT name FROM product WHERE id > 5 ORDER BY id"), ["later", "meanwhile"]);
}

/// Other transactions' changes to a total that no longer fits in 128 bits
/// can't be taken away: the read waits rather than give a wrong total.
#[test]
fn a_total_that_cant_be_taken_away_waits() {
    let mut d = shop();
    ok(&mut d, 0, "CREATE TABLE big IN account (v DECIMAL(38,0))");
    let x = "99999999999999999999999999999999999999";
    let sum = "SELECT SUM(v), COUNT(*) FROM big WHERE account_id = 1";
    ok(&mut d, 0, &format!("INSERT INTO big (account_id, v) VALUES (1, -{x})"));
    assert!(d.select_counting(sum).unwrap().1 > 0, "answered from kept totals");
    let committed = vec![format!("-{x}|1")];
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, &format!("INSERT INTO big (account_id, v) VALUES (1, {x})"));
    assert_eq!(rows(&mut d, 3, sum), committed, "one change, taken away");
    ok(&mut d, 1, &format!("INSERT INTO big (account_id, v) VALUES (1, {x})"));
    // Connection 1's changes add up past 128 bits; the kept total (-x + 2x) doesn't.
    assert_eq!(waits(&mut d, 3, sum), [1]);
    assert_eq!(rows(&mut d, 1, sum), [format!("{x}|3")], "its own changes, from the kept total as it is");
    ok(&mut d, 1, "ROLLBACK");
    assert_eq!(rows(&mut d, 3, sum), committed);
    d.check_kept().unwrap();
}

/// Every kind of change to a value in place, not committed, is taken away
/// from others' totals: to and from NULL, up, down, and more than one column.
#[test]
fn a_row_changed_in_place_is_taken_away_from_others_totals() {
    let mut d = Db::in_memory();
    for s in [
        "CREATE TABLE team (name TEXT)",
        "CREATE TABLE m IN team (a INT, b INT, t TEXT)",
        "INSERT INTO team (name) VALUES ('x')",
        "INSERT INTO m (team_id, a, b, t) VALUES (1, 5, NULL, 'p'), (1, 7, 2, NULL)",
    ] {
        ok(&mut d, 0, s);
    }
    let look = "SELECT SUM(a), COUNT(a), SUM(b), COUNT(b), COUNT(t), COUNT(*) FROM m WHERE team_id = 1";
    for (set, id, own) in [("a = a + 3", 1, "15|2|2|1|1|2"), ("a = NULL, b = 9", 1, "7|1|11|2|1|2"), ("b = NULL, t = 'q'", 2, "12|2|NULL|0|2|2"), ("t = NULL", 1, "12|2|2|1|0|2"), ("a = a - 100, b = b + 1", 2, "-88|2|3|1|1|2")] {
        ok(&mut d, 1, "BEGIN");
        ok(&mut d, 1, &format!("UPDATE m SET {set} WHERE id = {id}"));
        assert_eq!(rows(&mut d, 1, look), [own], "{set}: its own");
        assert_eq!(rows(&mut d, 2, look), ["12|2|2|1|1|2"], "{set}: what is committed");
        ok(&mut d, 1, "ROLLBACK");
        assert_eq!(rows(&mut d, 1, look), ["12|2|2|1|1|2"], "{set}: rolled back");
        d.check_kept().unwrap();
    }
}

fn members() -> Db {
    let mut d = Db::in_memory();
    for s in [
        "CREATE TABLE member (uid VARCHAR(8) NOT NULL, sid VARCHAR(8), pts INT, grp VARCHAR(8), UNIQUE KEY by_uid (uid), KEY by_sid (sid))",
        "CREATE TABLE team (grp VARCHAR(8), city VARCHAR(8))",
        "INSERT INTO member (uid, sid, pts, grp) VALUES ('u1','s1',10,'g1'), ('u2','s2',20,'g1'), ('u3','s3',30,'g2'), ('u4','s4',40,'g2'), ('u5','s5',50,'g3'), ('u6','s2',60,'g3')",
        "INSERT INTO team (grp, city) VALUES ('g1', 'pune'), ('g2', 'agra'), ('g3', 'pune')",
    ] {
        ok(&mut d, 0, s);
    }
    d
}

/// A read through an index, or of a whole table, waits for another
/// transaction's row only if the row passes the read's own conditions, as it
/// was committed or as it is now. When it doesn't wait, what it gives (or the
/// table it leaves) is the same whether the other transaction commits or not.
#[test]
fn a_read_waits_only_for_a_row_that_passes_its_conditions() {
    // What the other transaction does, and the row it does it to.
    let writes: [(&str, u64); 10] = [
        ("UPDATE member SET pts = pts + 100 WHERE id = 1", 1),
        ("UPDATE member SET grp = 'g1' WHERE id = 4", 4),
        ("UPDATE member SET grp = 'g9' WHERE id = 1", 1),
        ("UPDATE member SET sid = 's2' WHERE id = 5", 5),
        ("INSERT INTO member (uid, sid, pts, grp) VALUES ('u7', 's2', 70, 'g1')", 7),
        ("INSERT INTO member (uid, sid, pts, grp) VALUES ('u8', 's0', 5, 'g2')", 7),
        ("DELETE FROM member WHERE id = 2", 2),
        ("DELETE FROM member WHERE id = 6", 6),
        ("UPDATE member SET uid = 'u3x' WHERE id = 3", 3),
        ("UPDATE member SET pts = 1 WHERE id = 5", 5),
    ];
    // Statements of the second connection, and the conditions each puts on a member row.
    let reads: [(&str, &str); 11] = [
        ("SELECT id, pts FROM member WHERE grp = 'g1' ORDER BY id", "grp = 'g1'"),
        ("SELECT id, pts FROM member WHERE sid = 's2' ORDER BY id", "sid = 's2'"),
        ("SELECT id FROM member WHERE uid = 'u3'", "uid = 'u3'"),
        ("SELECT id FROM member WHERE sid >= 's4' ORDER BY id", "sid >= 's4'"),
        ("SELECT id FROM member WHERE pts > 25 AND grp <> 'g2' ORDER BY id", "pts > 25 AND grp <> 'g2'"),
        ("SELECT COUNT(*), SUM(pts) FROM member WHERE grp = 'g3'", "grp = 'g3'"),
        ("SELECT m.id, t.city FROM member m JOIN team t ON t.grp = m.grp WHERE m.sid = 's1' ORDER BY m.id", "sid = 's1'"),
        ("UPDATE member SET pts = pts + 1 WHERE grp = 'g1'", "grp = 'g1'"),
        ("UPDATE member SET pts = pts + 1 WHERE sid = 's2'", "sid = 's2'"),
        ("DELETE FROM member WHERE uid = 'u3'", "uid = 'u3'"),
        ("DELETE FROM member WHERE grp = 'g3' AND pts >= 60", "grp = 'g3' AND pts >= 60"),
    ];
    let table = |d: &mut Db| rows(d, 0, "SELECT id, uid, sid, pts, grp FROM member ORDER BY id");
    let (mut waited, mut went) = (0, 0);
    for (w, id) in writes {
        for (r, cond) in reads {
            let at = format!("{w}  /  {r}");
            let passes = |d: &mut Db, c: u64| rows(d, c, &format!("SELECT COUNT(*) FROM member WHERE ({cond}) AND id = {id}"))[0] != "0";
            let mut d = members();
            d.set_past(false);
            let before = passes(&mut d, 0);
            ok(&mut d, 1, "BEGIN");
            ok(&mut d, 1, w);
            let after = passes(&mut d, 1);
            let got = run(&mut d, 2, r);
            if before || after {
                assert!(matches!(got, Err(Error::Blocked(ref on)) if on == &[1]), "{at}: the row passes ({before}, {after}), so it waits; got {got:?}");
                waited += 1;
                continue;
            }
            went += 1;
            let got = got.unwrap_or_else(|e| panic!("{at}: the row passes neither way, so it goes on; got {e}"));
            let reading = r.starts_with("SELECT");
            // The other transaction is taken back.
            ok(&mut d, 1, "ROLLBACK");
            let mut alone = members();
            alone.set_past(false);
            let want = ok(&mut alone, 2, r);
            if reading {
                assert_eq!(got.rows(), want.rows(), "{at}: taken back");
            }
            assert_eq!(table(&mut d), table(&mut alone), "{at}: taken back, the table");
            // And the same again, with the other transaction committed.
            let mut d = members();
            d.set_past(false);
            ok(&mut d, 1, "BEGIN");
            ok(&mut d, 1, w);
            let got = ok(&mut d, 2, r);
            ok(&mut d, 1, "COMMIT");
            let mut serial = members();
            serial.set_past(false);
            ok(&mut serial, 1, w);
            let want = ok(&mut serial, 2, r);
            if reading {
                assert_eq!(got.rows(), want.rows(), "{at}: committed");
            }
            assert_eq!(table(&mut d), table(&mut serial), "{at}: committed, the table");
        }
    }
    assert_eq!((waited, went), (35, 75), "both happen, and often");
}

/// Where the conditions can't be asked of a row again, or the read is kept
/// (FOR UPDATE), the whole table is what was read.
#[test]
fn reads_that_still_wait_for_any_change_to_the_table() {
    let mut d = members();
    // What a read is found to meet: with this off it waits for it.
    d.set_past(false);
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "UPDATE member SET pts = 11 WHERE id = 1");
    // No condition on the table itself: a join that looks each row up, a read of everything.
    assert_eq!(waits(&mut d, 2, "SELECT t.city, m.id FROM team t JOIN member m ON m.sid = t.grp"), [1]);
    assert_eq!(waits(&mut d, 2, "SELECT COUNT(*) FROM member WHERE pts + 0 >= 0"), [1], "the changed row passes");
    assert_eq!(waits(&mut d, 2, "SELECT id FROM member"), [1]);
    // A condition that isn't the same each time it is asked.
    assert_eq!(waits(&mut d, 2, "SELECT id FROM member WHERE grp = 'g2' AND CONCAT(grp, NOW()) <> ''"), [1]);
    assert_eq!(waits(&mut d, 2, "SELECT id FROM member WHERE grp = 'g2' AND pts + RAND() >= 0"), [1]);
    // The same without those: it goes on. So does a condition that reads no
    // column, and one with a query of its own, which notes its own read.
    assert_eq!(rows(&mut d, 2, "SELECT id FROM member WHERE grp = 'g2' ORDER BY id"), ["3", "4"]);
    assert_eq!(rows(&mut d, 2, "SELECT id FROM member WHERE grp = 'g2' AND NOW() > '2000-01-01' ORDER BY id"), ["3", "4"]);
    assert_eq!(rows(&mut d, 2, "SELECT id FROM member WHERE grp = 'g2' AND pts > (SELECT MIN(pts) FROM member WHERE grp = 'g2')"), ["4"]);
    // That inner query waits when its own conditions meet the changed row.
    assert_eq!(waits(&mut d, 2, "SELECT id FROM member WHERE grp = 'g2' AND pts > (SELECT MIN(pts) FROM member WHERE grp = 'g1')"), [1]);
    ok(&mut d, 1, "ROLLBACK");
    // FOR UPDATE keeps what it read: no row can come into it, whatever its values.
    ok(&mut d, 2, "BEGIN");
    assert_eq!(d.run_as(2, st("SELECT id FROM member WHERE grp = 'g1' ORDER BY id"), true).unwrap().rows().len(), 2);
    assert_eq!(waits(&mut d, 3, "INSERT INTO member (uid, sid, pts, grp) VALUES ('u9', 's9', 9, 'g2')"), [2]);
    assert_eq!(waits(&mut d, 3, "UPDATE member SET pts = 0 WHERE id = 5"), [2]);
    ok(&mut d, 2, "COMMIT");
    ok(&mut d, 3, "UPDATE member SET pts = 0 WHERE id = 5");
}

/// Those waiting try again when a transaction that held something ends, and only then.
#[test]
fn only_a_transaction_that_held_something_counts_as_ended() {
    let mut d = members();
    let n = d.ends();
    ok(&mut d, 1, "UPDATE member SET pts = 11 WHERE id = 1");
    ok(&mut d, 1, "SELECT id FROM member");
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "SELECT id FROM member");
    ok(&mut d, 1, "COMMIT");
    assert_eq!(d.ends(), n, "statements on their own, and a transaction that only read");
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "UPDATE member SET pts = 12 WHERE id = 1");
    assert_eq!(d.ends(), n);
    ok(&mut d, 1, "COMMIT");
    assert_eq!(d.ends(), n + 1, "a commit of changes");
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "DELETE FROM member WHERE id = 6");
    ok(&mut d, 1, "ROLLBACK");
    assert_eq!(d.ends(), n + 2, "a rollback of changes");
    ok(&mut d, 1, "BEGIN");
    d.run_as(1, st("SELECT id FROM member WHERE id = 2"), true).unwrap();
    ok(&mut d, 1, "COMMIT");
    assert_eq!(d.ends(), n + 3, "a transaction that held what it read");
    // A deadlock's loser is taken back: that ends it.
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 2, "BEGIN");
    ok(&mut d, 1, "UPDATE member SET pts = 1 WHERE id = 1");
    ok(&mut d, 2, "UPDATE member SET pts = 2 WHERE id = 2");
    assert_eq!(waits(&mut d, 1, "UPDATE member SET pts = 1 WHERE id = 2"), [2]);
    assert!(matches!(run(&mut d, 2, "UPDATE member SET pts = 2 WHERE id = 1"), Err(Error::Deadlock)));
    assert_eq!(d.ends(), n + 4);
}

/// A join with a few rows on its left reads the other table with each left
/// row's value as a condition: it waits for a changed row there only if the
/// row has that value.
#[test]
fn a_join_with_few_left_rows_waits_only_for_rows_it_joins() {
    let mut d = members();
    // What a read is found to meet: with this off it waits for it.
    d.set_past(false);
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "UPDATE team SET city = 'goa' WHERE grp = 'g2'");
    // Member u1 is in g1: the changed team row isn't one it joins.
    assert_eq!(rows(&mut d, 2, "SELECT m.uid, t.city FROM member m JOIN team t ON t.grp = m.grp WHERE m.uid = 'u1'"), ["u1|pune"]);
    // Member u3 is in g2.
    assert_eq!(waits(&mut d, 2, "SELECT m.uid, t.city FROM member m JOIN team t ON t.grp = m.grp WHERE m.uid = 'u3'"), [1]);
    // A team row moved to g1 and not committed: u1's join waits for it.
    ok(&mut d, 1, "ROLLBACK");
    ok(&mut d, 1, "BEGIN");
    ok(&mut d, 1, "UPDATE team SET grp = 'g1' WHERE grp = 'g3'");
    assert_eq!(waits(&mut d, 2, "SELECT m.uid, t.city FROM member m JOIN team t ON t.grp = m.grp WHERE m.uid = 'u1'"), [1]);
    // And one moved away from g3, where u5 is: the row as it was committed still joins.
    assert_eq!(waits(&mut d, 2, "SELECT m.uid, t.city FROM member m JOIN team t ON t.grp = m.grp WHERE m.uid = 'u5'"), [1]);
    assert_eq!(rows(&mut d, 2, "SELECT m.uid, t.city FROM member m JOIN team t ON t.grp = m.grp WHERE m.uid = 'u3'"), ["u3|agra"]);
    ok(&mut d, 1, "COMMIT");
    assert_eq!(rows(&mut d, 2, "SELECT m.uid, t.city FROM member m JOIN team t ON t.grp = m.grp WHERE m.uid = 'u1' ORDER BY t.id"), ["u1|pune", "u1|pune"]);
}
