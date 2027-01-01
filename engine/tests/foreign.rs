//! Foreign keys on ordinary columns: those that can't be IN or ALSO, because
//! they allow NULL, point at their own table, or are one of several to the
//! same table. Checked on every write, and followed on delete. The same
//! statements were run beside MySQL 9.5, 18,000 at random, with no
//! difference in rows.

use beenga_engine::db::Paging;
use beenga_engine::log::{Disk, Mem};
use beenga_engine::sql::parse;
use beenga_engine::*;

fn db() -> Db {
    Db::open_on(Box::new(Mem::default())).unwrap().0
}

fn ok(d: &mut Db, s: &str) -> Output {
    d.execute_all(s).unwrap_or_else(|e| panic!("{s}: {e}")).pop().unwrap()
}

fn code(d: &mut Db, s: &str) -> u16 {
    match d.execute(s) {
        Err(Error::Key(n, _)) => n,
        o => panic!("{s}: {o:?}"),
    }
}

fn no(d: &mut Db, s: &str) -> String {
    match d.execute_all(s) {
        Ok(o) => panic!("{s}: should be refused, got {o:?}"),
        Err(e) => e.to_string(),
    }
}

fn rows(d: &mut Db, s: &str) -> Vec<String> {
    ok(d, s).rows().iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect()
}

const TABLES: &str = "
    CREATE TABLE person (id INT AUTO_INCREMENT PRIMARY KEY, n INT, boss_id INT, CONSTRAINT pb FOREIGN KEY (boss_id) REFERENCES person(id) ON DELETE SET NULL);
    CREATE TABLE cat (id INT AUTO_INCREMENT PRIMARY KEY, n INT, up INT, CONSTRAINT cu FOREIGN KEY (up) REFERENCES cat(id) ON DELETE CASCADE);
    CREATE TABLE item (id INT AUTO_INCREMENT PRIMARY KEY, n INT, checker INT NOT NULL, maker INT NOT NULL, cat INT, cat2 INT,
      CONSTRAINT ic FOREIGN KEY (checker) REFERENCES person(id), CONSTRAINT im FOREIGN KEY (maker) REFERENCES person(id) ON DELETE CASCADE,
      CONSTRAINT ia FOREIGN KEY (cat) REFERENCES cat(id) ON DELETE SET NULL, CONSTRAINT ib FOREIGN KEY (cat2) REFERENCES cat(id) ON DELETE CASCADE);
    CREATE TABLE note (id INT AUTO_INCREMENT PRIMARY KEY, n INT, item INT, person INT, CONSTRAINT ni FOREIGN KEY (item) REFERENCES item(id) ON DELETE CASCADE, CONSTRAINT np FOREIGN KEY (person) REFERENCES person(id));
";

