//! Tables, owners, links, transactions and the plain parts of SELECT.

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

/// Rows as text, for comparing.
fn q(db: &mut Db, s: &str) -> Vec<String> {
    ok(db, s).rows().iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect()
}

fn shop(db: &mut Db) {
    db.execute_all(
        "CREATE TABLE customer (name TEXT NOT NULL);
         CREATE TABLE product (title TEXT NOT NULL);
         CREATE TABLE orders IN customer (note TEXT);
         CREATE TABLE line IN orders ALSO product (qty INT NOT NULL DEFAULT 1);
         INSERT INTO customer (name) VALUES ('a'), ('b'), ('c');
         INSERT INTO product (title) VALUES ('pen'), ('ink');
         INSERT INTO orders (customer_id, note) VALUES (1, 'o1'), (2, 'o2'), (1, 'o3');
         INSERT INTO line (orders_id, product_id) VALUES (1, 1), (2, 2), (3, 1), (1, 2);",
    )
    .unwrap();
}

#[test]
fn create_table_checks() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE a (x INT)");
    assert!(no(&mut d, "CREATE TABLE a (y INT)").contains("already exists"));
    ok(&mut d, "CREATE TABLE IF NOT EXISTS a (y INT)");
    assert!(no(&mut d, "CREATE TABLE b IN nope (x INT)").contains("no table nope"));
    assert!(no(&mut d, "CREATE TABLE b IN b (x INT)").contains("no table b"));
    assert!(no(&mut d, "CREATE TABLE b ALSO nope (x INT)").contains("no table nope"));
    assert!(no(&mut d, "CREATE TABLE b IN a ALSO a (x INT)").contains("already owned"));
    assert!(no(&mut d, "CREATE TABLE b (x INT, x TEXT)").contains("named twice"));
    assert!(no(&mut d, "CREATE TABLE b IN a (a_id INT)").contains("made for you"));
    assert!(no(&mut d, "CREATE TABLE b ALSO a (a_id INT)").contains("made for you"));
    assert!(no(&mut d, "CREATE TABLE b (x INT NOT NULL DEFAULT NULL)").contains("NOT NULL"));
    assert!(no(&mut d, "CREATE TABLE b (x TINYINT DEFAULT 300)").contains("default"));
    assert!(no(&mut d, "CREATE TABLE b (x DECIMAL(3,1) DEFAULT 1.25)").contains("default"));
    // MySQL's keys are taken where they can be kept (tests/mysql_ddl.rs).
    // A counting key of another name is taken too (tests/id_name.rs), where it is the primary key.
    assert!(no(&mut d, "CREATE TABLE b (x INT AUTO_INCREMENT)").contains("primary key by itself"));
    assert!(no(&mut d, "CREATE TABLE b (x INT, PRIMARY KEY (y))").contains("isn't a column"));
    assert!(no(&mut d, "CREATE TABLE b (x INT NULL NOT NULL)").contains("both"));
    assert!(no(&mut d, "CREATE TABLE b (x DECIMAL(39,0))").contains("DECIMAL"));
    assert!(no(&mut d, "CREATE TABLE b (x DECIMAL(5,6))").contains("DECIMAL"));
    assert!(no(&mut d, "CREATE TABLE b (x VARCHAR(0))").contains("length"));
    assert!(no(&mut d, "CREATE TABLE b (x BLOB)").contains("column type"));
    // A table of only its id (and links) is allowed: a many-to-many table is one.
    ok(&mut d, "CREATE TABLE b ()");
    ok(&mut d, "DROP TABLE b");
    ok(&mut d, "CREATE TABLE b IN a (x INT DEFAULT -5 COMMENT 'minus five', y DECIMAL(4,2) DEFAULT -1.5) COMMENT 'b rows'");
    assert_eq!(q(&mut d, "DESCRIBE b")[2], "x|INT|YES|-5|minus five");
    assert_eq!(q(&mut d, "DESCRIBE b")[3], "y|DECIMAL(4,2)|YES|-1.50|");
    // 32 levels deep is the limit.
    let mut prev = "a".to_string();
    for i in 0..31 {
        let name = format!("deep{i}");
        ok(&mut d, &format!("CREATE TABLE {name} IN {prev} (x INT)"));
        prev = name;
    }
    assert!(no(&mut d, &format!("CREATE TABLE toodeep IN {prev} (x INT)")).contains("32 levels"));
}

