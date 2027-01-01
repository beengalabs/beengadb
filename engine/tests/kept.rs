//! Kept totals and top lists. Every answer from kept totals must be
//! the answer reading the rows gives.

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

fn show(rows: &[Vec<Value>]) -> Vec<String> {
    rows.iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect()
}

fn q(db: &mut Db, s: &str) -> Vec<String> {
    show(ok(db, s).rows())
}

/// The rows, and whether kept totals answered any part.
fn kq(db: &Db, s: &str) -> (Vec<String>, bool) {
    let (rows, n) = db.select_counting(s).unwrap_or_else(|e| panic!("{s}: {e}"));
    (show(&rows), n > 0)
}

fn explain(db: &mut Db, s: &str) -> String {
    q(db, &format!("EXPLAIN {s}")).join("\n")
}

fn reopen(db: Db) -> Db {
    let m = db.into_medium().unwrap();
    Db::open_on(m).unwrap().0
}

fn shop() -> Db {
    let mut d = db();
    d.execute_all(
        "CREATE TABLE region (name TEXT);
         CREATE TABLE customer IN region (name TEXT NOT NULL);
         CREATE TABLE orders IN customer (note TEXT);
         CREATE TABLE line IN orders (qty INT, price DECIMAL(10,2), w DOUBLE, tag TEXT);
         INSERT INTO region (name) VALUES ('north'), ('south');
         INSERT INTO customer (region_id, name) VALUES (1, 'ann'), (1, 'bob'), (2, 'cat'), (2, 'dan');
         INSERT INTO orders (customer_id, note) VALUES (1, 'a1'), (1, 'a2'), (2, 'b1'), (3, 'c1');
         INSERT INTO line (orders_id, qty, price, w, tag) VALUES
           (1, 2, 1.50, 0.5, 'x'), (1, 3, NULL, NULL, NULL), (2, 10, 4.25, 1.0, 'y'),
           (3, NULL, 2.00, 2.0, 'z'), (3, 7, 0.10, NULL, 'x'), (4, -4, 9.99, 3.0, NULL);",
    )
    .unwrap();
    d
}

#[test]
fn totals_by_hand() {
    let d = shop();
    // Whole table: 6 rows, 5 quantities summing to 18, 5 prices summing to 17.84.
    let s = "SELECT COUNT(*), COUNT(qty), SUM(qty), AVG(qty), SUM(price), AVG(price), COUNT(tag) FROM line";
    assert_eq!(kq(&d, s), (vec!["6|5|18|3.6000|17.84|3.568000|4".to_string()], true));
    // One customer: ann owns orders 1 and 2.
    assert_eq!(kq(&d, "SELECT COUNT(*), SUM(qty), SUM(price) FROM line WHERE customer_id = 1"), (vec!["3|15|5.75".to_string()], true));
    // One order; and the same order named with its customer and region.
    assert_eq!(kq(&d, "SELECT SUM(qty) FROM line WHERE orders_id = 3"), (vec!["7".to_string()], true));
    assert_eq!(kq(&d, "SELECT SUM(qty) FROM line WHERE region_id = 1 AND customer_id = 2 AND orders_id = 3"), (vec!["7".to_string()], true));
    // A region: north has ann and bob.
    assert_eq!(kq(&d, "SELECT COUNT(*), SUM(qty) FROM line WHERE 1 = region_id"), (vec!["5|22".to_string()], true));
    // An order that isn't that customer's, a customer with nothing, an id
    // that doesn't exist, NULL: no rows, so COUNT 0 and SUM NULL.
    for w in ["customer_id = 1 AND orders_id = 3", "customer_id = 4", "customer_id = 99", "customer_id = NULL"] {
        assert_eq!(kq(&d, &format!("SELECT COUNT(*), SUM(qty) FROM line WHERE {w}")), (vec!["0|NULL".to_string()], true), "{w}");
    }
    // A value from a function is kept; one from RAND() isn't: it differs row by row.
    assert_eq!(kq(&d, "SELECT COUNT(*) FROM line WHERE customer_id = ABS(-1)"), (vec!["3".to_string()], true));
    assert!(!kq(&d, "SELECT COUNT(*) FROM line WHERE customer_id = CAST(FLOOR(RAND(1) * 2) AS SIGNED) + 1").1);
    // Text, a fraction and a negative number are read the usual way, and give the same.
    assert_eq!(kq(&d, "SELECT COUNT(*), SUM(qty) FROM line WHERE customer_id = -1"), (vec!["0|NULL".to_string()], false));
    assert_eq!(kq(&d, "SELECT COUNT(*) FROM line WHERE customer_id = '1'"), (vec!["3".to_string()], false));
    assert_eq!(kq(&d, "SELECT COUNT(*) FROM line WHERE customer_id = 1.5"), (vec!["0".to_string()], false));
    // Expressions over totals, HAVING, and an owner column the WHERE fixes.
    assert_eq!(kq(&d, "SELECT SUM(qty) * 2 + COUNT(*), SUM(qty) / COUNT(qty) FROM line WHERE customer_id = 1"), (vec!["33|5.0000".to_string()], true));
    assert_eq!(kq(&d, "SELECT customer_id, region_id, SUM(qty) FROM line WHERE customer_id = 2 AND region_id = 1"), (vec!["2|1|7".to_string()], true));
    assert_eq!(kq(&d, "SELECT COUNT(*) FROM line WHERE customer_id = 4 HAVING COUNT(*) > 0"), (vec![], true));
    // Floating point isn't kept: its sum depends on the order of adding.
    assert_eq!(kq(&d, "SELECT SUM(w) FROM line").1, false);
    // Neither is a WHERE on a plain column, or a join.
    assert_eq!(kq(&d, "SELECT SUM(qty) FROM line WHERE tag = 'x'").1, false);
    assert_eq!(kq(&d, "SELECT SUM(l.qty) FROM line l JOIN orders o ON o.id = l.orders_id").1, false);
}