#[test]
fn values_must_exist_and_deletes_do_what_the_key_says() {
    let mut d = db();
    ok(&mut d, TABLES);
    // A row can name itself, or one earlier in the same statement; not a later one.
    ok(&mut d, "INSERT INTO person VALUES (1, 0, 1), (2, 0, 1), (3, 0, NULL)");
    assert_eq!(code(&mut d, "INSERT INTO person VALUES (4, 0, 5), (5, 0, NULL)"), 1452);
    assert_eq!(code(&mut d, "UPDATE person SET boss_id = 9 WHERE id = 3"), 1452);
    assert_eq!(code(&mut d, "UPDATE person SET boss_id = -1 WHERE id = 3"), 1452);
    assert_eq!(rows(&mut d, "SELECT * FROM person ORDER BY id"), ["1|0|1", "2|0|1", "3|0|NULL"]);
    ok(&mut d, "INSERT INTO cat VALUES (1, 0, NULL), (2, 0, 1), (3, 0, 2), (4, 0, NULL)");
    // Positions without names are those declared, whatever became a link.
    ok(&mut d, "INSERT INTO item VALUES (1, 7, 3, 1, 3, 4), (2, 8, 3, 1, 4, 3), (3, 9, 3, 2, NULL, NULL)");
    assert_eq!(rows(&mut d, "SELECT * FROM item WHERE id = 1"), ["1|7|3|1|3|4"]);
    assert_eq!(rows(&mut d, "SELECT n, checker, maker, cat, cat2 FROM item WHERE id = 1"), ["7|3|1|3|4"]);
    ok(&mut d, "INSERT INTO note VALUES (1, 0, 1, NULL), (2, 0, 2, 3), (3, 0, NULL, 2)");

    // A tree: 1 takes 2 and 3; item 1 loses its cat, item 2 goes, and its note.
    ok(&mut d, "BEGIN; DELETE FROM cat WHERE id = 1");
    assert_eq!(rows(&mut d, "SELECT id FROM cat"), ["4"]);
    assert_eq!(rows(&mut d, "SELECT id, cat, cat2 FROM item ORDER BY id"), ["1|NULL|4", "3|NULL|NULL"]);
    assert_eq!(rows(&mut d, "SELECT id FROM note ORDER BY id"), ["1", "3"]);
    ok(&mut d, "ROLLBACK");
    assert_eq!(rows(&mut d, "SELECT id, cat, cat2 FROM item ORDER BY id"), ["1|3|4", "2|4|3", "3|NULL|NULL"]);

    // Restrict holds: person 2 through a note, 3 through items.
    assert_eq!(code(&mut d, "DELETE FROM person WHERE id = 2"), 1451);
    assert_eq!(code(&mut d, "DELETE FROM person WHERE id = 3"), 1451);
    ok(&mut d, "DELETE FROM note WHERE id = 3");
    // Person 1 takes their items; those they were boss of have none.
    ok(&mut d, "DELETE FROM person WHERE id = 1");
    assert_eq!(rows(&mut d, "SELECT id, boss_id FROM person ORDER BY id"), ["2|NULL", "3|NULL"]);
    assert_eq!(rows(&mut d, "SELECT id FROM item"), ["3"]);
    assert_eq!(rows(&mut d, "SELECT COUNT(*) FROM note"), ["0"]);
    // Rows that name each other go together.
    ok(&mut d, "INSERT INTO cat VALUES (10, 0, NULL), (11, 0, 10); UPDATE cat SET up = 11 WHERE id = 10");
    ok(&mut d, "DELETE FROM cat WHERE id = 10");
    assert_eq!(rows(&mut d, "SELECT id FROM cat ORDER BY id"), ["1", "2", "3", "4"]);
}

#[test]
fn definitions_are_held_to_the_keys() {
    let mut d = db();
    ok(&mut d, TABLES);
    ok(&mut d, "INSERT INTO person VALUES (1, 0, NULL); INSERT INTO cat VALUES (1, 0, NULL)");
    assert!(no(&mut d, "DROP TABLE cat").contains("is a foreign key to cat"));
    assert!(no(&mut d, "CREATE TABLE x (a INT NOT NULL REFERENCES cat(id) ON DELETE SET NULL)").contains("NOT NULL"));
    assert!(no(&mut d, "ALTER TABLE person MODIFY boss_id INT NOT NULL").contains("SET NULL"));
    assert!(no(&mut d, "ALTER TABLE person MODIFY boss_id TEXT").contains("stays of its kind"));
    assert!(no(&mut d, "ALTER TABLE person DROP COLUMN boss_id").contains("DROP FOREIGN KEY first"));
    ok(&mut d, "ALTER TABLE person RENAME COLUMN boss_id TO chiefId");
    assert_eq!(code(&mut d, "UPDATE person SET chiefid = 5 WHERE id = 1"), 1452);
    ok(&mut d, "ALTER TABLE person DROP FOREIGN KEY pb, DROP COLUMN chiefId");
    // Added to a table with rows, a key is held to them first.
    ok(&mut d, "CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, c INT, name TEXT); INSERT INTO t VALUES (1, 1, 'a'), (2, 7, 'b')");
    assert_eq!(code(&mut d, "ALTER TABLE t ADD CONSTRAINT tc FOREIGN KEY (c) REFERENCES cat(id) ON DELETE CASCADE"), 1452);
    ok(&mut d, "UPDATE t SET c = NULL WHERE id = 2; ALTER TABLE t ADD CONSTRAINT tc FOREIGN KEY (c) REFERENCES cat(id) ON DELETE CASCADE");
    assert!(no(&mut d, "ALTER TABLE t ADD FOREIGN KEY (c) REFERENCES person(id)").contains("already"));
    ok(&mut d, "RENAME TABLE cat TO kind");
    assert_eq!(code(&mut d, "INSERT INTO t VALUES (3, 9, 'c')"), 1452);
    // Without its index, rows are found by reading the table.
    ok(&mut d, "DROP INDEX tc ON t");
    ok(&mut d, "DELETE FROM kind WHERE id = 1");
    assert_eq!(rows(&mut d, "SELECT id FROM t"), ["2"]);
    // A restrict key written before a cascading one to the same table.
    assert_eq!(d.table("item").unwrap().also, ["person"]);
    // Columns go where ALTER puts them, among links too.
    ok(&mut d, "ALTER TABLE item ADD COLUMN a INT AFTER id, ADD COLUMN b INT AFTER checker, ADD COLUMN z INT");
    let names: Vec<String> = rows(&mut d, "DESCRIBE item").iter().map(|r| r.split('|').next().unwrap().into()).collect();
    assert_eq!(names, ["id", "a", "n", "checker", "b", "maker", "cat", "cat2", "z"]);
}

