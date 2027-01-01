//! ALTER TABLE, RENAME TABLE and TRUNCATE: tables change shape and keep
//! their rows, a refused change leaves everything as it was, and the
//! change comes back the same after a restart.

use beenga_engine::log::Mem;
use beenga_engine::*;
use std::io;
use std::sync::{Arc, Mutex};

/// A medium the test can still see after the database has taken it.
#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Mem>>);

impl Medium for Shared {
    fn read_all(&mut self) -> io::Result<Vec<u8>> {
        self.0.lock().unwrap().read_all()
    }
    fn append(&mut self, b: &[u8]) -> io::Result<()> {
        self.0.lock().unwrap().append(b)
    }
    fn truncate(&mut self, n: u64) -> io::Result<()> {
        self.0.lock().unwrap().truncate(n)
    }
}

fn db() -> Db {
    Db::open_on(Box::new(Mem::default())).unwrap().0
}

fn ok(d: &mut Db, s: &str) -> Output {
    d.execute_all(s).unwrap_or_else(|e| panic!("{s}: {e}")).pop().unwrap()
}

fn no(d: &mut Db, s: &str) -> String {
    match d.execute(s) {
        Ok(o) => panic!("{s}: should be refused, got {o:?}"),
        Err(e) => e.to_string(),
    }
}

/// Rows as text, one string a row, values joined by `|`.
fn rows(d: &mut Db, s: &str) -> Vec<String> {
    ok(d, s).rows().iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect()
}

fn cols(d: &mut Db, t: &str) -> Vec<String> {
    d.table(t).unwrap().columns.iter().map(|c| c.name.clone()).collect()
}

/// Everything a database holds, as text.
fn snapshot(d: &mut Db) -> Vec<String> {
    let mut out = Vec::new();
    let names: Vec<String> = d.tables().map(|t| t.name.clone()).collect();
    for n in names {
        out.push(format!("table {n}: {:?}", d.table(&n).unwrap()));
        out.extend(rows(d, &format!("SELECT * FROM `{n}` ORDER BY id")));
    }
    out
}