#[test]
fn groups_by_owner() {
    let mut d = shop();
    let mut r = kq(&d, "SELECT customer_id, COUNT(*), SUM(qty), SUM(price) FROM line GROUP BY customer_id");
    r.0.sort();
    // Customer 4 has no lines, so no group, as when reading rows.
    assert_eq!(r, (vec!["1|3|15|5.75".to_string(), "2|2|7|2.10".into(), "3|1|-4|9.99".into()], true));
    let mut r = kq(&d, "SELECT orders_id, SUM(qty) FROM line WHERE customer_id = 1 GROUP BY orders_id");
    r.0.sort();
    assert_eq!(r, (vec!["1|5".to_string(), "2|10".into()], true));
    assert_eq!(kq(&d, "SELECT customer_id, SUM(qty) FROM line WHERE orders_id = 4 GROUP BY customer_id"), (vec!["3|-4".to_string()], true));
    let mut r = kq(&d, "SELECT region_id, COUNT(*) FROM line GROUP BY region_id HAVING COUNT(*) > 1");
    r.0.sort();
    assert_eq!(r, (vec!["1|5".to_string()], true));
    // A subquery for each customer reads kept totals each time.
    assert_eq!(
        kq(&d, "SELECT c.name, (SELECT SUM(qty) FROM line l WHERE l.customer_id = c.id) FROM customer c ORDER BY c.id"),
        (vec!["ann|15".to_string(), "bob|7".into(), "cat|-4".into(), "dan|NULL".into()], true)
    );
    d.execute("CREATE INDEX q ON line (customer_id, qty)").unwrap();
    let mut r = kq(&d, "SELECT customer_id, MIN(qty), MAX(qty) FROM line GROUP BY customer_id");
    r.0.sort();
    assert_eq!(r, (vec!["1|2|10".to_string(), "2|7|7".into(), "3|-4|-4".into()], true));
}

#[test]
fn smallest_and_largest_need_an_index() {
    let mut d = shop();
    assert!(!kq(&d, "SELECT MIN(qty) FROM line").1);
    ok(&mut d, "CREATE INDEX q ON line (qty)");
    ok(&mut d, "CREATE INDEX cq ON line (customer_id, qty)");
    ok(&mut d, "CREATE INDEX t ON line (tag)");
    assert_eq!(kq(&d, "SELECT MIN(qty), MAX(qty), MAX(tag), MIN(tag) FROM line"), (vec!["-4|10|z|x".to_string()], true));
    assert_eq!(kq(&d, "SELECT MIN(qty), MAX(qty), COUNT(*) FROM line WHERE customer_id = 2"), (vec!["7|7|2".to_string()], true));
    // NULLs are skipped; a customer whose quantities are all NULL gets NULL.
    ok(&mut d, "INSERT INTO orders (customer_id) VALUES (4)");
    ok(&mut d, "INSERT INTO line (orders_id, qty) VALUES (5, NULL), (5, NULL)");
    assert_eq!(kq(&d, "SELECT MIN(qty), MAX(qty), COUNT(*) FROM line WHERE customer_id = 4"), (vec!["NULL|NULL|2".to_string()], true));
    // A WHERE on the order needs an index that starts with orders_id.
    assert!(!kq(&d, "SELECT MAX(qty) FROM line WHERE orders_id = 1").1);
    // Floating point isn't, even with an index: 0 and -0 share an entry.
    ok(&mut d, "CREATE INDEX w ON line (w)");
    assert!(!kq(&d, "SELECT MAX(w) FROM line").1);
}

