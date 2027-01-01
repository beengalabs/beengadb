//! Joins, groups, subqueries, functions, UNION, and indexes.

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

fn one(db: &mut Db, s: &str) -> String {
    let r = q(db, s);
    assert_eq!(r.len(), 1, "{s} gave {r:?}");
    r[0].clone()
}

fn reopen(db: Db) -> Db {
    let m = db.into_medium().unwrap();
    Db::open_on(m).unwrap().0
}

fn shop() -> Db {
    let mut d = db();
    d.execute_all(
        "CREATE TABLE customer (name TEXT NOT NULL, city TEXT);
         CREATE TABLE product (title TEXT NOT NULL, price DECIMAL(8,2) NOT NULL);
         CREATE TABLE orders IN customer (placed DATE NOT NULL, note TEXT);
         CREATE TABLE line IN orders ALSO product (qty INT NOT NULL DEFAULT 1);
         INSERT INTO customer (name, city) VALUES ('ann', 'oslo'), ('bob', 'rome'), ('cat', NULL), ('dan', 'oslo');
         INSERT INTO product (title, price) VALUES ('pen', 1.50), ('ink', 4.25), ('pad', 2.00);
         INSERT INTO orders (customer_id, placed, note) VALUES (1, '2026-01-05', 'a1'), (2, '2026-01-31', NULL), (1, '2026-02-10', 'a2'), (3, '2026-03-01', 'c1');
         INSERT INTO line (orders_id, product_id, qty) VALUES (1, 1, 2), (1, 2, 1), (2, 1, 5), (3, 3, 1), (3, 1, 1), (4, 2, 3);",
    )
    .unwrap();
    d
}

#[test]
fn joins() {
    let mut d = shop();
    // Inner join, written both ways.
    let a = q(&mut d, "SELECT c.name, o.id FROM customer c JOIN orders o ON o.customer_id = c.id ORDER BY o.id");
    let b = q(&mut d, "SELECT c.name, o.id FROM customer c, orders o WHERE o.customer_id = c.id ORDER BY o.id");
    assert_eq!(a, vec!["ann|1", "bob|2", "ann|3", "cat|4"]);
    assert_eq!(a, b);
    // LEFT JOIN keeps customers with no orders, with NULLs.
    assert_eq!(
        q(&mut d, "SELECT c.name, o.id FROM customer c LEFT JOIN orders o ON o.customer_id = c.id ORDER BY c.id, o.id"),
        vec!["ann|1", "ann|3", "bob|2", "cat|4", "dan|NULL"]
    );
    // Customers with no orders.
    assert_eq!(q(&mut d, "SELECT c.name FROM customer c LEFT JOIN orders o ON o.customer_id = c.id WHERE o.id IS NULL"), vec!["dan"]);
    // A condition in ON on the kept side of a LEFT JOIN keeps every left row.
    assert_eq!(
        q(&mut d, "SELECT c.name, o.id FROM customer c LEFT JOIN orders o ON o.customer_id = c.id AND c.city = 'oslo' ORDER BY c.id, o.id"),
        vec!["ann|1", "ann|3", "bob|NULL", "cat|NULL", "dan|NULL"]
    );
    // A condition in ON keeps the left row; the same in WHERE drops it.
    assert_eq!(q(&mut d, "SELECT c.name, o.id FROM customer c LEFT JOIN orders o ON o.customer_id = c.id AND o.note = 'a2' ORDER BY c.id").len(), 4);
    assert_eq!(q(&mut d, "SELECT c.name, o.id FROM customer c LEFT JOIN orders o ON o.customer_id = c.id WHERE o.note = 'a2'"), vec!["ann|3"]);
    // Three tables, through the owner and the link.
    assert_eq!(
        q(&mut d, "SELECT c.name, p.title, l.qty FROM customer c JOIN orders o ON o.customer_id = c.id JOIN line l ON l.orders_id = o.id JOIN product p ON p.id = l.product_id WHERE c.name = 'ann' ORDER BY l.id"),
        vec!["ann|pen|2", "ann|ink|1", "ann|pad|1", "ann|pen|1"]
    );
    // A table joined to itself needs aliases; a column in both needs a table.
    assert_eq!(q(&mut d, "SELECT a.name, b.name FROM customer a JOIN customer b ON a.city = b.city AND a.id < b.id"), vec!["ann|dan"]);
    assert!(no(&mut d, "SELECT name FROM customer JOIN customer ON 1 = 1").contains("twice"));
    assert!(no(&mut d, "SELECT id FROM customer c JOIN orders o ON o.customer_id = c.id").contains("more than one table"));
    assert_eq!(q(&mut d, "SELECT COUNT(*) FROM customer CROSS JOIN product"), vec!["12"]);
    assert_eq!(q(&mut d, "SELECT COUNT(*) FROM customer a JOIN customer b USING (city)"), vec!["5"]);
    assert!(no(&mut d, "SELECT 1 FROM customer a RIGHT JOIN orders o ON 1 = 1").contains("LEFT JOIN"));
    assert!(no(&mut d, "SELECT 1 FROM customer a, orders o JOIN line l ON a.id = l.id").contains("its own join"));
    // SELECT t.* and * over a join.
    assert_eq!(one(&mut d, "SELECT p.* FROM line l JOIN product p ON p.id = l.product_id WHERE l.id = 2"), "2|ink|4.25");
    assert_eq!(ok(&mut d, "SELECT * FROM orders o JOIN customer c ON c.id = o.customer_id LIMIT 1").rows()[0].len(), 4 + 3);
}