#[test]
fn drop_table_checks() {
    let mut d = db();
    shop(&mut d);
    assert!(no(&mut d, "DROP TABLE orders").contains("line is IN orders"));
    assert!(no(&mut d, "DROP TABLE product").contains("ALSO"));
    assert!(no(&mut d, "DROP TABLE nope").contains("no table"));
    ok(&mut d, "DROP TABLE IF EXISTS nope");
    ok(&mut d, "DROP TABLE line");
    ok(&mut d, "DROP TABLE product");
    // Recreated under the same name, it starts empty and ids start again.
    ok(&mut d, "CREATE TABLE product (title TEXT)");
    assert_eq!(q(&mut d, "SELECT COUNT(*) FROM product"), vec!["0"]);
    ok(&mut d, "INSERT INTO product (title) VALUES ('new')");
    assert_eq!(q(&mut d, "SELECT * FROM product"), vec!["1|new"]);
}

#[test]
fn owners_and_links_on_insert() {
    let mut d = db();
    shop(&mut d);
    assert!(no(&mut d, "INSERT INTO orders (note) VALUES ('x')").contains("give customer_id"));
    assert!(no(&mut d, "INSERT INTO orders (customer_id) VALUES (NULL)").contains("give customer_id"));
    assert!(no(&mut d, "INSERT INTO orders (customer_id) VALUES (9)").contains("no customer with id 9"));
    assert!(no(&mut d, "INSERT INTO orders (customer_id) VALUES (0)").contains("1 or more"));
    assert!(no(&mut d, "INSERT INTO orders (customer_id) VALUES ('one')").contains("whole number"));
    assert!(no(&mut d, "INSERT INTO line (orders_id, product_id, customer_id) VALUES (1, 1, 2)").contains("belongs to customer 1"));
    ok(&mut d, "INSERT INTO line (orders_id, product_id, customer_id) VALUES (1, 1, 1)");
    assert!(no(&mut d, "INSERT INTO line (orders_id) VALUES (1)").contains("product_id"));
    assert!(no(&mut d, "INSERT INTO line (orders_id, product_id) VALUES (1, 7)").contains("no product with id 7"));
    // Without a column list: every column of SELECT * in order, with NULL
    // for the id and for owners that follow from the direct one.
    ok(&mut d, "INSERT INTO line VALUES (NULL, NULL, 2, 1, 5)");
    assert_eq!(q(&mut d, "SELECT * FROM line WHERE id = 6"), vec!["6|2|2|1|5"]);
    ok(&mut d, "INSERT INTO line VALUES (100, 1, 3, 2, 1)");
    assert!(no(&mut d, "INSERT INTO line VALUES (100, 1, 3, 2, 1)").contains("already has a row with id 100"));
    ok(&mut d, "INSERT INTO line (orders_id, product_id) VALUES (3, 2)");
    assert_eq!(q(&mut d, "SELECT id FROM line ORDER BY id DESC LIMIT 1"), vec!["101"], "auto ids carry on after an explicit one");
}