#[test]
fn explain_says_kept() {
    let mut d = shop();
    let e = explain(&mut d, "SELECT SUM(qty) FROM line WHERE customer_id = 1");
    assert!(e.contains("kept totals of line: no rows read") && e.contains("cost: at most 0 rows read"), "{e}");
    let e = explain(&mut d, "SELECT customer_id, SUM(qty) FROM line GROUP BY customer_id");
    assert!(e.contains("one group for each customer that has rows (3)"), "{e}");
    let a = q(&mut d, "EXPLAIN ANALYZE SELECT COUNT(*) FROM line WHERE region_id = 2");
    assert!(a.last().unwrap().contains("0 rows read") && a.last().unwrap().contains("answered from kept totals"), "{a:?}");
    // From an outer row, the value may not be a whole number: the bound
    // counts the rows, as without kept totals.
    let e = explain(&mut d, "SELECT (SELECT SUM(qty) FROM line l WHERE l.customer_id = c.name) FROM customer c");
    assert!(!e.contains("kept totals") && e.contains("cost: at most 28 rows read"), "{e}");
}

#[test]
fn top_lists() {
    let mut d = shop();
    ok(&mut d, "CREATE TOP LIST big ON customer BY SUM(line.qty)");
    ok(&mut d, "CREATE TOP LIST busy ON customer BY COUNT(line.*)");
    ok(&mut d, "CREATE TOP LIST best_orders ON orders IN customer BY SUM(line.price)");
    assert_eq!(q(&mut d, "SHOW TOP LISTS"), vec!["big|customer|NULL|SUM(line.qty)", "busy|customer|NULL|COUNT(line.*)", "best_orders|orders|customer|SUM(line.price)"]);
    let s = "SELECT customer_id, SUM(qty) FROM line GROUP BY customer_id ORDER BY SUM(qty) DESC LIMIT 2";
    assert_eq!(kq(&d, s), (vec!["1|15".to_string(), "2|7".into()], true));
    assert!(explain(&mut d, s).contains("top list big: the first 2 entries"));
    assert_eq!(kq(&d, "SELECT customer_id, COUNT(*) AS n FROM line GROUP BY customer_id ORDER BY n DESC LIMIT 1 OFFSET 1"), (vec!["2|2".to_string()], true));
    assert_eq!(kq(&d, "SELECT orders_id, SUM(price) FROM line WHERE customer_id = 1 GROUP BY orders_id ORDER BY 2 DESC LIMIT 5"), (vec!["2|4.25".to_string(), "1|1.50".into()], true));
    // HAVING skips entries and the list goes on to the next.
    assert_eq!(kq(&d, "SELECT customer_id, SUM(qty) FROM line GROUP BY customer_id HAVING COUNT(*) < 3 ORDER BY SUM(qty) DESC LIMIT 1"), (vec!["2|7".to_string()], true));
    // Ascending order isn't kept: it reads rows.
    assert!(!kq(&d, "SELECT customer_id, SUM(qty) FROM line GROUP BY customer_id ORDER BY SUM(qty) LIMIT 2").1 || {
        // (it may still group from kept totals; it isn't the top list)
        !explain(&mut d, "SELECT customer_id, SUM(qty) FROM line GROUP BY customer_id ORDER BY SUM(qty) LIMIT 2").contains("top list")
    });
    // The list follows changes, and comes back from the log.
    ok(&mut d, "UPDATE line SET qty = 100 WHERE id = 6");
    assert_eq!(kq(&d, s), (vec!["3|100".to_string(), "1|15".into()], true));
    let mut d = reopen(d);
    assert_eq!(kq(&d, s), (vec!["3|100".to_string(), "1|15".into()], true));
    d.check_kept().unwrap();
    // Refusals, each leaving nothing behind.
    for (sql, why) in [
        ("CREATE TOP LIST big ON customer BY SUM(line.qty)", "already a top list big"),
        ("CREATE TOP LIST x ON line BY SUM(orders.id)", "orders isn't IN line"),
        ("CREATE TOP LIST x ON customer BY SUM(line.tag)", "adds whole numbers or decimals"),
        ("CREATE TOP LIST x ON customer BY SUM(line.w)", "adds whole numbers or decimals"),
        ("CREATE TOP LIST x ON customer BY SUM(line.nope)", "line has no column nope"),
        ("CREATE TOP LIST x ON orders IN line BY SUM(line.qty)", "orders isn't IN line"),
        ("CREATE TOP LIST x ON customer IN orders BY SUM(line.qty)", "customer isn't IN orders"),
        ("CREATE TOP LIST x ON nope BY SUM(line.qty)", "there's no table nope"),
        ("DROP TOP LIST nope", "there's no top list nope"),
        ("DROP TABLE line", "top list big uses line"),
    ] {
        let e = no(&mut d, sql);
        assert!(e.contains(why), "{sql}: {e}");
    }
    assert_eq!(q(&mut d, "SHOW TOP LISTS").len(), 3);
    ok(&mut d, "DROP TOP LIST big");
    assert!(!kq(&d, s).1 || !explain(&mut d, s).contains("top list"));
    assert_eq!(kq(&d, s).0, vec!["3|100".to_string(), "1|15".into()]);
}