#[test]
fn groups() {
    let mut d = shop();
    assert_eq!(
        q(&mut d, "SELECT orders_id, COUNT(*), SUM(qty), MIN(qty), MAX(qty), AVG(qty) FROM line GROUP BY orders_id ORDER BY orders_id"),
        vec!["1|2|3|1|2|1.5000", "2|1|5|5|5|5.0000", "3|2|2|1|1|1.0000", "4|1|3|3|3|3.0000"]
    );
    // Money stays exact: a sum keeps the column's digits, an average adds four.
    assert_eq!(one(&mut d, "SELECT SUM(price), AVG(price) FROM product"), "7.75|2.583333");
    assert_eq!(one(&mut d, "SELECT COUNT(DISTINCT product_id), COUNT(*) FROM line"), "3|6");
    assert_eq!(q(&mut d, "SELECT city, COUNT(*) FROM customer GROUP BY city ORDER BY city"), vec!["NULL|1", "oslo|2", "rome|1"]);
    assert_eq!(q(&mut d, "SELECT city, COUNT(*) AS n FROM customer GROUP BY city HAVING n > 1"), vec!["oslo|2"]);
    assert_eq!(q(&mut d, "SELECT city, COUNT(*) FROM customer GROUP BY 1 HAVING COUNT(*) = 1 ORDER BY 1"), vec!["NULL|1", "rome|1"]);
    assert_eq!(q(&mut d, "SELECT YEAR(placed) * 100 + MONTH(placed) AS ym, COUNT(*) FROM orders GROUP BY ym ORDER BY ym"), vec!["202601|2", "202602|1", "202603|1"]);
    // With no rows: COUNT is 0, the rest NULL; one row all the same.
    assert_eq!(one(&mut d, "SELECT COUNT(*), SUM(qty), MAX(qty) FROM line WHERE qty > 100"), "0|NULL|NULL");
    assert!(q(&mut d, "SELECT orders_id, COUNT(*) FROM line WHERE qty > 100 GROUP BY orders_id").is_empty());
    // A column that isn't grouped on is refused, unless its table's id is.
    assert!(no(&mut d, "SELECT city, name FROM customer GROUP BY city").contains("isn't in GROUP BY"));
    assert_eq!(q(&mut d, "SELECT c.id, c.name, COUNT(o.id) FROM customer c LEFT JOIN orders o ON o.customer_id = c.id GROUP BY c.id ORDER BY c.id"), vec!["1|ann|2", "2|bob|1", "3|cat|1", "4|dan|0"]);
    assert_eq!(q(&mut d, "SELECT city, ANY_VALUE(name) FROM customer WHERE city = 'rome' GROUP BY city"), vec!["rome|bob"]);
    // Or a unique index whose columns are all grouped and NOT NULL, as in MySQL;
    // a unique index on a column that may be NULL doesn't do.
    ok(&mut d, "CREATE TABLE code (k TEXT NOT NULL, k2 TEXT, label TEXT, UNIQUE INDEX by_k (k), UNIQUE INDEX by_k2 (k2))");
    ok(&mut d, "INSERT INTO code (k, k2, label) VALUES ('a', 'x', 'one'), ('b', NULL, 'two')");
    assert_eq!(q(&mut d, "SELECT k, label, COUNT(*) FROM code GROUP BY k ORDER BY k"), vec!["a|one|1", "b|two|1"]);
    assert!(no(&mut d, "SELECT k2, label FROM code GROUP BY k2").contains("isn't in GROUP BY"));
    // ... and what equalities carry on, as MySQL 9.5 has it (the same rule is
    // checked against MySQL 9.5).
    let mut d = shop();
    let fine = [
        "SELECT o.id, c.name FROM orders o JOIN customer c ON c.id = o.customer_id GROUP BY o.id",
        "SELECT l.id, p.title, c.name FROM line l JOIN orders o ON o.id = l.orders_id JOIN customer c ON c.id = o.customer_id JOIN product p ON p.id = l.product_id GROUP BY l.id",
        "SELECT city, name FROM customer WHERE id = 2 GROUP BY city",
        "SELECT o.id, c.name FROM orders o LEFT JOIN customer c ON c.id = o.customer_id GROUP BY o.id",
        "SELECT c.id, o.note FROM customer c LEFT JOIN orders o ON o.id = 1 GROUP BY c.id",
        "SELECT o.id, l.qty FROM customer c LEFT JOIN (orders o LEFT JOIN line l ON l.id = o.id) ON o.id = c.id GROUP BY o.id",
        "SELECT t.k, t.n FROM (SELECT customer_id AS k, COUNT(*) AS n FROM orders GROUP BY customer_id) t GROUP BY t.k",
        "SELECT t.oid, t.name FROM (SELECT o.id AS oid, c.name FROM orders o JOIN customer c ON c.id = o.customer_id) t GROUP BY t.oid",
        "SELECT t.cid, t.name FROM (SELECT id AS cid, name FROM customer) t GROUP BY t.cid",
        "SELECT DISTINCT c.id, COUNT(*) FROM customer c JOIN orders o ON o.customer_id = c.id GROUP BY c.id ORDER BY c.name",
        "SELECT DISTINCT city FROM customer ORDER BY UPPER(city)",
        // IN with one value is an equality; a LEFT JOIN that WHERE takes NULLs out of is an inner join
        "SELECT title, MAX(id) FROM product WHERE title IN ('pen')",
        "SELECT c.city, o.note, COUNT(*) FROM customer c LEFT JOIN orders o ON o.customer_id = c.id AND c.city = 'oslo' WHERE o.id > 0 GROUP BY o.note",
        "SELECT c.name, o.id FROM customer c LEFT JOIN orders o ON o.customer_id = c.id WHERE o.id IS NOT NULL GROUP BY o.id",
        "SELECT c.name, o.id FROM customer c LEFT JOIN orders o ON o.customer_id = c.id WHERE NOT (o.id IS NULL) GROUP BY o.id",
        "SELECT c.name, o.id FROM customer c LEFT JOIN orders o ON o.customer_id = c.id WHERE o.id > 3 OR o.id < 1 GROUP BY o.id",
        "SELECT c.name, o.id FROM customer c LEFT JOIN orders o ON o.customer_id = c.id WHERE o.id IN (SELECT id FROM orders) GROUP BY o.id",
        "SELECT note, COUNT(*) FROM orders WHERE NOT ('x' <> note)",
        "SELECT DISTINCT name, COUNT(*) FROM customer GROUP BY name, NAME ORDER BY COUNT(*) DESC",
    ];
    for s in fine {
        ok(&mut d, s);
    }
    let refused = [
        // the other way along a join, or from the side a LEFT JOIN fills with NULLs
        "SELECT c.id, o.note FROM orders o JOIN customer c ON c.id = o.customer_id GROUP BY c.id",
        "SELECT o.id, c.name FROM customer c LEFT JOIN orders o ON o.customer_id = c.id GROUP BY o.id",
        // ON reads a kept-side column that isn't grouped on
        "SELECT c.name, o.note FROM customer c LEFT JOIN orders o ON o.id = c.id AND o.note = c.city GROUP BY c.name",
        "SELECT city, name FROM customer WHERE id = 2 OR id = 3 GROUP BY city",
        "SELECT title, MAX(id) FROM product WHERE title IN ('pen', 'ink')",
        "SELECT c.city, o.note, COUNT(*) FROM customer c LEFT JOIN orders o ON o.customer_id = c.id AND c.city = 'oslo' WHERE COALESCE(o.id, 0) >= 0 GROUP BY o.note",
        "SELECT c.city, o.note, COUNT(*) FROM customer c LEFT JOIN orders o ON o.customer_id = c.id AND c.city = 'oslo' WHERE o.id IS NULL GROUP BY o.note",
        "SELECT c.name, o.id FROM customer c LEFT JOIN orders o ON o.customer_id = c.id WHERE o.id > 3 OR c.id < 1 GROUP BY o.id",
        "SELECT c.name, o.id FROM customer c LEFT JOIN orders o ON o.customer_id = c.id WHERE o.id NOT IN (SELECT id FROM orders) GROUP BY o.id",
        "SELECT c.name, o.id FROM customer c LEFT JOIN orders o ON o.customer_id = c.id WHERE IFNULL(o.id, 1) > 0 GROUP BY o.id",
        "SELECT note, COUNT(*) FROM orders WHERE NOT (note = 'x')",
        "SELECT id + 0, name FROM customer GROUP BY id + 0",
        "SELECT t.n, t.k FROM (SELECT customer_id AS k, COUNT(*) AS n FROM orders GROUP BY customer_id) t GROUP BY t.n",
        "SELECT t.name, t.city FROM (SELECT id AS cid, name, city FROM customer) t GROUP BY t.name",
        // RAND() differs row to row (MySQL takes it as fixed here; this is stricter)
        "SELECT t.id, t.r FROM (SELECT id, RAND() AS r FROM customer) t GROUP BY t.id",
        "SELECT t.id, t.name FROM (SELECT id, name FROM customer UNION SELECT id, title FROM product) t GROUP BY t.id",
        // DISTINCT: ORDER BY reads only what's shown, keys or not
        "SELECT DISTINCT id, name FROM customer ORDER BY city",
        "SELECT DISTINCT o.id FROM orders o JOIN customer c ON c.id = o.customer_id ORDER BY c.name",
        "SELECT DISTINCT COUNT(*) FROM orders GROUP BY customer_id ORDER BY customer_id",
    ];
    for s in refused {
        let e = no(&mut d, s);
        assert!(e.contains("GROUP BY") || e.contains("DISTINCT"), "{s}: {e}");
    }
    assert!(no(&mut d, "SELECT name FROM customer WHERE COUNT(*) > 1").contains("aggregates go in"));
    assert!(no(&mut d, "SELECT SUM(COUNT(*)) FROM customer").contains("inside another"));
    assert!(no(&mut d, "SELECT SUM(name) FROM customer").contains("arithmetic"));
    // A sum of whole numbers doesn't wrap at 64 bits.
    ok(&mut d, "CREATE TABLE big (n BIGINT)");
    ok(&mut d, "INSERT INTO big (n) VALUES (9000000000000000000), (9000000000000000000)");
    assert_eq!(one(&mut d, "SELECT SUM(n) FROM big"), "18000000000000000000");
    // ORDER BY an aggregate, and DISTINCT.
    assert_eq!(q(&mut d, "SELECT product_id FROM line GROUP BY product_id ORDER BY SUM(qty) DESC, product_id"), vec!["1", "2", "3"]);
    assert_eq!(q(&mut d, "SELECT DISTINCT city FROM customer ORDER BY city"), vec!["NULL", "oslo", "rome"]);
    assert!(no(&mut d, "SELECT DISTINCT city FROM customer ORDER BY name").contains("DISTINCT"));
}

#[test]
fn subqueries() {
    let mut d = shop();
    assert_eq!(one(&mut d, "SELECT (SELECT MAX(price) FROM product)"), "4.25");
    assert_eq!(q(&mut d, "SELECT title FROM product WHERE price > (SELECT AVG(price) FROM product)"), vec!["ink"]);
    assert!(no(&mut d, "SELECT (SELECT price FROM product)").contains("3 rows"));
    assert!(no(&mut d, "SELECT (SELECT id, title FROM product)").contains("one column"));
    assert_eq!(q(&mut d, "SELECT name FROM customer WHERE id IN (SELECT customer_id FROM orders) ORDER BY name"), vec!["ann", "bob", "cat"]);
    assert_eq!(q(&mut d, "SELECT name FROM customer WHERE id NOT IN (SELECT customer_id FROM orders)"), vec!["dan"]);
    // NOT IN a list holding NULL is never true.
    assert!(q(&mut d, "SELECT name FROM customer WHERE city NOT IN (SELECT city FROM customer WHERE id > 2)").is_empty());
    // Correlated: each customer's own orders.
    assert_eq!(q(&mut d, "SELECT name FROM customer c WHERE EXISTS (SELECT 1 FROM orders o WHERE o.customer_id = c.id AND o.note IS NULL)"), vec!["bob"]);
    assert_eq!(q(&mut d, "SELECT name, (SELECT COUNT(*) FROM orders o WHERE o.customer_id = c.id) FROM customer c ORDER BY id"), vec!["ann|2", "bob|1", "cat|1", "dan|0"]);
    assert_eq!(q(&mut d, "SELECT name FROM customer c WHERE NOT EXISTS (SELECT 1 FROM orders o WHERE o.customer_id = c.id)"), vec!["dan"]);
    // In FROM, with a name.
    assert_eq!(q(&mut d, "SELECT t.n, COUNT(*) FROM (SELECT customer_id, COUNT(*) AS n FROM orders GROUP BY customer_id) AS t GROUP BY t.n ORDER BY t.n"), vec!["1|2", "2|1"]);
    assert!(no(&mut d, "SELECT * FROM (SELECT 1)").contains("needs a name"));
    assert!(no(&mut d, "SELECT * FROM customer c, (SELECT c.id) AS t").contains("no column c.id"));
    // A grouped query's subquery reads its groups.
    assert_eq!(q(&mut d, "SELECT customer_id, (SELECT name FROM customer c WHERE c.id = o.customer_id) FROM orders o GROUP BY customer_id ORDER BY 1"), vec!["1|ann", "2|bob", "3|cat"]);
}