#[test]
fn columns_are_added_dropped_and_changed_with_the_rows_kept() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE p (name VARCHAR(10) NOT NULL, n INT)");
    ok(&mut d, "INSERT INTO p (name, n) VALUES ('a', 1), ('b', NULL)");

    // ADD: at the end, FIRST, AFTER; NOT NULL with no default fills the empty value.
    ok(&mut d, "ALTER TABLE p ADD COLUMN price DECIMAL(6,2) DEFAULT 9.50");
    ok(&mut d, "ALTER TABLE p ADD code INT NOT NULL FIRST, ADD note TEXT AFTER name");
    assert_eq!(cols(&mut d, "p"), ["code", "name", "note", "n", "price"]);
    assert_eq!(rows(&mut d, "SELECT code, name, note, n, price FROM p ORDER BY id"), ["0|a|NULL|1|9.50", "0|b|NULL|NULL|9.50"]);
    // New rows take the new default; the NOT NULL column with none needs a value.
    assert!(no(&mut d, "INSERT INTO p (name) VALUES ('c')").contains("code needs a value"));
    ok(&mut d, "INSERT INTO p (code, name) VALUES (3, 'c')");
    assert_eq!(rows(&mut d, "SELECT price FROM p WHERE name = 'c'"), ["9.50"]);

    // DROP.
    ok(&mut d, "ALTER TABLE p DROP COLUMN note");
    ok(&mut d, "ALTER TABLE p DROP code");
    assert_eq!(cols(&mut d, "p"), ["name", "n", "price"]);

    // MODIFY changes type; values that fit are kept, one that doesn't refuses the lot.
    ok(&mut d, "ALTER TABLE p MODIFY n BIGINT");
    assert_eq!(rows(&mut d, "SELECT n FROM p ORDER BY id"), ["1", "NULL", "NULL"]);
    assert!(no(&mut d, "ALTER TABLE p MODIFY n INT NOT NULL").contains("column n"));
    assert!(no(&mut d, "ALTER TABLE p MODIFY name VARCHAR(10) NOT NULL, MODIFY price DECIMAL(2,2)").contains("price"));
    assert_eq!(cols(&mut d, "p"), ["name", "n", "price"]);
    assert_eq!(rows(&mut d, "SELECT name, price FROM p ORDER BY id"), ["a|9.50", "b|9.50", "c|9.50"]);

    // CHANGE renames and retypes; RENAME COLUMN only renames.
    ok(&mut d, "ALTER TABLE p CHANGE COLUMN n qty INT AFTER price");
    ok(&mut d, "ALTER TABLE p RENAME COLUMN name TO title");
    assert_eq!(cols(&mut d, "p"), ["title", "price", "qty"]);
    assert_eq!(rows(&mut d, "SELECT title, qty FROM p ORDER BY id"), ["a|1", "b|NULL", "c|NULL"]);

    // Defaults set and dropped.
    ok(&mut d, "ALTER TABLE p ALTER COLUMN qty SET DEFAULT -4");
    ok(&mut d, "INSERT INTO p (title) VALUES ('d')");
    ok(&mut d, "ALTER TABLE p ALTER qty DROP DEFAULT");
    ok(&mut d, "INSERT INTO p (title) VALUES ('e')");
    assert_eq!(rows(&mut d, "SELECT qty FROM p WHERE id > 3 ORDER BY id"), ["-4", "NULL"]);

    // Ids are not given twice after a rewrite.
    ok(&mut d, "INSERT INTO p (title) VALUES ('f')");
    assert_eq!(rows(&mut d, "SELECT id FROM p WHERE title = 'f'"), ["6"]);

    // Table options MySQL tools add are let through.
    ok(&mut d, "ALTER TABLE p ENGINE=InnoDB");
    ok(&mut d, "ALTER TABLE p ADD z INT, ALGORITHM=INPLACE, LOCK=NONE");
    assert_eq!(cols(&mut d, "p"), ["title", "price", "qty", "z"]);
}

#[test]
fn indexes_are_added_and_dropped_and_follow_their_columns() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE u (email VARCHAR(40), age INT)");
    ok(&mut d, "INSERT INTO u (email, age) VALUES ('a@x', 30), ('b@x', 40)");
    ok(&mut d, "ALTER TABLE u ADD UNIQUE INDEX by_email (email), ADD INDEX by_age (age)");
    assert!(no(&mut d, "INSERT INTO u (email) VALUES ('a@x')").contains("unique"));
    // A unique index the rows already break is refused, and nothing changes.
    ok(&mut d, "INSERT INTO u (email, age) VALUES ('c@x', 30)");
    assert!(no(&mut d, "ALTER TABLE u ADD z INT, ADD UNIQUE KEY one_age (age)").contains("unique"));
    assert_eq!(cols(&mut d, "u"), ["email", "age"]);
    // Indexes keep working after a column is added in front of theirs.
    ok(&mut d, "ALTER TABLE u ADD first_col INT FIRST");
    assert!(no(&mut d, "INSERT INTO u (email) VALUES ('b@x')").contains("unique"));
    assert_eq!(rows(&mut d, "SELECT email FROM u WHERE age = 30 ORDER BY id"), ["a@x", "c@x"]);
    // Renaming the column carries the index with it.
    ok(&mut d, "ALTER TABLE u RENAME COLUMN email TO mail");
    assert!(no(&mut d, "INSERT INTO u (mail) VALUES ('b@x')").contains("unique"));
    // Drop the index; the duplicate goes in.
    ok(&mut d, "ALTER TABLE u DROP INDEX by_email");
    ok(&mut d, "INSERT INTO u (mail) VALUES ('b@x')");
    assert!(no(&mut d, "ALTER TABLE u DROP INDEX by_email").contains("no index"));
    // ADD CONSTRAINT name UNIQUE.
    ok(&mut d, "ALTER TABLE u ADD CONSTRAINT one_first UNIQUE (first_col, mail)");
    // Dropping a column drops the index on it.
    ok(&mut d, "ALTER TABLE u DROP COLUMN age");
    ok(&mut d, "ALTER TABLE u ADD INDEX by_age (mail)");
}