#[test]
fn an_owner_sits_next_to_what_it_owns() {
    let mut d = db();
    shop(&mut d);
    let order = d.stored_order();
    let names: Vec<String> = order.iter().map(|(t, id)| format!("{t}{id}")).collect();
    assert_eq!(names, ["customer1", "orders1", "line1", "line4", "orders3", "line3", "customer2", "orders2", "line2", "customer3", "product1", "product2"]);
    // The owner's fast path gives what a full scan with the same filter gives.
    for o in 1..=3 {
        let fast = q(&mut d, &format!("SELECT * FROM line WHERE orders_id = {o} ORDER BY id"));
        let slow = q(&mut d, &format!("SELECT * FROM line WHERE orders_id + 0 = {o} ORDER BY id"));
        assert_eq!(fast, slow);
    }
    assert_eq!(q(&mut d, "SELECT * FROM line WHERE orders_id = 99"), Vec::<String>::new());
    // A middle table read by its owner: the owner's grandchildren sit in the
    // same stretch and must not be taken for its children.
    for c in 1..=3 {
        let fast = q(&mut d, &format!("SELECT * FROM orders WHERE customer_id = {c} ORDER BY id"));
        let slow = q(&mut d, &format!("SELECT * FROM orders WHERE customer_id + 0 = {c} ORDER BY id"));
        assert_eq!(fast, slow, "orders of customer {c}");
        let fast = q(&mut d, &format!("SELECT COUNT(*) FROM orders WHERE customer_id = {c}"));
        let slow = q(&mut d, &format!("SELECT COUNT(*) FROM orders WHERE customer_id + 0 = {c}"));
        assert_eq!(fast, slow);
    }
}

#[test]
fn a_delete_may_take_a_linked_row_with_the_rows_linking_to_it() {
    // An order ships to one of its own customer's addresses: deleting the
    // customer takes the address and the orders that link to it, together.
    let mut d = db();
    d.execute_all(
        "CREATE TABLE customer (name TEXT);
         CREATE TABLE address IN customer (street TEXT);
         CREATE TABLE orders IN customer ALSO address (note TEXT);
         INSERT INTO customer (name) VALUES ('a'), ('b');
         INSERT INTO address (customer_id, street) VALUES (1, 'x'), (2, 'y');
         INSERT INTO orders (customer_id, address_id, note) VALUES (1, 1, 'o1'), (2, 2, 'o2'), (1, 2, 'o3');",
    )
    .unwrap();
    // Address 2 is linked from customer 1's order too, so customer 2 can't go yet.
    assert!(no(&mut d, "DELETE FROM customer WHERE id = 2").contains("address 2"));
    ok(&mut d, "DELETE FROM customer WHERE id = 1");
    assert_eq!(q(&mut d, "SELECT id FROM orders"), vec!["2"]);
    ok(&mut d, "DELETE FROM customer WHERE id = 2");
    assert_eq!(q(&mut d, "SELECT COUNT(*) FROM address"), vec!["0"]);
}

#[test]
fn updates_see_the_old_row_and_move_owners() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE p (a INT, b INT)");
    ok(&mut d, "INSERT INTO p (a, b) VALUES (1, 2)");
    ok(&mut d, "UPDATE p SET a = b, b = a");
    assert_eq!(q(&mut d, "SELECT a, b FROM p"), vec!["2|1"]);
    assert!(no(&mut d, "UPDATE p SET a = 1, a = 2").contains("set twice"));
    assert!(no(&mut d, "UPDATE p SET id = 5").contains("ids can't be changed"));

    let mut d = db();
    shop(&mut d);
    assert!(no(&mut d, "UPDATE line SET customer_id = 2 WHERE id = 1").contains("orders_id"));
    assert!(no(&mut d, "UPDATE orders SET customer_id = 9 WHERE id = 1").contains("no customer with id 9"));
    assert!(no(&mut d, "UPDATE orders SET customer_id = NULL WHERE id = 1").contains("NULL"));
    assert!(no(&mut d, "UPDATE line SET product_id = 9 WHERE id = 1").contains("no product"));
    assert!(no(&mut d, "UPDATE line SET qty = NULL WHERE id = 1").contains("NULL"));
    assert!(no(&mut d, "UPDATE line SET qty = 'x' WHERE id = 1").contains("column qty"));
    ok(&mut d, "UPDATE orders SET customer_id = 3 WHERE id = 1");
    assert_eq!(q(&mut d, "SELECT id, customer_id, orders_id FROM line WHERE orders_id = 1 ORDER BY id"), vec!["1|3|1", "4|3|1"], "lines move with their order");
    let names: Vec<String> = d.stored_order().iter().map(|(t, id)| format!("{t}{id}")).collect();
    assert_eq!(&names[..8], ["customer1", "orders3", "line3", "customer2", "orders2", "line2", "customer3", "orders1"]);
    // Moving to the same owner changes nothing.
    ok(&mut d, "UPDATE orders SET customer_id = 3 WHERE id = 1");
    // A failed row part-way leaves the earlier rows of the statement alone.
    ok(&mut d, "UPDATE line SET qty = 0 WHERE id = 1");
    let before = q(&mut d, "SELECT * FROM line ORDER BY id");
    assert!(no(&mut d, "UPDATE line SET qty = qty + 2147483647").contains("out of range"));
    assert_eq!(q(&mut d, "SELECT * FROM line ORDER BY id"), before);
}