#[test]
fn functions_and_expressions() {
    let mut d = shop();
    assert_eq!(one(&mut d, "SELECT COALESCE(NULL, NULL, 3), IFNULL(NULL, 'x'), NULLIF(2, 2), IF(1 < 2, 'y', 'n')"), "3|x|NULL|y");
    assert_eq!(one(&mut d, "SELECT CONCAT('a', 1, 'b'), CONCAT('a', NULL), CONCAT_WS('-', 'a', NULL, 'b')"), "a1b|NULL|a-b");
    assert_eq!(one(&mut d, "SELECT UPPER('héllo'), LENGTH('héllo'), CHAR_LENGTH('héllo'), REVERSE('abc')"), "HÉLLO|6|5|cba");
    assert_eq!(one(&mut d, "SELECT SUBSTRING('abcdef', 2, 3), SUBSTRING('abcdef', -2), SUBSTRING('abcdef' FROM 3), LEFT('abc', 2), RIGHT('abc', 2)"), "bcd|ef|cdef|ab|bc");
    assert_eq!(one(&mut d, "SELECT TRIM('  x  '), LTRIM('  x'), TRIM(LEADING 'a' FROM 'aaxa'), REPLACE('a.b.c', '.', '/'), LPAD('7', 3, '0')"), "x|x|xa|a/b/c|007");
    assert_eq!(one(&mut d, "SELECT ABS(-2.5), CEIL(1.2), FLOOR(-1.2), ROUND(2.345, 2), TRUNCATE(2.349, 2), MOD(7, 3), 7 DIV 2, SIGN(-3)"), "2.5|2|-2|2.35|2.34|1|3|-1");
    assert_eq!(one(&mut d, "SELECT GREATEST(1, 5, 3), LEAST('b', 'a'), GREATEST(1, NULL)"), "5|a|NULL");
    assert_eq!(one(&mut d, "SELECT CASE WHEN 1 > 2 THEN 'a' WHEN 2 > 1 THEN 'b' END, CASE 3 WHEN 1 THEN 'x' ELSE 'y' END"), "b|y");
    assert_eq!(one(&mut d, "SELECT CAST('12' AS SIGNED), CAST(2.5 AS SIGNED), CAST(1.005 AS DECIMAL(5,2)), CAST(12 AS CHAR), CAST('2026-03-04 10:11:12' AS DATE)"), "12|3|1.01|12|2026-03-04");
    assert!(no(&mut d, "SELECT CAST('12abc' AS SIGNED)").contains("can't be made"));
    // Dates: month ends stay in their month, as in MySQL.
    assert_eq!(one(&mut d, "SELECT DATE_ADD('2024-01-31', INTERVAL 1 MONTH), DATE '2024-02-29' + INTERVAL 1 YEAR, DATE_SUB(DATE '2026-03-01', INTERVAL 1 DAY)"), "2024-02-29|2025-02-28|2026-02-28");
    assert_eq!(one(&mut d, "SELECT TIMESTAMP '2026-01-01 23:30:00' + INTERVAL 45 MINUTE, DATEDIFF('2026-03-01', '2026-02-01')"), "2026-01-02 00:15:00|28");
    assert_eq!(one(&mut d, "SELECT YEAR('2026-07-04'), MONTH('2026-07-04'), DAY('2026-07-04'), DAYOFWEEK('2026-07-04'), QUARTER('2026-07-04'), HOUR('2026-07-04 13:14:15')"), "2026|7|4|7|3|13");
    assert_eq!(one(&mut d, "SELECT EXTRACT(YEAR FROM DATE '2026-07-04'), DATE('2026-07-04 13:14:15')"), "2026|2026-07-04");
    assert!(no(&mut d, "SELECT DATE_ADD('9999-12-31', INTERVAL 1 DAY)").contains("out of range"));
    // NOW() is the same everywhere in a statement.
    assert_eq!(one(&mut d, "SELECT NOW() = CURRENT_TIMESTAMP, CURDATE() = DATE(NOW())"), "1|1");
    assert!(no(&mut d, "SELECT FOO(1)").contains("isn't a function"));
    assert!(no(&mut d, "SELECT UPPER('a', 'b')").contains("takes 1"));
    // Column names are the text as written, as in MySQL.
    match ok(&mut d, "SELECT 1+1, COUNT(*), title FROM product GROUP BY title LIMIT 1") {
        Output::Rows { columns, .. } => assert_eq!(columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), vec!["1+1", "COUNT(*)", "title"]),
        _ => panic!(),
    }
}

#[test]
fn union_and_order() {
    let mut d = shop();
    assert_eq!(q(&mut d, "SELECT city FROM customer WHERE city IS NOT NULL UNION SELECT title FROM product ORDER BY 1"), vec!["ink", "oslo", "pad", "pen", "rome"]);
    assert_eq!(q(&mut d, "SELECT city FROM customer UNION ALL SELECT city FROM customer").len(), 8);
    assert_eq!(q(&mut d, "SELECT name AS x FROM customer UNION SELECT title FROM product ORDER BY x DESC LIMIT 2"), vec!["pen", "pad"]);
    assert!(no(&mut d, "SELECT 1 UNION SELECT 1, 2").contains("columns"));
    assert_eq!(q(&mut d, "(SELECT name FROM customer ORDER BY name DESC LIMIT 1) UNION ALL (SELECT title FROM product ORDER BY title LIMIT 1)"), vec!["dan", "ink"]);
}

#[test]
fn changes_with_queries() {
    let mut d = shop();
    // INSERT ... SELECT, UPDATE and DELETE with subqueries.
    ok(&mut d, "CREATE TABLE city_count (city TEXT, n INT)");
    assert_eq!(ok(&mut d, "INSERT INTO city_count (city, n) SELECT city, COUNT(*) FROM customer WHERE city IS NOT NULL GROUP BY city"), Output::Done { affected: 2, last_id: Some(1), matched: 2 });
    assert_eq!(q(&mut d, "SELECT city, n FROM city_count ORDER BY city"), vec!["oslo|2", "rome|1"]);
    ok(&mut d, "UPDATE product SET price = price + 1 WHERE id IN (SELECT product_id FROM line WHERE qty >= 3)");
    assert_eq!(q(&mut d, "SELECT price FROM product ORDER BY id"), vec!["2.50", "5.25", "2.00"]);
    // Every SET sees the table as it was before the statement.
    ok(&mut d, "UPDATE product SET price = (SELECT MAX(price) FROM product)");
    assert_eq!(q(&mut d, "SELECT DISTINCT price FROM product"), vec!["5.25"]);
    assert_eq!(ok(&mut d, "DELETE FROM city_count WHERE n < (SELECT MAX(n) FROM city_count)"), Output::Done { affected: 1, last_id: None, matched: 1 });
    assert!(no(&mut d, "UPDATE product SET price = SUM(price)").contains("aggregates"));
    // After reopening, everything is as it was.
    let before = q(&mut d, "SELECT * FROM product ORDER BY id");
    let mut d = reopen(d);
    assert_eq!(q(&mut d, "SELECT * FROM product ORDER BY id"), before);
}

#[test]
fn indexes() {
    let mut d = shop();
    ok(&mut d, "CREATE TABLE person (email TEXT, team INT, age INT, UNIQUE INDEX by_email (email), INDEX by_team_age (team, age))");
    ok(&mut d, "INSERT INTO person (email, team, age) VALUES ('a@x', 1, 30), ('b@x', 1, 40), ('c@x', 2, 30), (NULL, 2, 50), (NULL, 3, NULL)");
    // A unique index refuses a repeat, on INSERT and on UPDATE, and changes nothing.
    assert!(no(&mut d, "INSERT INTO person (email) VALUES ('a@x')").contains("unique"));
    assert!(no(&mut d, "INSERT INTO person (email) VALUES ('z@x'), ('z@x')").contains("unique"));
    assert!(no(&mut d, "UPDATE person SET email = 'a@x' WHERE id = 2").contains("unique"));
    assert_eq!(one(&mut d, "SELECT COUNT(*) FROM person"), "5");
    assert_eq!(one(&mut d, "SELECT email FROM person WHERE id = 2"), "b@x");
    // Changing a row to its own value is fine; NULLs never clash.
    ok(&mut d, "UPDATE person SET email = 'b@x' WHERE id = 2");
    ok(&mut d, "INSERT INTO person (email) VALUES (NULL)");
    // A unique index on repeated values can't be made.
    assert!(no(&mut d, "CREATE UNIQUE INDEX one_team ON person (team)").contains("more than one row"));
    ok(&mut d, "CREATE INDEX by_age ON person (age)");
    assert!(no(&mut d, "CREATE INDEX by_age ON person (team)").contains("already has"));
    ok(&mut d, "CREATE INDEX IF NOT EXISTS by_age ON person (team)");
    assert!(no(&mut d, "CREATE INDEX x ON person (nope)").contains("no column"));
    // The index is used, and gives the same rows as reading every row.
    let plan = q(&mut d, "EXPLAIN SELECT * FROM person WHERE team = 1 AND age > 35").join("\n");
    assert!(plan.contains("index by_team_age, 1 column(s) equal, a range"), "{plan}");
    assert_eq!(q(&mut d, "SELECT id FROM person WHERE team = 1 AND age > 35"), vec!["2"]);
    assert!(q(&mut d, "EXPLAIN SELECT * FROM person WHERE email = 'c@x'").join("\n").contains("index by_email"));
    assert!(q(&mut d, "EXPLAIN SELECT * FROM line WHERE product_id = 1").join("\n").contains("index product_id"));
    assert!(q(&mut d, "EXPLAIN SELECT * FROM orders WHERE customer_id = 1").join("\n").contains("stored together"));
    assert!(q(&mut d, "EXPLAIN SELECT * FROM line l JOIN product p ON p.id = l.product_id").join("\n").contains("by id"));
    // SHOW INDEX lists them, with the id first.
    let shown = q(&mut d, "SHOW INDEX FROM person");
    assert!(shown[0].contains("PRIMARY") && shown.iter().any(|r| r.contains("by_team_age|2|age")), "{shown:?}");
    // The link's index comes with ALSO and can't be dropped; others can.
    assert!(no(&mut d, "DROP INDEX product_id ON line").contains("ALSO"));
    ok(&mut d, "DROP INDEX by_age ON person");
    assert!(no(&mut d, "DROP INDEX by_age ON person").contains("no index"));
    // A refused statement in a transaction takes back only itself, index included.
    ok(&mut d, "BEGIN");
    ok(&mut d, "INSERT INTO person (email) VALUES ('t@x')");
    assert!(no(&mut d, "INSERT INTO person (email) VALUES ('u@x'), ('a@x')").contains("unique"));
    ok(&mut d, "INSERT INTO person (email) VALUES ('u@x')");
    ok(&mut d, "ROLLBACK");
    ok(&mut d, "INSERT INTO person (email) VALUES ('t@x'), ('u@x')");
    // After reopening, the indexes are there and still unique.
    let mut d = reopen(d);
    assert!(no(&mut d, "INSERT INTO person (email) VALUES ('t@x')").contains("unique"));
    assert!(q(&mut d, "EXPLAIN SELECT * FROM person WHERE team = 2").join("\n").contains("by_team_age"));
    assert!(!q(&mut d, "SHOW INDEX FROM person").join("\n").contains("by_age"));
    // CREATE and DROP INDEX in a transaction are taken back by ROLLBACK.
    ok(&mut d, "BEGIN");
    ok(&mut d, "CREATE INDEX tmp ON person (team)");
    ok(&mut d, "DROP INDEX by_team_age ON person");
    ok(&mut d, "ROLLBACK");
    let shown = q(&mut d, "SHOW INDEX FROM person").join("\n");
    assert!(!shown.contains("tmp") && shown.contains("by_team_age"), "{shown}");
    ok(&mut d, "CREATE INDEX tmp ON person (team)");
    // Dropping the table takes its indexes; a new table of the same name starts clean.
    ok(&mut d, "DROP TABLE person");
    ok(&mut d, "CREATE TABLE person (email TEXT)");
    ok(&mut d, "INSERT INTO person (email) VALUES ('a@x'), ('a@x')");
}