#[test]
fn rollback_and_failed_statements_leave_totals_right() {
    let mut d = shop();
    ok(&mut d, "CREATE TOP LIST big ON customer BY SUM(line.qty)");
    ok(&mut d, "CREATE UNIQUE INDEX u ON line (tag, qty)");
    let before = q(&mut d, "SELECT COUNT(*), SUM(qty) FROM line WHERE customer_id = 1");
    ok(&mut d, "BEGIN");
    ok(&mut d, "INSERT INTO line (orders_id, qty) VALUES (1, 1000)");
    ok(&mut d, "DELETE FROM orders WHERE id = 2");
    assert_eq!(q(&mut d, "SELECT COUNT(*), SUM(qty) FROM line WHERE customer_id = 1"), vec!["3|1005"]);
    ok(&mut d, "ROLLBACK");
    assert_eq!(q(&mut d, "SELECT COUNT(*), SUM(qty) FROM line WHERE customer_id = 1"), before);
    d.check_kept().unwrap();
    // A statement that fails half way (the second row clashes) leaves nothing.
    no(&mut d, "INSERT INTO line (orders_id, qty, tag) VALUES (1, 50, 'q'), (2, 50, 'q')");
    assert_eq!(q(&mut d, "SELECT COUNT(*), SUM(qty) FROM line WHERE customer_id = 1"), before);
    d.check_kept().unwrap();
    // Moving an order to another customer moves its totals.
    ok(&mut d, "UPDATE orders SET customer_id = 4 WHERE id = 2");
    assert_eq!(q(&mut d, "SELECT customer_id, SUM(qty) FROM line WHERE customer_id = 4"), vec!["4|10"]);
    d.check_kept().unwrap();
    // Deleting a customer deletes what it owns, and its totals.
    ok(&mut d, "DELETE FROM customer WHERE id = 1");
    assert_eq!(q(&mut d, "SELECT COUNT(*) FROM line WHERE customer_id = 1"), vec!["0"]);
    d.check_kept().unwrap();
    // A dropped table takes its totals; a drop taken back brings them back.
    ok(&mut d, "CREATE TABLE extra IN orders (n INT)");
    ok(&mut d, "INSERT INTO extra (orders_id, n) VALUES (3, 5), (4, 6)");
    ok(&mut d, "BEGIN");
    ok(&mut d, "DROP TABLE extra");
    d.check_kept().unwrap();
    ok(&mut d, "ROLLBACK");
    assert_eq!(q(&mut d, "SELECT SUM(n) FROM extra WHERE customer_id = 3"), vec!["6"]);
    d.check_kept().unwrap();
    ok(&mut d, "DROP TABLE extra");
    d.check_kept().unwrap();
    ok(&mut d, "CREATE TABLE extra IN orders (n INT)");
    assert_eq!(q(&mut d, "SELECT COUNT(*), SUM(n) FROM extra"), vec!["0|NULL"]);
    d.check_kept().unwrap();
}