#[test]
fn deletes_take_what_they_own_and_respect_links() {
    let mut d = db();
    shop(&mut d);
    assert!(no(&mut d, "DELETE FROM product WHERE id = 1").contains("2 row(s) link to it"));
    ok(&mut d, "DELETE FROM customer WHERE id = 1");
    assert_eq!(q(&mut d, "SELECT id FROM orders ORDER BY id"), vec!["2"]);
    assert_eq!(q(&mut d, "SELECT id FROM line ORDER BY id"), vec!["2"]);
    ok(&mut d, "DELETE FROM product WHERE id = 1");
    assert!(no(&mut d, "DELETE FROM product").contains("link to it"));
    // A delete that takes the linking rows too is fine.
    ok(&mut d, "DELETE FROM line");
    ok(&mut d, "DELETE FROM product");
    let out = ok(&mut d, "DELETE FROM customer WHERE id = 99");
    assert_eq!(out, Output::Done { affected: 0, last_id: None, matched: 0 });
}

#[test]
fn transactions() {
    let mut d = db();
    shop(&mut d);
    let all = |d: &mut Db| [q(d, "SELECT * FROM customer ORDER BY id"), q(d, "SELECT * FROM orders ORDER BY id"), q(d, "SELECT * FROM line ORDER BY id"), q(d, "SHOW TABLES")];
    let start = all(&mut d);
    let head = d.head();
    ok(&mut d, "BEGIN");
    assert!(no(&mut d, "BEGIN").contains("already open"));
    ok(&mut d, "INSERT INTO customer (name) VALUES ('z')");
    ok(&mut d, "UPDATE orders SET customer_id = 4 WHERE id = 2");
    ok(&mut d, "DELETE FROM customer WHERE id = 1");
    ok(&mut d, "CREATE TABLE extra (x INT)");
    ok(&mut d, "DROP TABLE line");
    assert_eq!(d.head(), head, "nothing is written before COMMIT");
    ok(&mut d, "ROLLBACK");
    assert_eq!(all(&mut d), start);
    assert_eq!(q(&mut d, "SELECT id FROM customer ORDER BY id DESC LIMIT 1"), vec!["3"]);
    ok(&mut d, "INSERT INTO customer (name) VALUES ('after')");
    assert_eq!(q(&mut d, "SELECT id FROM customer ORDER BY id DESC LIMIT 1"), vec!["4"], "a rolled-back id is given again");

    // A failed statement inside a transaction undoes only itself.
    ok(&mut d, "BEGIN");
    ok(&mut d, "INSERT INTO customer (name) VALUES ('kept')");
    no(&mut d, "INSERT INTO customer (name) VALUES ('x'), (NULL)");
    ok(&mut d, "COMMIT");
    assert_eq!(q(&mut d, "SELECT name FROM customer WHERE id > 4"), vec!["kept"]);
    let (n, _) = d.head().unwrap();
    ok(&mut d, "BEGIN");
    ok(&mut d, "INSERT INTO customer (name) VALUES ('p')");
    ok(&mut d, "INSERT INTO customer (name) VALUES ('q')");
    ok(&mut d, "COMMIT");
    assert_eq!(d.head().unwrap().0, n + 1, "one transaction, one frame");
    ok(&mut d, "COMMIT");
    ok(&mut d, "ROLLBACK");
}