#[test]
fn a_refused_change_leaves_everything_as_it_was() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE a (x INT NOT NULL, y TEXT)");
    ok(&mut d, "CREATE TABLE b IN a (z INT)");
    ok(&mut d, "INSERT INTO a (x, y) VALUES (1, 'one'), (2, 'two')");
    ok(&mut d, "INSERT INTO b (a_id, z) VALUES (1, 10)");
    let before = snapshot(&mut d);
    assert!(no(&mut d, "ALTER TABLE a DROP nope").contains("no column nope"));
    assert!(no(&mut d, "ALTER TABLE a ADD y INT").contains("already has a column y"));
    assert!(no(&mut d, "ALTER TABLE a ADD w INT AFTER nope").contains("nope"));
    assert!(no(&mut d, "ALTER TABLE b DROP a_id").contains("made for you"));
    assert!(no(&mut d, "ALTER TABLE a DROP id").contains("made for you"));
    assert!(no(&mut d, "ALTER TABLE a RENAME COLUMN x TO y").contains("already has a column y"));
    assert!(no(&mut d, "ALTER TABLE nope ADD w INT").contains("nope"));
    // A later action failing undoes the earlier ones.
    assert!(no(&mut d, "ALTER TABLE a ADD w INT, DROP nope").contains("nope"));
    assert!(no(&mut d, "ALTER TABLE a ADD w INT, MODIFY y INT").contains("column y"));
    // Not inside a transaction.
    ok(&mut d, "BEGIN");
    assert!(no(&mut d, "ALTER TABLE a ADD w INT").contains("COMMIT first"));
    ok(&mut d, "ROLLBACK");
    assert_eq!(snapshot(&mut d), before);
}

#[test]
fn tables_are_renamed_with_their_children_links_and_indexes() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE customer (name TEXT); CREATE TABLE product (title TEXT); CREATE TABLE orders IN customer (note TEXT); CREATE TABLE line IN orders ALSO product (qty INT)");
    ok(&mut d, "CREATE INDEX by_qty ON line (qty)");
    ok(&mut d, "INSERT INTO customer (name) VALUES ('Ann'); INSERT INTO product (title) VALUES ('pen'); INSERT INTO orders (customer_id, note) VALUES (1, 'first'); INSERT INTO line (orders_id, product_id, qty) VALUES (1, 1, 3)");
    ok(&mut d, "ALTER TABLE customer RENAME TO client");
    ok(&mut d, "RENAME TABLE product TO item, orders TO purchase");
    let names: Vec<String> = d.tables().map(|t| t.name.clone()).collect();
    assert!(names.contains(&"client".into()) && names.contains(&"item".into()) && names.contains(&"purchase".into()), "{names:?}");
    assert!(!names.contains(&"customer".into()) && !names.contains(&"orders".into()));
    assert_eq!(rows(&mut d, "SELECT client_id FROM purchase"), ["1"]);
    assert_eq!(rows(&mut d, "SELECT purchase_id, item_id FROM line"), ["1|1"]);
    assert_eq!(
        rows(&mut d, "SELECT c.name, p.note, i.title, l.qty FROM client c JOIN purchase p ON p.client_id = c.id JOIN line l ON l.purchase_id = p.id JOIN item i ON i.id = l.item_id"),
        ["Ann|first|pen|3"]
    );
    assert_eq!(rows(&mut d, "SELECT qty FROM line WHERE qty = 3"), ["3"]);
    // Deleting the renamed owner still takes what it owns.
    ok(&mut d, "INSERT INTO purchase (client_id, note) VALUES (1, 'second')");
    ok(&mut d, "DELETE FROM client WHERE id = 1");
    assert_eq!(rows(&mut d, "SELECT COUNT(*) FROM purchase"), ["0"]);
    assert_eq!(rows(&mut d, "SELECT COUNT(*) FROM line"), ["0"]);
    // To a name taken, or from one that isn't there: refused.
    assert!(!no(&mut d, "RENAME TABLE item TO client").is_empty());
    assert!(no(&mut d, "RENAME TABLE nope TO x").contains("nope"));
}