/// A small random number generator, so runs repeat.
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

/// Reading through an index or a join method gives the same rows as reading
/// every row: the same random queries on a database with indexes and on one
/// without, and joins on plain columns against joins the engine can't speed up.
#[test]
fn index_reads_match_full_reads() {
    let mut rng = Rng(0x5eed_1234);
    let mut with = db();
    let mut without = db();
    let ddl = "CREATE TABLE g (label TEXT NOT NULL); CREATE TABLE t IN g (a INT, b TEXT, c DECIMAL(6,2), d DATE)";
    with.execute_all(ddl).unwrap();
    without.execute_all(ddl).unwrap();
    with.execute_all("CREATE INDEX ab ON t (a, b); CREATE INDEX c ON t (c); CREATE INDEX d ON t (d); CREATE INDEX b ON t (b)").unwrap();
    for g in 0..20 {
        let s = format!("INSERT INTO g (label) VALUES ('g{g}')");
        ok(&mut with, &s);
        ok(&mut without, &s);
    }
    let val = |rng: &mut Rng, col: &str| -> String {
        if rng.below(8) == 0 {
            return "NULL".into();
        }
        match col {
            "a" => format!("{}", rng.below(12) as i64 - 3),
            "b" => format!("'{}'", ["x", "y", "z", "xy", ""][rng.below(5) as usize]),
            "c" => format!("{}.{:02}", rng.below(20), rng.below(4) * 25),
            _ => format!("'2026-01-{:02}'", 1 + rng.below(9)),
        }
    };
    for _ in 0..400 {
        let s = format!(
            "INSERT INTO t (g_id, a, b, c, d) VALUES ({}, {}, {}, {}, {})",
            1 + rng.below(20),
            val(&mut rng, "a"),
            val(&mut rng, "b"),
            val(&mut rng, "c"),
            val(&mut rng, "d")
        );
        ok(&mut with, &s);
        ok(&mut without, &s);
    }
    let ops = ["=", "<", "<=", ">", ">="];
    let mut used_index = 0;
    let mut changes = 0;
    for n in 0..1500 {
        // Every 25 queries, change rows the same way in both: indexed values,
        // deletes, inserts, owners, and changes that are rolled back.
        if n % 25 == 24 {
            let x = rng.below(420);
            let stmts: Vec<String> = match rng.below(7) {
                0 => vec![format!("UPDATE t SET a = {} WHERE id BETWEEN {x} AND {}", val(&mut rng, "a"), x + 5)],
                1 => vec![format!("UPDATE t SET b = {}, c = {} WHERE a = {}", val(&mut rng, "b"), val(&mut rng, "c"), val(&mut rng, "a"))],
                2 => vec![format!("DELETE FROM t WHERE id IN ({x}, {})", rng.below(420))],
                3 => vec![format!("INSERT INTO t (g_id, a, b, c, d) VALUES ({}, {}, {}, {}, {})", 1 + rng.below(20), val(&mut rng, "a"), val(&mut rng, "b"), val(&mut rng, "c"), val(&mut rng, "d"))],
                4 => vec![format!("UPDATE t SET g_id = {} WHERE id BETWEEN {x} AND {}", 1 + rng.below(20), x + 3)],
                5 => vec![
                    "BEGIN".into(),
                    format!("UPDATE t SET d = {}, a = {} WHERE b = {}", val(&mut rng, "d"), val(&mut rng, "a"), val(&mut rng, "b")),
                    format!("DELETE FROM t WHERE c < {}", val(&mut rng, "c")),
                    format!("INSERT INTO t (g_id, a, b) VALUES (1, {}, {})", val(&mut rng, "a"), val(&mut rng, "b")),
                    "ROLLBACK".into(),
                ],
                _ => vec![format!("UPDATE t SET a = a + 1, b = CONCAT(b, 'x') WHERE d >= {}", val(&mut rng, "d"))],
            };
            for st in &stmts {
                let a = with.execute(st).map(|o| format!("{o:?}")).map_err(|e| e.to_string());
                let b = without.execute(st).map(|o| format!("{o:?}")).map_err(|e| e.to_string());
                assert_eq!(a, b, "change: {st}");
            }
            changes += 1;
        }
        let mut conds = Vec::new();
        // Values the column's type can't hold still compare with its values:
        // a fraction for a whole number, too many digits for a decimal, a
        // number past the type's range, below zero for an id, a time for a date.
        let outside = |rng: &mut Rng, col: &str| -> String {
            match col {
                "a" => ["2.5", "-0.5", "99999999999", "-99999999999", "1e30"][rng.below(5) as usize].to_string(),
                "c" => ["7.125", "-1", "100000.00", "12.345"][rng.below(4) as usize].to_string(),
                "d" => ["'2026-01-04 12:00:00'", "'2026-01-05 00:00:00.5'"][rng.below(2) as usize].to_string(),
                "b" => "'x'".to_string(),
                _ => ["-1", "3.5", "99999999999999999999"][rng.below(3) as usize].to_string(),
            }
        };
        for _ in 0..1 + rng.below(3) {
            let col = ["a", "b", "c", "d", "g_id", "id"][rng.below(6) as usize];
            let v = match col {
                _ if rng.below(5) == 0 => outside(&mut rng, col),
                "g_id" | "id" => format!("{}", rng.below(30)),
                c => val(&mut rng, c),
            };
            conds.push(match rng.below(5) {
                0 => format!("{col} BETWEEN {v} AND {}", match col {
                    _ if rng.below(5) == 0 => outside(&mut rng, col),
                    "g_id" | "id" => format!("{}", rng.below(30)),
                    c => val(&mut rng, c),
                }),
                1 => format!("{col} IN ({v}, {})", match col {
                    "g_id" | "id" => format!("{}", rng.below(30)),
                    c => val(&mut rng, c),
                }),
                2 if col == "a" => format!("{col} = '{}'", rng.below(5)), // text for a number column
                _ => format!("{col} {} {v}", ops[rng.below(5) as usize]),
            });
        }
        let sql = format!("SELECT id FROM t WHERE {} ORDER BY id", conds.join(" AND "));
        let a = with.execute(&sql).map(|o| o.rows().to_vec()).map_err(|e| e.to_string());
        let b = without.execute(&sql).map(|o| o.rows().to_vec()).map_err(|e| e.to_string());
        assert_eq!(a.is_ok(), b.is_ok(), "query {n}: {sql}\nwith: {a:?}\nwithout: {b:?}");
        if let (Ok(a), Ok(b)) = (&a, &b) {
            assert_eq!(a, b, "query {n}: {sql}");
        }
        if q(&mut with, &format!("EXPLAIN {sql}")).join("\n").contains("index") {
            used_index += 1;
        }
    }
    assert!(used_index > 500, "only {used_index} of 1500 queries used an index");
    assert_eq!(changes, 60);
    // Every row is in each index once, under its values now.
    let all = q(&mut without, "SELECT id, a, b, c, d FROM t ORDER BY id");
    assert_eq!(q(&mut with, "SELECT id, a, b, c, d FROM t ORDER BY id"), all);
    for (sql, col) in [("a > -100 OR a <= -100", "a"), ("b >= ''", "b"), ("c >= 0", "c"), ("d >= '0001-01-01'", "d")] {
        let s = format!("SELECT id FROM t WHERE {sql} ORDER BY id");
        assert_eq!(q(&mut with, &s), q(&mut without, &s), "{col}");
    }
    // Joins: by id, owner and index, against a condition no method can use.
    for (fast, slow) in [
        ("SELECT t.id, g.id FROM t JOIN g ON g.id = t.g_id", "SELECT t.id, g.id FROM t JOIN g ON g.id + 0 = t.g_id + 0"),
        ("SELECT g.id, t.id FROM g JOIN t ON t.g_id = g.id", "SELECT g.id, t.id FROM g JOIN t ON t.g_id + 0 = g.id + 0"),
        ("SELECT x.id, y.id FROM t x JOIN t y ON y.c = x.c", "SELECT x.id, y.id FROM t x JOIN t y ON y.c + 0 = x.c + 0"),
        ("SELECT x.id, y.id FROM t x LEFT JOIN t y ON y.b = x.b AND y.a > x.a", "SELECT x.id, y.id FROM t x LEFT JOIN t y ON CONCAT(y.b, '') = CONCAT(x.b, '') AND y.a > x.a"),
        ("SELECT x.id, y.id FROM t x JOIN t y ON y.d = x.d", "SELECT x.id, y.id FROM t x JOIN t y ON DATEDIFF(y.d, x.d) = 0"),
    ] {
        let order = " ORDER BY 1, 2";
        for d in [&mut with, &mut without] {
            let a = q(d, &format!("{fast}{order}"));
            let b = q(d, &format!("{slow}{order}"));
            assert_eq!(a, b, "{fast}");
            assert!(!a.is_empty());
        }
        assert!(!q(&mut with, &format!("EXPLAIN {fast}")).join("\n").contains("each left row with each right row"), "{fast} didn't use a faster method");
    }
}