#[test]
fn uncommitted_work_is_gone_after_reopening() {
    let (mut d, _) = Db::open_on(Box::new(Mem::default())).unwrap();
    shop(&mut d);
    ok(&mut d, "BEGIN");
    ok(&mut d, "DELETE FROM customer");
    let m = d.into_medium().unwrap();
    let (mut d, rec) = Db::open_on(m).unwrap();
    assert_eq!(rec.dropped_tail_bytes, 0);
    assert_eq!(q(&mut d, "SELECT COUNT(*) FROM customer"), vec!["3"]);
}

#[test]
fn where_follows_three_valued_logic() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE t (n INT, s TEXT, day DATE)");
    ok(&mut d, "INSERT INTO t (n, s, day) VALUES (1, 'a%b', '2026-01-01'), (2, 'axb', '2026-06-01'), (NULL, NULL, NULL), (4, 'A_B', '2027-01-01')");
    let ids = |d: &mut Db, w: &str| q(d, &format!("SELECT id FROM t WHERE {w} ORDER BY id")).join(",");
    assert_eq!(ids(&mut d, "n = NULL"), "");
    assert_eq!(ids(&mut d, "n IS NULL"), "3");
    assert_eq!(ids(&mut d, "n IS NOT NULL"), "1,2,4");
    assert_eq!(ids(&mut d, "NOT (n > 1)"), "1");
    assert_eq!(ids(&mut d, "n > 1 OR n IS NULL"), "2,3,4");
    assert_eq!(ids(&mut d, "n IN (1, 4)"), "1,4");
    assert_eq!(ids(&mut d, "n NOT IN (1, NULL)"), "", "NOT IN with a NULL in the list is never true");
    assert_eq!(ids(&mut d, "n BETWEEN 2 AND 4"), "2,4");
    assert_eq!(ids(&mut d, "n NOT BETWEEN 2 AND 4"), "1");
    assert_eq!(ids(&mut d, "s LIKE 'a%'"), "1,2");
    assert_eq!(ids(&mut d, "s LIKE 'a\\%b'"), "1");
    assert_eq!(ids(&mut d, "s LIKE 'a_b'"), "1,2");
    assert_eq!(ids(&mut d, "s LIKE 'A\\_B'"), "4");
    assert_eq!(ids(&mut d, "s NOT LIKE '%b'"), "4");
    assert_eq!(ids(&mut d, "day >= '2026-06-01'"), "2,4");
    assert_eq!(ids(&mut d, "day < DATE '2026-06-01'"), "1");
    assert_eq!(ids(&mut d, "n % 2 = 0"), "2,4");
    // Text that isn't a number counts as 0 against one, as in MySQL.
    assert_eq!(ids(&mut d, "s > 3"), "");
    assert_eq!(ids(&mut d, "s < 3 AND id < 3"), "1,2");
    assert!(no(&mut d, "SELECT id FROM t WHERE day = 'soon'").contains("timestamp"));
    assert!(no(&mut d, "SELECT id FROM t WHERE n").contains("true or false"));
    assert!(no(&mut d, "SELECT id FROM t WHERE n LIKE 'a'").contains("LIKE"));
    assert!(no(&mut d, "SELECT id FROM t WHERE nope = 1").contains("no column nope"));
    assert!(no(&mut d, "SELECT id FROM t WHERE x.n = 1").contains("no column x.n"));
    assert_eq!(ids(&mut d, "t.n = 1"), "1");
}