#[test]
fn truncate_empties_the_table_and_what_it_owns_and_keeps_counting_ids() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE a (x INT); CREATE TABLE b IN a (y INT); CREATE TABLE c (z INT)");
    ok(&mut d, "INSERT INTO a (x) VALUES (1), (2); INSERT INTO b (a_id, y) VALUES (1, 1), (2, 2); INSERT INTO c (z) VALUES (5)");
    ok(&mut d, "TRUNCATE TABLE a");
    assert_eq!(rows(&mut d, "SELECT COUNT(*) FROM a"), ["0"]);
    assert_eq!(rows(&mut d, "SELECT COUNT(*) FROM b"), ["0"]);
    assert_eq!(rows(&mut d, "SELECT COUNT(*) FROM c"), ["1"]);
    ok(&mut d, "INSERT INTO a (x) VALUES (3)");
    assert_eq!(rows(&mut d, "SELECT id FROM a"), ["3"]);
    ok(&mut d, "TRUNCATE c");
    assert_eq!(rows(&mut d, "SELECT COUNT(*) FROM c"), ["0"]);
    assert!(no(&mut d, "TRUNCATE nope").contains("nope"));
}

#[test]
fn changes_come_back_the_same_after_a_restart() {
    let m = Shared::default();
    let (mut d, _) = Db::open_on(Box::new(m.clone())).unwrap();
    ok(&mut d, "CREATE TABLE customer (name TEXT, n INT); CREATE TABLE orders IN customer (note TEXT)");
    ok(&mut d, "INSERT INTO customer (name, n) VALUES ('a', 1), ('b', 2); INSERT INTO orders (customer_id, note) VALUES (1, 'x'), (2, 'y')");
    ok(&mut d, "ALTER TABLE customer ADD email VARCHAR(30) FIRST, MODIFY n BIGINT, ADD UNIQUE INDEX by_email (email)");
    ok(&mut d, "UPDATE customer SET email = name");
    ok(&mut d, "ALTER TABLE orders RENAME COLUMN note TO memo, ALTER memo SET DEFAULT 'none'");
    ok(&mut d, "RENAME TABLE customer TO client");
    // A refused one leaves nothing behind in the log.
    assert!(d.execute("ALTER TABLE client ADD q INT, DROP nope").is_err());
    ok(&mut d, "TRUNCATE orders");
    ok(&mut d, "INSERT INTO orders (client_id) VALUES (2)");
    let before = snapshot(&mut d);
    drop(d);
    let (mut d, _) = Db::open_on(Box::new(m.clone())).unwrap();
    assert_eq!(snapshot(&mut d), before);
    assert!(d.execute("INSERT INTO client (email) VALUES ('a')").is_err());
    ok(&mut d, "INSERT INTO orders (client_id) VALUES (1)");
    assert_eq!(rows(&mut d, "SELECT id, memo FROM orders ORDER BY id"), ["3|none", "4|none"]);
}