#[test]
fn sums_past_128_bits_read_rows() {
    let big = "99999999999999999999999999999999999999";
    let script = format!(
        "CREATE TABLE a (x INT); CREATE TABLE b IN a (v DECIMAL(38,0)); INSERT INTO a (x) VALUES (1);
         CREATE TOP LIST t ON a BY SUM(b.v); INSERT INTO b (a_id, v) VALUES (1, {big}), (1, {big})"
    );
    let mut d = db();
    d.execute_all(&script).unwrap();
    let mut off = db();
    off.set_kept(false);
    off.execute_all(&script).unwrap();
    // The kept sum went past 128 bits: rows are read, and give what they give.
    for s in ["SELECT SUM(v) FROM b WHERE a_id = 1", "SELECT a_id, SUM(v) FROM b GROUP BY a_id ORDER BY SUM(v) DESC LIMIT 1"] {
        let on = d.select_counting(s);
        let rows = off.select_counting(s);
        match (&on, &rows) {
            (Ok((a, n)), Ok((b, _))) => {
                assert_eq!(show(a), show(b), "{s}");
                assert_eq!(*n, 0, "{s}");
            }
            (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
            _ => panic!("{s}: {on:?} vs {rows:?}"),
        }
    }
    d.check_kept().unwrap();
    // Once the rows are gone the place starts again from nothing.
    ok(&mut d, "DELETE FROM b");
    ok(&mut d, "INSERT INTO b (a_id, v) VALUES (1, 5)");
    assert_eq!(kq(&d, "SELECT SUM(v) FROM b WHERE a_id = 1"), (vec!["5".to_string()], true));
    d.check_kept().unwrap();
}

#[test]
fn the_check_can_fail() {
    let mut d = shop();
    d.check_kept().unwrap();
    d.plant_kept_error();
    assert!(d.check_kept().is_err());
}

// ---- Random: kept answers against answers from rows ----------------------------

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
    fn pick<'a>(&mut self, l: &[&'a str]) -> &'a str {
        l[self.below(l.len() as u64) as usize]
    }
}

fn val(r: &mut Rng) -> String {
    match r.below(10) {
        0 => "NULL".into(),
        1 => format!("{}", r.below(2_000_000_000_000_000_000) as i64 * if r.below(2) == 0 { 1 } else { -1 }),
        _ => format!("{}", r.below(41) as i64 - 20),
    }
}

fn price(r: &mut Rng) -> String {
    match r.below(8) {
        0 => "NULL".into(),
        _ => format!("{}.{:02}", r.below(200) as i64 - 50, r.below(100)),
    }
}

#[derive(Default)]
struct Hits {
    kept: u64,
    read: u64,
    top: u64,
}

/// Run a query with kept totals and without; they must agree. Queries with
/// ORDER BY a total and LIMIT may pick different rows among equal totals:
/// there, the totals in order must agree, and every row must be one reading
/// the rows gives without the LIMIT.
fn same(on: &Db, off: &Db, s: &str, hits: &mut Hits, top: Option<(&str, usize)>) {
    let a = on.select_counting(s);
    let b = off.select_counting(s);
    match (a, b) {
        (Ok((ra, n)), Ok((rb, m))) => {
            assert_eq!(m, 0, "kept totals were used with them off: {s}");
            if n > 0 {
                hits.kept += 1;
            } else {
                hits.read += 1;
            }
            let (sa, sb) = (show(&ra), show(&rb));
            match top {
                None => {
                    let ordered = s.contains("ORDER BY");
                    let (mut x, mut y) = (sa.clone(), sb.clone());
                    if !ordered {
                        x.sort();
                        y.sort();
                    }
                    assert_eq!(x, y, "{s}");
                }
                Some((no_limit, col)) => {
                    if n > 0 {
                        hits.top += 1;
                    }
                    let m: Vec<_> = ra.iter().map(|r| r[col].to_string()).collect();
                    let k: Vec<_> = rb.iter().map(|r| r[col].to_string()).collect();
                    assert_eq!(m, k, "totals in order: {s}");
                    let full = show(&off.select_counting(no_limit).unwrap().0);
                    for r in &sa {
                        assert!(full.contains(r), "{r} isn't an answer: {s}");
                    }
                }
            }
        }
        (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string(), "{s}"),
        (a, b) => panic!("{s}: kept {a:?}, rows {b:?}"),
    }
}