/// SHOW CREATE TABLE's text, run on an empty database, makes the same
/// tables with the same indexes, and gives the same text again.
#[cfg(feature = "server")]
#[test]
fn show_create_table_keeps_indexes() {
    let mut d = db();
    d.execute_all(
        "CREATE TABLE team (name TEXT NOT NULL, UNIQUE INDEX by_name (name));
         CREATE TABLE product (title TEXT NOT NULL, kind TEXT);
         CREATE TABLE person IN team ALSO product (email TEXT, age INT, city TEXT, KEY by_city (city));
         CREATE UNIQUE INDEX by_email_age ON person (email, age);
         CREATE INDEX by_age ON person (age);
         CREATE INDEX gone ON person (city, age);
         DROP INDEX gone ON person;",
    )
    .unwrap();
    let text = |d: &Db, t: &str| beenga_engine::server::create_text(d.table(t).unwrap(), &d.index_defs(t));
    let shown = |d: &mut Db, t: &str| q(d, &format!("SHOW INDEX FROM {t}"));
    let names = ["team", "product", "person"];
    let before: Vec<String> = names.iter().map(|t| text(&d, t)).collect();
    assert!(before[2].contains("UNIQUE KEY `by_email_age` (`email`,`age`)") && before[2].contains("  KEY `by_age` (`age`)"), "{}", before[2]);
    assert!(!before[2].contains("gone") && !before[2].contains("KEY `product_id`"), "{}", before[2]);
    let mut e = db();
    for t in &before {
        ok(&mut e, t);
    }
    for (n, t) in names.iter().enumerate() {
        assert_eq!(text(&e, t), before[n]);
        assert_eq!(shown(&mut e, t), shown(&mut d, t));
    }
    // The unique index still refuses a repeat in the copy.
    ok(&mut e, "INSERT INTO team (name) VALUES ('a')");
    ok(&mut e, "INSERT INTO product (title) VALUES ('p')");
    ok(&mut e, "INSERT INTO person (team_id, product_id, email, age) VALUES (1, 1, 'x', 3)");
    assert!(no(&mut e, "INSERT INTO person (team_id, product_id, email, age) VALUES (1, 1, 'x', 3)").contains("unique"));
}

fn affected(db: &mut Db, s: &str) -> u64 {
    counts(db, s).0
}

/// Rows changed (MySQL's default count) and rows matched (with found rows).
fn counts(db: &mut Db, s: &str) -> (u64, u64) {
    match ok(db, s) {
        Output::Done { affected, matched, .. } => (affected, matched),
        o => panic!("{s}: {o:?}"),
    }
}

/// UPDATE and DELETE with an alias, through a join, and what they may touch.
#[test]
fn changes_through_aliases_and_joins() {
    let mut d = shop();
    assert_eq!(affected(&mut d, "UPDATE orders o SET o.note = 'x' WHERE o.id = 2"), 1);
    assert_eq!(affected(&mut d, "UPDATE customer AS c SET city = 'bergen' WHERE c.name = 'cat'"), 1);
    assert_eq!(q(&mut d, "SELECT note FROM orders WHERE id = 2"), vec!["x"]);
    // A row set to what it already holds is matched but not changed, as MySQL counts.
    assert_eq!(counts(&mut d, "UPDATE orders SET note = 'x' WHERE id <= 2"), (1, 2));
    assert_eq!(counts(&mut d, "UPDATE orders SET note = note"), (0, 4));
    assert_eq!(counts(&mut d, "UPDATE orders SET note = 'x' WHERE id = 1"), (0, 1));
    // Through a join: only the rows the join keeps change.
    assert_eq!(affected(&mut d, "UPDATE line l JOIN product p ON p.id = l.product_id SET l.qty = l.qty + 10 WHERE p.title = 'pen'"), 3);
    assert_eq!(q(&mut d, "SELECT id, qty FROM line ORDER BY id"), vec!["1|12", "2|1", "3|15", "4|1", "5|11", "6|3"]);
    // A row the join matches twice changes once.
    assert_eq!(affected(&mut d, "UPDATE customer c JOIN orders o ON o.customer_id = c.id SET c.name = CONCAT(c.name, '!')"), 3);
    assert_eq!(q(&mut d, "SELECT name FROM customer ORDER BY id"), vec!["ann!", "bob!", "cat!", "dan"]);
    // A column with no table is the one table's that has it; two is refused.
    assert_eq!(affected(&mut d, "UPDATE orders o JOIN customer c ON c.id = o.customer_id SET note = 'n' WHERE c.name = 'bob!'"), 1);
    assert_eq!(q(&mut d, "SELECT note FROM orders WHERE id = 2"), vec!["n"]);
    assert!(no(&mut d, "UPDATE customer a JOIN customer b ON b.id = a.id SET city = 'q'").contains("more than one table"));
    assert!(no(&mut d, "UPDATE orders o JOIN customer c ON c.id = o.customer_id SET o.note = 'n', city = 'q'").contains("no column city"));
    assert!(no(&mut d, "UPDATE orders o SET x.note = 'n'").contains("isn't the table"));
    assert!(no(&mut d, "UPDATE orders o SET orders.note = 'n'").contains("isn't the table"));
    // On the missing side of a LEFT JOIN there's no row to change.
    assert_eq!(affected(&mut d, "UPDATE customer c LEFT JOIN orders o ON o.customer_id = c.id SET o.note = 'none' WHERE c.name = 'dan'"), 0);
    // DELETE with an alias, and through a join; a deleted order takes its lines.
    assert_eq!(affected(&mut d, "DELETE FROM line l WHERE l.qty > 12"), 1);
    assert_eq!(affected(&mut d, "DELETE o FROM orders o JOIN customer c ON c.id = o.customer_id WHERE c.city = 'bergen'"), 1);
    assert_eq!(q(&mut d, "SELECT id FROM orders ORDER BY id"), vec!["1", "2", "3"]);
    assert_eq!(q(&mut d, "SELECT id FROM line ORDER BY id"), vec!["1", "2", "4", "5"]);
    assert!(no(&mut d, "DELETE o, c FROM orders o JOIN customer c ON c.id = o.customer_id").contains("one table"));
    assert!(no(&mut d, "DELETE x FROM orders o JOIN customer c ON c.id = o.customer_id").contains("no table x"));
    // Rights: what each reads and writes.
    let touch = |d: &Db, s: &str| {
        let t = d.touches(&beenga_engine::sql::parse(s).unwrap()[0]);
        (t.read, t.write)
    };
    assert_eq!(touch(&d, "UPDATE line l JOIN product p ON p.id = l.product_id SET l.qty = 1"), (vec!["line".to_string(), "product".into()], vec!["line".to_string()]));
    assert_eq!(touch(&d, "DELETE o FROM orders o JOIN customer c ON c.id = o.customer_id"), (vec!["customer".to_string(), "orders".into()], vec!["orders".to_string(), "line".into()]));
    // One that can't be told writes, for rights, every table it names.
    assert_eq!(touch(&d, "UPDATE customer a JOIN orders o ON o.customer_id = a.id SET nothing = 1").1, vec!["customer".to_string(), "orders".into()]);
}

/// INSERT ... ON DUPLICATE KEY UPDATE: on a clash in a unique index or the id.
#[test]
fn on_duplicate_key_update() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE score (who TEXT NOT NULL, n INT NOT NULL, UNIQUE INDEX by_who (who))");
    assert_eq!(affected(&mut d, "INSERT INTO score (who, n) VALUES ('a', 1) ON DUPLICATE KEY UPDATE n = n + VALUES(n)"), 1);
    // A changed row counts 2 and an unchanged one 0, as in MySQL.
    assert_eq!(affected(&mut d, "INSERT INTO score (who, n) VALUES ('a', 5) ON DUPLICATE KEY UPDATE n = n + VALUES(n)"), 2);
    assert_eq!(counts(&mut d, "INSERT INTO score (who, n) VALUES ('a', 9) ON DUPLICATE KEY UPDATE n = n"), (0, 1));
    assert_eq!(counts(&mut d, "INSERT INTO score (who, n) VALUES ('a', 9), ('z', 1) ON DUPLICATE KEY UPDATE n = n + 0"), (1, 2));
    ok(&mut d, "DELETE FROM score WHERE who = 'z'");
    assert_eq!(q(&mut d, "SELECT who, n FROM score"), vec!["a|6"]);
    // Rows of one statement clash with rows it put in before them.
    assert_eq!(affected(&mut d, "INSERT INTO score (who, n) VALUES ('b', 1), ('b', 2), ('a', 1) ON DUPLICATE KEY UPDATE n = n + VALUES(n)"), 5);
    assert_eq!(q(&mut d, "SELECT who, n FROM score ORDER BY id"), vec!["a|7", "b|3"]);
    // A clash on the id.
    assert_eq!(affected(&mut d, "INSERT INTO score (id, who, n) VALUES (1, 'zz', 0) ON DUPLICATE KEY UPDATE n = 100"), 2);
    assert_eq!(q(&mut d, "SELECT who, n FROM score WHERE id = 1"), vec!["a|100"]);
    assert!(no(&mut d, "INSERT INTO score (id, who, n) VALUES (1, 'zz', 0)").contains("already has a row"));
    // From a query.
    assert_eq!(affected(&mut d, "INSERT INTO score (who, n) SELECT who, 1 FROM score ON DUPLICATE KEY UPDATE n = n + 1"), 4);
    assert_eq!(q(&mut d, "SELECT who, n FROM score ORDER BY id"), vec!["a|101", "b|4"]);
    // Refused whole: a NULL for NOT NULL in the update takes back the insert before it.
    assert!(no(&mut d, "INSERT INTO score (who, n) VALUES ('c', 1), ('a', 1) ON DUPLICATE KEY UPDATE n = NULL").contains("can't be NULL"));
    assert_eq!(q(&mut d, "SELECT COUNT(*) FROM score"), vec!["2"]);
    assert!(no(&mut d, "INSERT INTO score (who, n) VALUES ('a', 1) ON DUPLICATE KEY UPDATE n = VALUES(nope)").contains("no column nope"));
    assert!(no(&mut d, "INSERT INTO score (who, n) VALUES ('a', 1) ON DUPLICATE KEY UPDATE id = 5").contains("ids can't be changed"));
    assert!(no(&mut d, "INSERT INTO score (who, n) VALUES ('a', 1) ON DUPLICATE KEY UPDATE other.n = 5").contains("isn't the table"));
    // NULLs never clash in a unique index.
    ok(&mut d, "CREATE TABLE tag (k TEXT, UNIQUE INDEX by_k (k))");
    assert_eq!(affected(&mut d, "INSERT INTO tag (k) VALUES (NULL), (NULL) ON DUPLICATE KEY UPDATE k = 'clash'"), 2);
    assert_eq!(q(&mut d, "SELECT COUNT(*) FROM tag WHERE k IS NULL"), vec!["2"]);
}