#[test]
fn select_order_limit_and_count() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE t (n INT, s TEXT)");
    ok(&mut d, "INSERT INTO t (n, s) VALUES (3, 'c'), (NULL, 'n'), (1, 'a'), (2, 'b'), (1, 'z')");
    assert_eq!(q(&mut d, "SELECT n FROM t ORDER BY n").join(","), "NULL,1,1,2,3", "NULL sorts first");
    assert_eq!(q(&mut d, "SELECT n FROM t ORDER BY n DESC").join(","), "3,2,1,1,NULL");
    assert_eq!(q(&mut d, "SELECT n, s FROM t ORDER BY n, s DESC").join(","), "NULL|n,1|z,1|a,2|b,3|c");
    assert_eq!(q(&mut d, "SELECT s AS k FROM t ORDER BY k LIMIT 2").join(","), "a,b");
    assert_eq!(q(&mut d, "SELECT s FROM t ORDER BY 1 LIMIT 2 OFFSET 1").join(","), "b,c");
    assert_eq!(q(&mut d, "SELECT s FROM t ORDER BY s LIMIT 1, 2").join(","), "b,c");
    assert!(no(&mut d, "SELECT s FROM t ORDER BY 2").contains("ORDER BY 2"));
    assert_eq!(q(&mut d, "SELECT COUNT(*) FROM t WHERE n = 1"), vec!["2"]);
    assert_eq!(q(&mut d, "SELECT COUNT(*) AS c FROM t LIMIT 0"), Vec::<String>::new());
    assert!(no(&mut d, "SELECT COUNT(*), n FROM t").contains("GROUP BY"));
    assert_eq!(q(&mut d, "SELECT n FROM t GROUP BY n ORDER BY n"), vec!["NULL", "1", "2", "3"]);
    // JOIN with no ON pairs every row with every row, as in MySQL.
    assert_eq!(q(&mut d, "SELECT COUNT(*) FROM t JOIN t AS u"), q(&mut d, "SELECT COUNT(*) FROM t CROSS JOIN t AS u"));
    assert!(no(&mut d, "SELECT * FROM t LEFT JOIN t AS u").contains("ON"));
    assert_eq!(q(&mut d, "SELECT UPPER(s) FROM t WHERE id = 1"), vec!["C"]);
    assert_eq!(q(&mut d, "SELECT 1 + 1, ROUND(2.5), 'x'"), vec!["2|3|x"]);
    assert_eq!(q(&mut d, "SELECT ROUND(n / 3, 2) FROM t WHERE id = 1"), vec!["1.00"]);
    assert!(no(&mut d, "SELECT *").contains("FROM"));
}

#[test]
fn sql_reading_edges() {
    let mut d = db();
    ok(&mut d, "create table `Mixed Case` (`Weird Col` int) -- names are case-insensitive");
    ok(&mut d, "INSERT INTO `mixed case` (`weird col`) VALUES (1) /* a comment */");
    assert_eq!(q(&mut d, "select `WEIRD COL` from `MIXED CASE` # another"), vec!["1"]);
    ok(&mut d, "CREATE TABLE s (t TEXT)");
    ok(&mut d, r"INSERT INTO s (t) VALUES ('it''s'), ('back\\slash'), ('new\nline'), ('ünïcödé')");
    assert_eq!(q(&mut d, "SELECT t FROM s ORDER BY id"), vec!["it's", "back\\slash", "new\nline", "ünïcödé"]);
    for bad in ["SELECT 'open", "SELECT `open", "SELECT 1 /* open", "SELEC 1", "SELECT 1 2", "INSERT INTO s VALUES", "SELECT 12abc", "SELECT @", "SELECT ?", "CREATE TABLE ``(x INT)"] {
        assert!(matches!(d.execute(bad), Err(Error::Parse(_))), "parsed: {bad}");
    }
    assert_eq!(d.execute("SELECT @x").unwrap().rows()[0][0], Value::Null, "a variable never set is NULL");
    assert!(d.execute("SELECT 1; SELECT 2").is_err(), "execute takes one statement");
    assert_eq!(d.execute_all("SELECT 1; SELECT 2;").unwrap().len(), 2);
    assert_eq!(q(&mut d, "SELECT -9223372036854775808"), vec!["-9223372036854775808"]);
    assert_eq!(q(&mut d, "SELECT -(-9223372036854775808)"), vec!["9223372036854775808"], "expressions aren't held to 64 bits");
    ok(&mut d, "CREATE TABLE big (n BIGINT)");
    assert!(no(&mut d, "INSERT INTO big (n) VALUES (-(-9223372036854775808))").contains("out of range"));
    assert_eq!(q(&mut d, "SELECT 1.5e2"), vec!["150"]);
}