fn mirror(d: &mut Db, off: &mut Db, s: &str) -> bool {
    let a = d.execute(s);
    let b = off.execute(s);
    assert_eq!(a.is_ok(), b.is_ok(), "{s}: {a:?} vs {b:?}");
    a.is_ok()
}

#[test]
fn random_changes_keep_totals_right() {
    let mut hits = Hits::default();
    let mut ops = 0u64;
    let mut reopens = 0;
    let mut bounds = 0;
    for seed in 1..=8u64 {
        let mut r = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15));
        let mut d = db();
        let mut off = db();
        off.set_kept(false);
        let schema = "CREATE TABLE region (name TEXT);
             CREATE TABLE customer IN region (name TEXT);
             CREATE TABLE orders IN customer (note TEXT);
             CREATE TABLE line IN orders (qty BIGINT, price DECIMAL(12,2), tag TEXT, w DOUBLE)";
        d.execute_all(schema).unwrap();
        off.execute_all(schema).unwrap();
        for _ in 0..3 {
            mirror(&mut d, &mut off, "INSERT INTO region (name) VALUES ('r')");
        }
        let mut tops = false;
        for step in 0..400 {
            let n_cust = 12;
            let n_ord = 30;
            let s = match r.below(20) {
                0 => format!("INSERT INTO customer (region_id, name) VALUES ({}, 'c')", 1 + r.below(4)),
                1 | 2 => format!("INSERT INTO orders (customer_id, note) VALUES ({}, 'o')", 1 + r.below(n_cust)),
                3..=7 => format!(
                    "INSERT INTO line (orders_id, qty, price, tag, w) VALUES ({}, {}, {}, {}, {})",
                    1 + r.below(n_ord),
                    val(&mut r),
                    price(&mut r),
                    r.pick(&["NULL", "'a'", "'b'"]),
                    r.pick(&["NULL", "0.5", "-0.0", "2.25"])
                ),
                8 => format!("UPDATE line SET qty = {}, price = {} WHERE id = {}", val(&mut r), price(&mut r), 1 + r.below(200)),
                9 => format!("UPDATE line SET qty = qty + {} WHERE orders_id = {}", r.below(7) as i64 - 3, 1 + r.below(n_ord)),
                10 => format!("UPDATE orders SET customer_id = {} WHERE id = {}", 1 + r.below(n_cust), 1 + r.below(n_ord)),
                11 => format!("UPDATE customer SET region_id = {} WHERE id = {}", 1 + r.below(4), 1 + r.below(n_cust)),
                12 => format!("DELETE FROM line WHERE id = {}", 1 + r.below(200)),
                13 => format!("DELETE FROM {} WHERE id = {}", r.pick(&["orders", "customer"]), 1 + r.below(n_ord)),
                14 => r.pick(&["BEGIN", "COMMIT", "ROLLBACK", "ROLLBACK"]).to_string(),
                15 => r
                    .pick(&[
                        "CREATE INDEX cq ON line (customer_id, qty)",
                        "CREATE INDEX q ON line (qty)",
                        "CREATE INDEX op ON line (orders_id, price)",
                        "CREATE INDEX rt ON line (region_id, tag)",
                        "DROP INDEX cq ON line",
                        "DROP INDEX q ON line",
                    ])
                    .to_string(),
                16 if !tops => {
                    tops = true;
                    "CREATE TOP LIST tq ON customer BY SUM(line.qty)".to_string()
                }
                16 => r
                    .pick(&[
                        "CREATE TOP LIST tc ON customer BY COUNT(line.*)",
                        "CREATE TOP LIST tp ON orders IN customer BY SUM(line.price)",
                        "CREATE TOP LIST tr ON customer IN region BY SUM(line.qty)",
                        "CREATE TOP LIST to2 ON orders BY COUNT(line.*)",
                        "DROP TOP LIST tc",
                        "DROP TOP LIST tp",
                    ])
                    .to_string(),
                17 => format!("INSERT INTO line (orders_id, qty, tag) VALUES ({}, 1, 'u'), (999, 1, 'u')", 1 + r.below(n_ord)),
                _ => format!("UPDATE line SET price = price * 2 WHERE customer_id = {}", 1 + r.below(n_cust)),
            };
            mirror(&mut d, &mut off, &s);
            ops += 1;
            if step % 97 == 96 && !d.in_transaction() {
                d = reopen(d);
                reopens += 1;
            }
            if let Err(e) = d.check_kept() {
                panic!("seed {seed} step {step} after {s}: {e}");
            }
            if step % 4 != 0 {
                continue;
            }
            let k = 1 + r.below(n_cust);
            let o = 1 + r.below(n_ord);
            let g = 1 + r.below(4);
            let wheres = [
                String::new(),
                format!(" WHERE customer_id = {k}"),
                format!(" WHERE orders_id = {o}"),
                format!(" WHERE region_id = {g}"),
                format!(" WHERE customer_id = {k} AND orders_id = {o}"),
                format!(" WHERE region_id = {g} AND customer_id = {k}"),
                format!(" WHERE {k} = customer_id"),
                " WHERE customer_id = NULL".into(),
                format!(" WHERE customer_id = '{k}'"),
                " WHERE orders_id = 2.5".into(),
            ];
            let w = &wheres[r.below(wheres.len() as u64) as usize];
            // A value worked out by a function is kept; RAND() differs row by row, so it isn't.
            same(&d, &off, &format!("SELECT COUNT(*), SUM(qty) FROM line WHERE customer_id = ABS(-{k})"), &mut hits, None);
            same(&d, &off, &format!("SELECT COUNT(*), SUM(qty) FROM line WHERE customer_id = CAST(FLOOR(RAND({seed}) * 3) AS SIGNED) + {k}"), &mut hits, None);
            for sel in [
                "COUNT(*), COUNT(qty), SUM(qty), AVG(qty), SUM(price), AVG(price), COUNT(tag), COUNT(w)",
                "MIN(qty), MAX(qty), MIN(price), MAX(tag), COUNT(*)",
                "SUM(qty) * 2 - COUNT(*), SUM(price) / COUNT(*)",
                "MIN(w), MAX(w), SUM(w)",
            ] {
                same(&d, &off, &format!("SELECT {sel} FROM line{w}"), &mut hits, None);
            }
            same(&d, &off, &format!("SELECT COUNT(*), SUM(qty) FROM line{w} HAVING COUNT(*) > 2"), &mut hits, None);
            same(&d, &off, &format!("SELECT customer_id, region_id, SUM(qty) FROM line WHERE customer_id = {k}"), &mut hits, None);
            same(&d, &off, &format!("SELECT region_id, customer_id, COUNT(*) FROM line WHERE orders_id = {o}"), &mut hits, None);
            let by = r.pick(&["customer_id", "orders_id", "region_id"]);
            let gw = r.pick(&["", " WHERE region_id = 2", " WHERE customer_id = 3", " WHERE orders_id = 5"]);
            same(&d, &off, &format!("SELECT {by}, COUNT(*), SUM(qty), AVG(price), MIN(qty), MAX(qty) FROM line{gw} GROUP BY {by}"), &mut hits, None);
            same(&d, &off, &format!("SELECT {by}, SUM(price) FROM line{gw} GROUP BY {by} HAVING COUNT(*) > 1"), &mut hits, None);
            same(&d, &off, "SELECT c.id, (SELECT SUM(qty) FROM line l WHERE l.customer_id = c.id), (SELECT COUNT(*) FROM line l WHERE l.customer_id = c.id) FROM customer c ORDER BY c.id", &mut hits, None);
            same(&d, &off, "SELECT o.id FROM orders o WHERE (SELECT COUNT(*) FROM line WHERE orders_id = o.id) > 1 ORDER BY o.id", &mut hits, None);
            // EXPLAIN's bound holds for answers from kept totals too.
            for e in [
                format!("SELECT SUM(qty), (SELECT COUNT(*) FROM orders WHERE note = 'o') FROM line{w}"),
                format!("SELECT {by}, SUM(qty), (SELECT MAX(id) FROM orders WHERE orders.customer_id = {by}) FROM line{gw} GROUP BY {by}"),
                format!("SELECT customer_id, SUM(qty), (SELECT COUNT(*) FROM orders o WHERE o.customer_id = line.customer_id) FROM line GROUP BY customer_id ORDER BY SUM(qty) DESC LIMIT {}", 1 + r.below(4)),
            ] {
                if let Ok(Output::Rows { rows, .. }) = d.execute(&format!("EXPLAIN ANALYZE {e}")) {
                    let last = rows.last().unwrap()[0].to_string();
                    let num = |after: &str| -> u64 {
                        let i = last.find(after).unwrap() + after.len();
                        last[i..].split(|c: char| !c.is_ascii_digit()).next().unwrap().parse().unwrap()
                    };
                    let read: u64 = last.split(" rows given, ").nth(1).unwrap().split(' ').next().unwrap().parse().unwrap();
                    assert!(read <= num("at most "), "{e}: {last}");
                    bounds += 1;
                }
            }
            let lim = 1 + r.below(5);
            let off_n = r.below(3);
            for (sel, rest, col) in [
                ("customer_id, SUM(qty)", "FROM line GROUP BY customer_id ORDER BY SUM(qty) DESC", 1),
                ("customer_id, COUNT(*) AS n", "FROM line GROUP BY customer_id ORDER BY n DESC", 1),
                ("orders_id, SUM(price)", &*format!("FROM line WHERE customer_id = {k} GROUP BY orders_id ORDER BY 2 DESC"), 1),
                ("customer_id, SUM(qty), COUNT(*)", &*format!("FROM line WHERE region_id = {g} GROUP BY customer_id HAVING COUNT(*) > 1 ORDER BY SUM(qty) DESC"), 1),
                ("orders_id, COUNT(*)", "FROM line GROUP BY orders_id ORDER BY COUNT(*) DESC", 1),
                // Not what a list holds: an average, and a count of values that aren't NULL.
                ("customer_id, AVG(qty)", "FROM line GROUP BY customer_id ORDER BY AVG(qty) DESC", 1),
                ("customer_id, COUNT(qty)", "FROM line GROUP BY customer_id ORDER BY COUNT(qty) DESC", 1),
            ] {
                let full = format!("SELECT {sel} {rest}");
                same(&d, &off, &format!("{full} LIMIT {lim} OFFSET {off_n}"), &mut hits, Some((&full, col)));
            }
        }
        if d.in_transaction() {
            mirror(&mut d, &mut off, "COMMIT");
        }
        let d = reopen(d);
        d.check_kept().unwrap();
    }
    assert!(bounds > 1000, "{bounds}");
    println!("{ops} changes, {reopens} reopens, {bounds} EXPLAIN bounds; queries: {} from kept totals ({} through a top list), {} from rows", hits.kept, hits.top, hits.read);
    assert!(hits.kept > 3000 && hits.top > 300 && hits.read > 1000, "{} {} {}", hits.kept, hits.top, hits.read);
}