/// Window functions, GROUP_CONCAT, TIMESTAMPDIFF, RAND and UUID. The values
/// are MySQL 9.5's for the same statements.
#[test]
fn windows_and_more_functions() {
    let mut d = shop();
    assert_eq!(
        q(&mut d, "SELECT id, qty, RANK() OVER (ORDER BY qty DESC), DENSE_RANK() OVER (ORDER BY qty DESC), ROW_NUMBER() OVER (PARTITION BY orders_id ORDER BY id) FROM line ORDER BY id"),
        vec!["1|2|3|3|1", "2|1|4|4|2", "3|5|1|1|1", "4|1|4|4|1", "5|1|4|4|2", "6|3|2|2|1"]
    );
    // Over groups, after HAVING; then ORDER BY and LIMIT.
    assert_eq!(
        q(&mut d, "SELECT orders_id, SUM(qty), RANK() OVER (ORDER BY SUM(qty) DESC) FROM line GROUP BY orders_id ORDER BY orders_id"),
        vec!["1|3|2", "2|5|1", "3|2|4", "4|3|2"]
    );
    assert_eq!(q(&mut d, "SELECT orders_id, ROW_NUMBER() OVER (ORDER BY orders_id) FROM line GROUP BY orders_id HAVING COUNT(*) > 1"), vec!["1|1", "3|2"]);
    assert_eq!(q(&mut d, "SELECT id, ROW_NUMBER() OVER (ORDER BY id) AS rn FROM line ORDER BY rn DESC LIMIT 2"), vec!["6|6", "5|5"]);
    // The first line of each order, through a query in FROM.
    assert_eq!(
        q(&mut d, "SELECT t.id FROM (SELECT id, ROW_NUMBER() OVER (PARTITION BY orders_id ORDER BY qty DESC, id) AS r FROM line) t WHERE t.r = 1 ORDER BY t.id"),
        vec!["1", "3", "4", "6"]
    );
    assert!(no(&mut d, "SELECT id FROM line WHERE ROW_NUMBER() OVER () > 1").contains("SELECT list or ORDER BY"));
    assert!(no(&mut d, "SELECT orders_id FROM line GROUP BY orders_id HAVING RANK() OVER (ORDER BY orders_id) = 1").contains("SELECT list or ORDER BY"));
    assert!(no(&mut d, "SELECT ROW_NUMBER() OVER (ORDER BY RANK() OVER ()) FROM line").contains("SELECT list or ORDER BY"));
    assert!(no(&mut d, "SELECT SUM(qty) OVER () FROM line").contains("isn't here yet"));
    assert!(no(&mut d, "SELECT ROW_NUMBER() OVER (ORDER BY id ROWS 2 PRECEDING) FROM line").contains("frames"));
    // GROUP_CONCAT: order, separator, DISTINCT; NULLs left out; none at all is NULL.
    assert_eq!(
        q(&mut d, "SELECT customer_id, GROUP_CONCAT(note ORDER BY id DESC SEPARATOR ';') FROM orders GROUP BY customer_id ORDER BY 1"),
        vec!["1|a2;a1", "2|NULL", "3|c1"]
    );
    assert_eq!(one(&mut d, "SELECT GROUP_CONCAT(DISTINCT product_id ORDER BY product_id DESC) FROM line"), "3,2,1");
    assert_eq!(one(&mut d, "SELECT GROUP_CONCAT(title, ':', price ORDER BY price) FROM product"), "pen:1.50,pad:2.00,ink:4.25");
    // Double quotes make text, as in MySQL's default mode; backquotes make names.
    assert_eq!(one(&mut d, r#"SELECT "a""b", 'c''d', "it's", `name` FROM customer WHERE name = "ann""#), r#"a"b|c'd|it's|ann"#);
    assert_eq!(one(&mut d, r#"SELECT COUNT(*) FROM orders WHERE note != "a1""#), "2");
    // TIMESTAMPDIFF counts whole units, toward zero.
    assert_eq!(
        one(&mut d, "SELECT TIMESTAMPDIFF(MONTH, '2026-01-31', '2026-02-28'), TIMESTAMPDIFF(MONTH, '2026-01-31', '2026-03-31'), TIMESTAMPDIFF(MONTH, '2026-03-31', '2026-02-28'), TIMESTAMPDIFF(YEAR, '2024-02-29', '2025-02-28'), TIMESTAMPDIFF(DAY, '2026-01-02 10:00:00', '2026-01-01 09:00:00'), TIMESTAMPDIFF(HOUR, '2026-01-01', '2026-01-02 05:59:59'), TIMESTAMPDIFF(QUARTER, '2026-01-15', '2026-07-14'), TIMESTAMPDIFF(WEEK, '2026-01-01', '2026-01-15'), TIMESTAMPDIFF(SECOND, '2026-01-01 00:00:00.9', '2026-01-01 00:00:02.1'), TIMESTAMPDIFF(MONTH, '2026-01-31 10:00:00', '2026-02-28 11:00:00')"),
        "0|2|-1|0|-1|29|1|2|1|0"
    );
    // RAND(n) gives MySQL's sequence for n, each RAND(n) its own.
    assert_eq!(q(&mut d, "SELECT RAND(7) FROM product ORDER BY id"), vec!["0.9065021936842261", "0.37600881361962185", "0.16053751777907602"]);
    assert_eq!(q(&mut d, "SELECT RAND(3), RAND(3) FROM product WHERE id = 1"), vec!["0.9057697559760601|0.9057697559760601"]);
    let r: f64 = one(&mut d, "SELECT RAND()").parse().unwrap();
    assert!((0.0..1.0).contains(&r));
    let u = q(&mut d, "SELECT UUID(), UUID()");
    let (a, b) = u[0].split_once('|').unwrap();
    assert!(a != b && a.len() == 36 && &a[14..15] == "4" && a.chars().filter(|c| *c == '-').count() == 4, "{a}");
}

/// Access paths and join methods that change how rows are found must not
/// change which rows come back: each case here is one a deliberate break
/// of the planner got past the other tests.
#[test]
fn paths_keep_answers() {
    let mut d = shop();
    ok(&mut d, "CREATE INDEX by_name ON customer (name)");
    // A constant on the left is the same condition turned round.
    assert_eq!(q(&mut d, "SELECT id FROM customer WHERE 2 < id ORDER BY id"), vec!["3", "4"]);
    assert_eq!(q(&mut d, "SELECT id FROM customer WHERE 2 >= id ORDER BY id"), vec!["1", "2"]);
    assert_eq!(q(&mut d, "SELECT name FROM customer WHERE 'bob' < name ORDER BY name"), vec!["cat", "dan"]);
    assert_eq!(q(&mut d, "SELECT name FROM customer WHERE 'cat' >= name ORDER BY name"), vec!["ann", "bob", "cat"]);
    // NOT BETWEEN is no range.
    assert_eq!(q(&mut d, "SELECT id FROM customer WHERE id NOT BETWEEN 2 AND 3 ORDER BY id"), vec!["1", "4"]);
    assert_eq!(q(&mut d, "SELECT name FROM customer WHERE name NOT BETWEEN 'b' AND 'c' ORDER BY name"), vec!["ann", "cat", "dan"]);
    // A line's owner is its order; its order's owner, the customer, is no
    // place to look lines up by.
    assert_eq!(
        q(&mut d, "SELECT o.id, l.id FROM orders o JOIN line l ON l.orders_id = o.id WHERE o.id IN (1, 3) ORDER BY l.id"),
        vec!["1|1", "1|2", "3|4", "3|5"]
    );
    assert_eq!(
        q(&mut d, "SELECT c.id, l.id FROM customer c JOIN orders o ON o.customer_id = c.id JOIN line l ON l.orders_id = o.id WHERE c.id = 2 ORDER BY l.id"),
        vec!["2|3"]
    );
    assert_eq!(q(&mut d, "SELECT l.id FROM customer c JOIN line l ON l.orders_id = c.id WHERE c.id = 3 ORDER BY l.id"), vec!["4", "5"]);
    // Through the owner further up: customer 3's lines are those of order 4.
    assert_eq!(q(&mut d, "SELECT l.id FROM customer c JOIN line l ON l.customer_id = c.id WHERE c.id = 3 ORDER BY l.id"), vec!["6"]);
    assert_eq!(q(&mut d, "SELECT c.id, COUNT(*) FROM customer c JOIN line l ON l.customer_id = c.id GROUP BY c.id ORDER BY c.id"), vec!["1|4", "2|1", "3|1"]);
    // Text and numbers compare as numbers, so a hash join can't hash them apart.
    ok(&mut d, "CREATE TABLE k (s TEXT)");
    ok(&mut d, "CREATE TABLE n (v INT)");
    ok(&mut d, "INSERT INTO k (s) VALUES ('1'), ('2.0'), ('3.5'), (NULL)");
    ok(&mut d, "INSERT INTO n (v) VALUES (1), (2), (3)");
    assert_eq!(q(&mut d, "SELECT k.s, n.v FROM k JOIN n ON k.s = n.v ORDER BY n.v"), vec!["1|1", "2.0|2"]);
    assert_eq!(q(&mut d, "SELECT k.s, n.v FROM n JOIN k ON n.v = k.s ORDER BY n.v"), vec!["1|1", "2.0|2"]);
}

/// Computing with IF, CASE or NULLIF uses the type's digits, as MySQL does;
/// shown as it is, the chosen value keeps its own. Values from MySQL 9.5.
#[test]
fn if_case_digits() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE p (price DECIMAL(8,2))");
    ok(&mut d, "INSERT INTO p (price) VALUES (1.50), (4.25), (2.00)");
    assert_eq!(
        q(&mut d, "SELECT id, IF(id = 1, 1.5, 2.25) + 0, -CASE WHEN id = 1 THEN 1.5 ELSE 2.25 END, ROUND(IF(id = 2, 1.5, 2.255), 1), ABS(CASE WHEN id = 1 THEN 1.5 ELSE 2.25 END), SUM(IF(id = 1, 1.5, 2.25)) FROM p GROUP BY id ORDER BY id"),
        vec!["1|1.50|-1.50|2.3|1.50|1.50", "2|2.25|-2.25|1.5|2.25|2.25", "3|2.25|-2.25|2.3|2.25|2.25"]
    );
    assert_eq!(q(&mut d, "SELECT IF(id = 1, 1.5, 2.25) FROM p ORDER BY id"), vec!["1.5", "2.25", "2.25"]);
    assert_eq!(
        q(&mut d, "SELECT IF(id = 1, 1.5, 2.25) * 2, CASE WHEN id = 3 THEN 7 ELSE 0.125 END + 1, NULLIF(1.5, 2.25) + 0 FROM p ORDER BY id"),
        vec!["3.00|1.125|1.5", "4.50|1.125|1.5", "4.50|8.000|1.5"]
    );
    assert_eq!(
        q(&mut d, "SELECT IF(id = 1, price, 1) + 0, MAX(CASE WHEN id = 1 THEN 1.5 ELSE 2.25 END) FROM p GROUP BY id ORDER BY id"),
        vec!["1.50|1.50", "1.00|2.25", "1.00|2.25"]
    );
}

/// EXPLAIN's row count is worked out before the query runs; EXPLAIN ANALYZE
/// then runs it. The count must never be below what the query really reads,
/// for every join method, queries in FROM, subqueries that run once or for
/// each row, groups, LIMIT and UNION.
#[test]
fn explain_bounds_rows_read() {
    let mut d = db();
    d.execute_all(
        "CREATE TABLE customer (name TEXT NOT NULL, city TEXT);
         CREATE TABLE product (title TEXT NOT NULL, price DECIMAL(8,2) NOT NULL);
         CREATE TABLE orders IN customer (placed DATE NOT NULL, note TEXT);
         CREATE TABLE line IN orders ALSO product (qty INT NOT NULL);
         CREATE INDEX by_city ON customer (city);
         CREATE INDEX by_qty ON line (qty)",
    )
    .unwrap();
    let mut rng = Rng(0xc057);
    for i in 0..30 {
        ok(&mut d, &format!("INSERT INTO customer (name, city) VALUES ('c{i}', {})", ["'oslo'", "'rome'", "NULL", "'lima'"][rng.below(4) as usize]));
    }
    for i in 0..8 {
        ok(&mut d, &format!("INSERT INTO product (title, price) VALUES ('p{i}', {}.50)", rng.below(9)));
    }
    for _ in 0..90 {
        ok(&mut d, &format!("INSERT INTO orders (customer_id, placed, note) VALUES ({}, '2026-0{}-01', 'n{}')", 1 + rng.below(30), 1 + rng.below(9), rng.below(5)));
    }
    for _ in 0..300 {
        ok(&mut d, &format!("INSERT INTO line (orders_id, product_id, qty) VALUES ({}, {}, {})", 1 + rng.below(90), 1 + rng.below(8), rng.below(10)));
    }
    let froms = [
        "customer c",
        "orders o",
        "line l",
        "customer c JOIN orders o ON o.customer_id = c.id",
        "orders o JOIN customer c ON c.id = o.customer_id",
        "orders o JOIN line l ON l.orders_id = o.id",
        "line l JOIN product p ON p.id = l.product_id",
        "product p JOIN line l ON l.product_id = p.id",
        "customer c LEFT JOIN orders o ON o.customer_id = c.id",
        "orders o JOIN customer c ON c.city = o.note",
        "line l JOIN product p ON p.price > l.qty",
        "customer c JOIN orders o ON o.customer_id = c.id JOIN line l ON l.orders_id = o.id JOIN product p ON p.id = l.product_id",
        "(SELECT customer_id, COUNT(*) AS n FROM orders GROUP BY customer_id) t JOIN customer c ON c.id = t.customer_id",
        "customer c LEFT JOIN (orders o JOIN line l ON l.orders_id = o.id) ON o.customer_id = c.id",
        "customer c JOIN line l ON l.customer_id = c.id",
    ];
    let wheres = [
        "",
        " WHERE c.id = 3",
        " WHERE c.id IN (1, 4, 9)",
        " WHERE c.city = 'oslo'",
        " WHERE c.id BETWEEN 5 AND 12",
        " WHERE o.customer_id = 7",
        " WHERE o.id < 20",
        " WHERE l.qty = 4",
        " WHERE l.customer_id = 5",
        " WHERE l.qty > 6",
        " WHERE EXISTS (SELECT 1 FROM line x WHERE x.orders_id = o.id AND x.qty > 5)",
        " WHERE c.id IN (SELECT customer_id FROM orders WHERE note = 'n1')",
        " WHERE (SELECT COUNT(*) FROM orders y WHERE y.customer_id = c.id) > 2",
        // no key to look up by: the whole table on each run
        " WHERE (SELECT COUNT(*) FROM orders y WHERE y.note = c.city) >= 0",
        " WHERE EXISTS (SELECT 1 FROM product x WHERE x.price > l.qty)",
    ];
    let mut checked = 0;
    let mut tight = 0;
    for f in froms {
        for w in wheres {
            for tail in ["", " LIMIT 3", " HAVING COUNT(*) > 1"] {
                let sql = format!("EXPLAIN ANALYZE SELECT COUNT(*), (SELECT MAX(qty) FROM line z WHERE z.qty < 3) FROM {f}{w}{tail}");
                let lines = match d.execute(&sql) {
                    Ok(Output::Rows { rows, .. }) => rows.into_iter().map(|r| format!("{:?}", r[0])).collect::<Vec<_>>(),
                    Ok(o) => panic!("{sql}: {o:?}"),
                    // a WHERE naming a table this FROM doesn't have
                    Err(_) => continue,
                };
                let last = lines.last().unwrap();
                let nums: Vec<u64> = last.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).map(|s| s.parse().unwrap()).collect();
                let (read, bound) = (nums[1], nums[2]);
                assert!(read <= bound, "{sql}\nread {read}, worked out at most {bound}\n{}", lines.join("\n"));
                checked += 1;
                tight += (bound <= read.max(1) * 2) as usize;
            }
        }
    }
    assert!(checked > 250, "only {checked} queries ran");
    eprintln!("explain bounds: {checked} queries, {tight} within twice what was read");
    // UNION and a query in FROM with LIMIT.
    for sql in [
        "EXPLAIN ANALYZE SELECT id FROM customer WHERE city = 'rome' UNION SELECT customer_id FROM orders WHERE id < 10",
        "EXPLAIN ANALYZE SELECT t.id FROM (SELECT id FROM line ORDER BY qty LIMIT 5) t JOIN line l ON l.id = t.id",
    ] {
        let lines = q(&mut d, sql);
        let nums: Vec<u64> = lines.last().unwrap().split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).map(|s| s.parse().unwrap()).collect();
        assert!(nums[1] <= nums[2], "{sql}: {lines:?}");
    }
}

/// Names are kept in lower case, but headers are shown as the query wrote
/// them, as MySQL does: drivers look columns up by these names.
#[test]
fn headers_are_shown_as_written() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE t (name TEXT, n INT)");
    ok(&mut d, "INSERT INTO t (name, n) VALUES ('a', 1), ('b', 2)");
    let heads = |d: &mut Db, s: &str| -> Vec<String> {
        match ok(d, s) {
            Output::Rows { columns, .. } => columns.into_iter().map(|c| c.name).collect(),
            o => panic!("{o:?}"),
        }
    };
    assert_eq!(heads(&mut d, "SELECT Name, t.N, n AS userCount, `name` AS `Full Name`, n 'Quoted', COUNT(*) AS Total FROM t GROUP BY name, n"), ["Name", "N", "userCount", "Full Name", "Quoted", "Total"]);
    assert_eq!(heads(&mut d, "SELECT *, n + 1, UPPER(name) FROM t"), ["id", "name", "n", "n + 1", "UPPER(name)"]);
    // An alias written in any case still orders, groups and is read from outside.
    assert_eq!(q(&mut d, "SELECT n AS Num FROM t ORDER BY num DESC"), ["2", "1"]);
    assert_eq!(q(&mut d, "SELECT X.Num FROM (SELECT n AS Num FROM t) AS X WHERE x.num > 1"), ["2"]);
    assert_eq!(heads(&mut d, "SELECT n AS Num FROM t UNION SELECT n FROM t"), ["Num"]);
}