/// What is worked out from a table's definition (its columns as a query
/// sees them, the tables above it) is kept between statements. Each kind of
/// change to a definition starts here from a table already read and written,
/// so there is something kept, and the next statement must see the change.
#[test]
fn what_is_kept_about_a_table_is_forgotten_when_any_definition_changes() {
    fn rows(d: &mut Db, s: &str) -> String {
        match d.execute(s) {
            Ok(Output::Rows { columns, rows, .. }) => {
                let head = columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>().join(",");
                format!("{head}: {}", rows.iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect::<Vec<_>>().join(" "))
            }
            Ok(_) => "ok".into(),
            Err(e) => format!("E {e}"),
        }
    }
    // Read and write both tables, so what is kept is there before each change.
    fn warm(d: &mut Db, child: &str) {
        assert!(rows(d, &format!("SELECT * FROM {child}")).contains(':'));
        assert_eq!(rows(d, &format!("UPDATE {child} SET n = n + 0 WHERE id = 1")), "ok");
    }
    let mut d = db();
    ok(&mut d, "CREATE TABLE team (name TEXT)");
    ok(&mut d, "CREATE TABLE member IN team (n INT, note TEXT)");
    ok(&mut d, "INSERT INTO team (name) VALUES ('a')");
    ok(&mut d, "INSERT INTO member (team_id, n, note) VALUES (1, 5, 'x')");
    warm(&mut d, "member");
    assert_eq!(rows(&mut d, "SELECT * FROM member"), "id,team_id,n,note: 1|1|5|x");

    ok(&mut d, "ALTER TABLE member ADD COLUMN extra INT DEFAULT 7");
    assert_eq!(rows(&mut d, "SELECT * FROM member"), "id,team_id,n,note,extra: 1|1|5|x|7");
    assert_eq!(rows(&mut d, "UPDATE member SET extra = extra + 1 WHERE id = 1"), "ok");
    warm(&mut d, "member");

    ok(&mut d, "ALTER TABLE member RENAME COLUMN note TO memo");
    assert_eq!(rows(&mut d, "SELECT memo, extra FROM member WHERE id = 1"), "memo,extra: x|8");
    assert!(rows(&mut d, "SELECT note FROM member").starts_with("E "));
    assert_eq!(rows(&mut d, "UPDATE member SET memo = 'y' WHERE id = 1"), "ok");
    warm(&mut d, "member");

    ok(&mut d, "ALTER TABLE member DROP COLUMN extra");
    assert_eq!(rows(&mut d, "SELECT * FROM member"), "id,team_id,n,memo: 1|1|5|y");
    assert!(rows(&mut d, "UPDATE member SET extra = 1 WHERE id = 1").starts_with("E "));
    warm(&mut d, "member");

    // The table above is renamed: the member's link to it has a new name.
    ok(&mut d, "RENAME TABLE team TO squad");
    let after = rows(&mut d, "SELECT * FROM member");
    let fresh = {
        let mut f = db();
        ok(&mut f, "CREATE TABLE squad (name TEXT)");
        ok(&mut f, "CREATE TABLE member IN squad (n INT, memo TEXT)");
        ok(&mut f, "INSERT INTO squad (name) VALUES ('a')");
        ok(&mut f, "INSERT INTO member (squad_id, n, memo) VALUES (1, 5, 'y')");
        rows(&mut f, "SELECT * FROM member")
    };
    assert_eq!(after, fresh);
    warm(&mut d, "member");

    ok(&mut d, "RENAME TABLE member TO player");
    assert!(rows(&mut d, "SELECT * FROM member").starts_with("E "));
    assert_eq!(rows(&mut d, "SELECT n, memo FROM player"), "n,memo: 5|y");
    warm(&mut d, "player");

    // A change that is refused part of the way leaves the table as it was.
    assert!(rows(&mut d, "ALTER TABLE player ADD COLUMN gone INT DEFAULT 3, ADD COLUMN n INT").starts_with("E "));
    assert!(rows(&mut d, "SELECT gone FROM player").starts_with("E "));
    assert_eq!(rows(&mut d, "SELECT * FROM player"), "id,squad_id,n,memo: 1|1|5|y");
    assert_eq!(rows(&mut d, "UPDATE player SET n = 6 WHERE id = 1"), "ok");
    warm(&mut d, "player");

    // Dropped, and made again under the same name with other columns.
    ok(&mut d, "DROP TABLE player");
    ok(&mut d, "CREATE TABLE player (n INT, colour TEXT)");
    ok(&mut d, "INSERT INTO player (n, colour) VALUES (9, 'red')");
    assert_eq!(rows(&mut d, "SELECT * FROM player"), "id,n,colour: 1|9|red");
    assert_eq!(rows(&mut d, "UPDATE player SET colour = 'blue' WHERE id = 1"), "ok");
    assert_eq!(rows(&mut d, "SELECT colour FROM player"), "colour: blue");
}