/// A total too big to keep is known again once one row is left there and it
/// changes; NULLs, text and numbers that change in place are each counted.
#[test]
fn a_row_changed_in_place_leaves_the_totals_its_values_give() {
    let mut d = db();
    d.execute_all("CREATE TABLE a (name TEXT); CREATE TABLE big IN a (v DECIMAL(38,0), n INT, t TEXT); INSERT INTO a (name) VALUES ('x'), ('y');").unwrap();
    let x = "9".repeat(38);
    ok(&mut d, &format!("INSERT INTO big (a_id, v, n, t) VALUES (1, {x}, 1, 'p'), (1, {x}, NULL, NULL), (2, 5, 5, 'q')"));
    let sum = "SELECT SUM(v) FROM big WHERE a_id = 1";
    ok(&mut d, "DELETE FROM big WHERE id = 1");
    assert_eq!(kq(&d, sum), (vec![x.clone()], false), "too big once: read from the row");
    ok(&mut d, "UPDATE big SET n = 7 WHERE id = 2");
    assert_eq!(kq(&d, sum), (vec![x], true), "one row left, and it changed: known again");
    // Again where nothing was ever too big, so every total must be exact.
    let mut d = db();
    d.execute_all("CREATE TABLE a (name TEXT); CREATE TABLE big IN a (v DECIMAL(38,0), n INT, t TEXT); INSERT INTO a (name) VALUES ('x'), ('y');").unwrap();
    ok(&mut d, "INSERT INTO big (a_id, v, n, t) VALUES (2, 5, 5, 'q'), (1, 6, 7, NULL), (2, 1, 1, 's'), (1, -3, 2, 'r')");
    let look = "SELECT SUM(n), COUNT(n), COUNT(t), COUNT(*) FROM big WHERE a_id = 1";
    for (set, want) in [("n = NULL", "7|1|1|2"), ("n = 4, t = NULL", "11|2|0|2"), ("t = 'z', n = n + 1", "12|2|1|2"), ("t = 'zz'", "12|2|1|2")] {
        ok(&mut d, &format!("UPDATE big SET {set} WHERE id = 4"));
        assert_eq!(kq(&d, look), (vec![want.to_string()], true), "{set}");
        d.check_kept().unwrap();
    }
}