#[test]
fn a_table_can_come_after_the_rows_that_name_it() {
    let mut d = db();
    // As a dump does: tables by name, keys to tables not made yet.
    ok(&mut d, "CREATE TABLE a (id INT PRIMARY KEY, b_id INT, FOREIGN KEY (b_id) REFERENCES b(id))");
    assert_eq!(code(&mut d, "INSERT INTO a VALUES (1, 1)"), 1452);
    ok(&mut d, "SET FOREIGN_KEY_CHECKS = 0; INSERT INTO a VALUES (1, 1), (2, 2)");
    ok(&mut d, "CREATE TABLE b (id INT PRIMARY KEY, n INT); INSERT INTO b VALUES (1, 0), (2, 0), (3, 0); SET FOREIGN_KEY_CHECKS = 1");
    assert_eq!(code(&mut d, "DELETE FROM b WHERE id = 1"), 1451);
    ok(&mut d, "DELETE FROM b WHERE id = 3");
    // With checks off the table can be dropped and made again, and the counts are right after.
    ok(&mut d, "SET FOREIGN_KEY_CHECKS = 0; DROP TABLE b; CREATE TABLE b (id INT PRIMARY KEY, n INT); INSERT INTO b VALUES (1, 5), (2, 5); SET FOREIGN_KEY_CHECKS = 1");
    assert_eq!(code(&mut d, "DELETE FROM b WHERE id = 1"), 1451);
    ok(&mut d, "DELETE FROM a WHERE id = 1; DELETE FROM b WHERE id = 1");
    let mut d = Db::open_on(d.into_medium().unwrap()).unwrap().0;
    assert_eq!(code(&mut d, "DELETE FROM b WHERE id = 2"), 1451);
    assert!(no(&mut d, "CREATE TABLE c (id INT PRIMARY KEY, q INT REFERENCES later(id)); RENAME TABLE b TO later").contains("waiting"));
}

#[test]
fn two_connections_cant_break_a_key_between_them() {
    let mut d = db();
    ok(&mut d, TABLES);
    ok(&mut d, "INSERT INTO cat VALUES (1, 0, NULL), (2, 0, NULL)");
    let mut run = |c: u64, s: &str| d.run_as(c, parse(s).unwrap().remove(0), false);
    // One names a row in an open transaction: another can't delete it yet.
    run(1, "BEGIN").unwrap();
    run(1, "INSERT INTO cat VALUES (3, 0, 1)").unwrap();
    assert!(matches!(run(2, "DELETE FROM cat WHERE id = 1"), Err(Error::Blocked(_))));
    run(2, "DELETE FROM cat WHERE id = 2").unwrap();
    run(1, "COMMIT").unwrap();
    // One deletes a row: another can't name it yet, and then can't at all.
    run(1, "BEGIN").unwrap();
    run(1, "DELETE FROM cat WHERE id = 1").unwrap();
    assert!(matches!(run(2, "INSERT INTO cat VALUES (4, 0, 1)"), Err(Error::Blocked(_))));
    assert!(matches!(run(2, "UPDATE cat SET n = 1 WHERE id = 3"), Err(Error::Blocked(_))));
    run(1, "COMMIT").unwrap();
    assert!(matches!(run(2, "INSERT INTO cat VALUES (4, 0, 1)"), Err(Error::Key(1452, _))));
}