/// LATERAL: a query in FROM that reads the tables to its left, run for each
/// of their rows.
#[test]
fn lateral_queries_read_the_tables_to_their_left() {
    let mut d = shop();
    // The latest order of each customer; LEFT JOIN keeps the one with none.
    let latest = "(SELECT o.id, o.placed FROM orders o WHERE o.customer_id = c.id ORDER BY o.placed DESC LIMIT 1)";
    assert_eq!(q(&mut d, &format!("SELECT c.name, x.id FROM customer c LEFT JOIN LATERAL {latest} x ON true ORDER BY c.id")), ["ann|3", "bob|2", "cat|4", "dan|NULL"]);
    assert_eq!(q(&mut d, &format!("SELECT c.name, x.id FROM customer c, LATERAL {latest} AS x ORDER BY c.id")), ["ann|3", "bob|2", "cat|4"]);
    assert_eq!(q(&mut d, &format!("SELECT c.name, x.id FROM customer c CROSS JOIN LATERAL {latest} AS x WHERE x.id > 2 ORDER BY c.id")), ["ann|3", "cat|4"]);
    // ON on top of it, with an equality that must not turn into a hash join.
    assert_eq!(q(&mut d, &format!("SELECT c.name, x.id FROM customer c LEFT JOIN LATERAL {latest} x ON x.id = c.id ORDER BY c.id")), ["ann|NULL", "bob|2", "cat|NULL", "dan|NULL"]);
    // A second one reads the first; one inside another reads both levels out.
    assert_eq!(
        q(&mut d, &format!("SELECT c.name, x.id, y.n FROM customer c JOIN LATERAL {latest} x ON true JOIN LATERAL (SELECT SUM(l.qty) AS n FROM line l WHERE l.orders_id = x.id) y ON true ORDER BY c.id")),
        ["ann|3|2", "bob|2|5", "cat|4|3"]
    );
    assert_eq!(
        q(&mut d, "SELECT c.name, x.s FROM customer c LEFT JOIN LATERAL (SELECT SUM(y.n + c.id) AS s FROM orders o LEFT JOIN LATERAL (SELECT COUNT(*) AS n FROM line l WHERE l.orders_id = o.id AND c.id < 3) y ON true WHERE o.customer_id = c.id) x ON true ORDER BY c.id"),
        ["ann|6", "bob|3", "cat|3", "dan|NULL"]
    );
    // One that reads nothing beside it, and one with nothing beside it.
    assert_eq!(one(&mut d, "SELECT COUNT(*) FROM customer c JOIN LATERAL (SELECT id FROM product) p ON true"), "12");
    assert_eq!(one(&mut d, "SELECT x.n FROM LATERAL (SELECT 1 AS n) x"), "1");
    // In brackets it reads its own join; it can't reach past them.
    assert_eq!(one(&mut d, "SELECT COUNT(*) FROM product p, (customer c JOIN LATERAL (SELECT o.id FROM orders o WHERE o.customer_id = c.id) x ON true)"), "12");
    assert!(no(&mut d, "SELECT 1 FROM product p, (customer c JOIN LATERAL (SELECT p.id AS z) x ON true)").contains("left of its own join"));
    // Without the word, the tables beside it still aren't seen.
    assert!(no(&mut d, "SELECT 1 FROM customer c JOIN (SELECT c.id AS z) x ON true").contains("no column c.id"));
    assert!(no(&mut d, "SELECT 1 FROM customer c JOIN LATERAL orders o ON true").contains("LATERAL needs a query"));
    // What it fixes for one row isn't fixed for all: x.k has two values here.
    assert!(no(&mut d, "SELECT x.k, COUNT(*) FROM customer c JOIN LATERAL (SELECT c.id AS k) x ON true").contains("isn't in GROUP BY"));
    // EXPLAIN's bound holds, and an UPDATE can join one.
    let lines = q(&mut d, &format!("EXPLAIN ANALYZE SELECT c.name, x.id FROM customer c LEFT JOIN LATERAL {latest} x ON true"));
    let nums: Vec<u64> = lines.last().unwrap().split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).map(|s| s.parse().unwrap()).collect();
    assert!(nums[1] > 4 && nums[1] <= nums[2], "{lines:?}");
    ok(&mut d, "UPDATE customer c JOIN LATERAL (SELECT COUNT(*) AS n FROM orders o WHERE o.customer_id = c.id) x ON true SET c.city = CONCAT('n', x.n)");
    assert_eq!(q(&mut d, "SELECT city FROM customer ORDER BY id"), ["n2", "n1", "n1", "n0"]);
}