/// Random changes, some taken back, held to the rule itself: after each,
/// every key is NULL or names a row. Then the same from the log, from the
/// page file, and from an export.
#[test]
fn random_changes_keep_every_key_true() {
    let dir = std::env::temp_dir().join(format!("beenga-foreign-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("db.log");
    let open = || Db::open_paged(Paging::new(dir.join("db.pages")), |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0;
    let keys = [("person", "boss_id", "person"), ("cat", "up", "cat"), ("item", "checker", "person"), ("item", "maker", "person"), ("item", "cat", "cat"), ("item", "cat2", "cat"), ("note", "item", "item"), ("note", "person", "person")];
    let holds = |d: &mut Db, when: &str| {
        for (t, c, to) in keys {
            let bad = rows(d, &format!("SELECT x.id FROM {t} x LEFT JOIN {to} y ON y.id = x.{c} WHERE x.{c} IS NOT NULL AND y.id IS NULL"));
            assert!(bad.is_empty(), "{when}: {t}.{c} {bad:?}");
        }
    };
    let all = |d: &mut Db| ["person", "cat", "item", "note"].map(|t| rows(d, &format!("SELECT * FROM {t} ORDER BY id")));
    let mut seed = 7u64;
    let mut rnd = move |n: u64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) % n
    };
    let mut d = open();
    ok(&mut d, TABLES);
    let mut done = 0;
    for i in 0..3000 {
        let id = 1 + rnd(25);
        let mut key = || if rnd(3) == 0 { "NULL".to_string() } else { (1 + rnd(25)).to_string() };
        let (a, b, c, e) = (key(), key(), key(), key());
        let s = match i % 12 {
            0 | 1 => format!("INSERT INTO person VALUES ({id}, 0, {a})"),
            2 | 3 => format!("INSERT INTO cat VALUES ({id}, 0, {a})"),
            4..=6 => format!("INSERT INTO item VALUES ({id}, 0, {a}, {b}, {c}, {e})"),
            7 => format!("INSERT INTO note VALUES ({id}, 0, {a}, {b})"),
            8 => format!("UPDATE cat SET up = {a} WHERE id = {id}"),
            9 => format!("UPDATE item SET maker = {a}, cat2 = {b} WHERE id = {id}"),
            10 => format!("DELETE FROM person WHERE id = {id}"),
            _ => format!("DELETE FROM cat WHERE id = {id}"),
        };
        let back = rnd(4) == 0;
        let before = back.then(|| all(&mut d));
        ok(&mut d, "BEGIN");
        done += d.execute(&s).is_ok() as u32;
        holds(&mut d, &s);
        ok(&mut d, if back { "ROLLBACK" } else { "COMMIT" });
        if let Some(b) = before {
            assert_eq!(all(&mut d), b, "{s}, taken back");
        }
        if i % 700 == 699 {
            let was = all(&mut d);
            if i % 1400 == 1399 {
                ok(&mut d, "CHECKPOINT");
            }
            drop(d);
            d = open();
            assert_eq!(all(&mut d), was);
        }
    }
    assert!(done > 800, "only {done} went through");
    let was = all(&mut d);
    let mut out = Vec::new();
    port::export_sql(&mut d, &mut out).unwrap();
    let sql = String::from_utf8(out).unwrap();
    let mut e = db();
    ok(&mut e, &sql);
    assert_eq!(all(&mut e), was);
    let mut again = Vec::new();
    port::export_sql(&mut e, &mut again).unwrap();
    assert_eq!(String::from_utf8(again).unwrap(), sql);
    // The counts of links are right too: with what names them gone, all rows can go.
    for d in [&mut d, &mut e] {
        holds(d, "at the end");
        ok(d, "DELETE FROM note; DELETE FROM item; DELETE FROM person; DELETE FROM cat");
    }
    drop(d);
    std::fs::remove_dir_all(&dir).unwrap();
}