/// JSON_ARRAY and JSON_ARRAYAGG, written as MySQL writes them.
#[test]
fn json_arrays() {
    let mut d = shop();
    assert_eq!(one(&mut d, "SELECT JSON_ARRAY()"), "[]");
    assert_eq!(one(&mut d, "SELECT JSON_ARRAY(1, -2.50, NULL, 'x', true, 1 = 2, 2e0)"), r#"[1, -2.50, null, "x", true, false, 2.0]"#);
    assert_eq!(one(&mut d, r#"SELECT JSON_ARRAY('say "hi"', 'a\\b', 'l1\nl2\tend', 'é✓/')"#), r#"["say \"hi\"", "a\\b", "l1\nl2\tend", "é✓/"]"#);
    assert_eq!(one(&mut d, "SELECT JSON_ARRAY(CAST('2026-01-05' AS DATE), CAST('2026-01-05 10:20:30' AS DATETIME))"), r#"["2026-01-05", "2026-01-05 10:20:30.000000"]"#);
    ok(&mut d, "CREATE TABLE f (b BOOLEAN)");
    ok(&mut d, "INSERT INTO f (b) VALUES (true)");
    assert_eq!(one(&mut d, "SELECT JSON_ARRAY(b, b = true) FROM f"), "[1, true]");
    // JSON in JSON goes in as it is; text that looks like JSON is a string.
    assert_eq!(one(&mut d, "SELECT JSON_ARRAY(JSON_ARRAY(1), '[1]', COALESCE(NULL, JSON_ARRAY(2)), (SELECT JSON_ARRAY(3)))"), r#"[[1], "[1]", [2], [3]]"#);
    assert_eq!(one(&mut d, "SELECT JSON_ARRAY(x.j, (SELECT JSON_ARRAY(x.j))) FROM (SELECT JSON_ARRAY(1) AS j) x"), "[[1], [[1]]]");
    // The aggregate keeps NULLs; no rows give NULL.
    assert_eq!(one(&mut d, "SELECT JSON_ARRAYAGG(city) FROM customer"), r#"["oslo", "rome", null, "oslo"]"#);
    assert_eq!(one(&mut d, "SELECT JSON_ARRAYAGG(id) FROM customer WHERE id > 99"), "NULL");
    assert_eq!(q(&mut d, "SELECT city, JSON_ARRAYAGG(JSON_ARRAY(id, name)) FROM customer WHERE city IS NOT NULL GROUP BY city ORDER BY city"), [r#"oslo|[[1, "ann"], [4, "dan"]]"#, r#"rome|[[2, "bob"]]"#]);
    assert!(no(&mut d, "SELECT JSON_ARRAYAGG(DISTINCT city) FROM customer").contains("DISTINCT"));
    // What an ORM sends for nested relations: customers, their orders, the orders' lines.
    assert_eq!(
        q(
            &mut d,
            "SELECT c.name, co.data FROM customer c LEFT JOIN LATERAL (
               SELECT COALESCE(JSON_ARRAYAGG(JSON_ARRAY(o.id, o.note, ol.data)), JSON_ARRAY()) AS data FROM orders o LEFT JOIN LATERAL (
                 SELECT COALESCE(JSON_ARRAYAGG(JSON_ARRAY(l.qty)), JSON_ARRAY()) AS data FROM line l WHERE l.orders_id = o.id) ol ON true
               WHERE o.customer_id = c.id) co ON true ORDER BY c.id"
        ),
        [r#"ann|[[1, "a1", [[2], [1]]], [3, "a2", [[1], [1]]]]"#, "bob|[[2, null, [[5]]]]", r#"cat|[[4, "c1", [[3]]]]"#, "dan|[]"]
    );
    // A relation with orderBy and limit: the order is only in the window.
    assert_eq!(
        q(&mut d, "SELECT c.name, x.data FROM customer c LEFT JOIN LATERAL (SELECT JSON_ARRAYAGG(JSON_ARRAY(o.id)) AS data FROM (SELECT *, ROW_NUMBER() OVER (ORDER BY o.id DESC) FROM orders o WHERE o.customer_id = c.id LIMIT 1) o) x ON true ORDER BY c.id"),
        ["ann|[[3]]", "bob|[[2]]", "cat|[[4]]", "dan|NULL"]
    );
    // Clients are told which columns are JSON.
    match ok(&mut d, "SELECT x.j, JSON_ARRAYAGG(id), 'a' FROM customer, (SELECT JSON_ARRAY(1) AS j) x GROUP BY x.j") {
        Output::Rows { columns, .. } => assert_eq!(columns.iter().map(|c| c.ty == Some(beenga_engine::Type::Json)).collect::<Vec<_>>(), [true, true, false]),
        o => panic!("{o:?}"),
    }
}

/// A comparison inside SUM or AVG counts as 1 or 0, as in MySQL (found by
/// the hosted service's check, 24 December).
#[test]
fn sum_and_avg_count_a_comparison_as_one_or_zero() {
    let mut d = Db::in_memory();
    ok(&mut d, "CREATE TABLE t (id INT PRIMARY KEY AUTO_INCREMENT, n INT, s VARCHAR(10))");
    ok(&mut d, "INSERT INTO t (n, s) VALUES (1, 'a'), (2, 'b'), (2, NULL), (NULL, 'a'), (5, 'a')");
    assert_eq!(one(&mut d, "SELECT SUM(n = 2), SUM(n > 100), SUM(s = 'a'), SUM(n IS NULL), SUM(n = 2 AND s = 'b') FROM t"), "2|0|3|1|1");
    // A comparison with NULL is NULL, and isn't counted: four rows have an n, and three of those are 2 or more.
    assert_eq!(one(&mut d, "SELECT SUM(n = n), COUNT(n = n), AVG(n >= 2) FROM t"), "4|4|0.7500");
    assert_eq!(q(&mut d, "SELECT s, SUM(n = 2) FROM t GROUP BY s ORDER BY s"), ["NULL|1", "a|0", "b|1"]);
    assert_eq!(one(&mut d, "SELECT SUM(DISTINCT n = 2) FROM t"), "1");
    assert_eq!(one(&mut d, "SELECT SUM(n = 2) FROM t WHERE id > 100"), "NULL");
    // Still refused: something that isn't a number or a comparison.
    assert!(no(&mut d, "SELECT SUM(CURRENT_DATE) FROM t").contains("adds numbers"));
}

/// As MySQL 26.10 answers each (C56).
#[test]
fn locate_counts_characters_from_a_place_on() {
    let mut d = Db::in_memory();
    for (e, want) in [
        ("LOCATE('b', 'abcb')", "2"), ("LOCATE('b', 'abcb', 3)", "4"), ("LOCATE('b', 'abcb', 9)", "0"), ("LOCATE('', 'abc', 4)", "4"), ("LOCATE('', 'abc', 5)", "0"),
        ("LOCATE('é', 'aéb')", "2"), ("LOCATE('b', 'aéb', 3)", "3"), ("LOCATE('b', 'abcb', 0)", "0"), ("LOCATE('b', 'abcb', -1)", "0"),
        ("LOCATE('x', NULL) IS NULL", one(&mut d, "SELECT 1 = 1").as_str()), ("LOCATE('b', 'abcb', NULL) IS NULL", one(&mut d, "SELECT 1 = 1").as_str()),
    ] {
        assert_eq!(one(&mut d, &format!("SELECT {e}")), want, "{e}");
    }
}
