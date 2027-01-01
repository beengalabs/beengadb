//! A counting primary key under a name other than `id` (`gid BIGINT
//! AUTO_INCREMENT PRIMARY KEY`): it is the number the engine gives each row,
//! shown by that name. Found by a real app's schema.

use beenga_engine::db::Paging;
use beenga_engine::log::{Disk, Mem};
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

fn last_id(d: &mut Db, s: &str) -> Option<u64> {
    match ok(d, s) {
        Output::Done { last_id, .. } => last_id,
        o => panic!("{s}: {o:?}"),
    }
}

/// As mysqldump writes them: the key named last, an index on the key
/// alone, a start for the count, and one table with an `id` of its own too.
const TABLES: &str = "
    CREATE TABLE `gifts` (`gid` bigint NOT NULL AUTO_INCREMENT, `name` varchar(45) DEFAULT NULL, `exps` int DEFAULT NULL,
      PRIMARY KEY (`gid`), KEY `idx_gifts_gid` (`gid`), KEY `by_name` (`name`,`gid`)) ENGINE=InnoDB AUTO_INCREMENT=16 DEFAULT CHARSET=utf8mb4;
    CREATE TABLE `album` (`name` varchar(20), `albumid` bigint NOT NULL AUTO_INCREMENT, `id` varchar(45) NOT NULL, PRIMARY KEY (`albumid`), UNIQUE KEY `uid` (`id`));
    CREATE TABLE members (Mid INT UNSIGNED AUTO_INCREMENT PRIMARY KEY, who VARCHAR(10));
    CREATE TABLE giftxn (gtxnid BIGINT NOT NULL AUTO_INCREMENT, gid BIGINT NOT NULL, mid INT, n INT, PRIMARY KEY (gtxnid),
      CONSTRAINT tg FOREIGN KEY (gid) REFERENCES gifts (gid) ON DELETE CASCADE, CONSTRAINT tm FOREIGN KEY (mid) REFERENCES members (mid) ON DELETE SET NULL);
";

#[test]
fn the_key_counts_up_and_finds_its_row() {
    let mut d = db();
    ok(&mut d, TABLES);
    // It starts where the table says, and is what LAST_INSERT_ID gives.
    assert_eq!(last_id(&mut d, "INSERT INTO gifts (name) VALUES ('rose')"), Some(16));
    assert_eq!(last_id(&mut d, "INSERT INTO gifts (name, gid) VALUES ('ring', 40)"), Some(40));
    assert_eq!(last_id(&mut d, "INSERT INTO gifts (name, exps) VALUES ('car', 9), ('cup', 2)"), Some(41));
    // NULL and no value both ask for the next one.
    assert_eq!(last_id(&mut d, "INSERT INTO gifts (gid, name) VALUES (NULL, 'hat')"), Some(43));
    assert_eq!(last_id(&mut d, "INSERT INTO gifts VALUES (NULL, 'pen', 1)"), Some(44));
    assert_eq!(code(&mut d, "INSERT INTO gifts (gid, name) VALUES (40, 'again')"), 1062);
    assert_eq!(rows(&mut d, "SELECT * FROM gifts ORDER BY gid"), ["16|rose|NULL", "40|ring|NULL", "41|car|9", "42|cup|2", "43|hat|NULL", "44|pen|1"]);
    assert_eq!(rows(&mut d, "SELECT gid, name FROM gifts WHERE gid = 41"), ["41|car"]);
    assert_eq!(rows(&mut d, "SELECT g.GID FROM gifts g WHERE g.gid IN (16, 42) ORDER BY 1 DESC"), ["42", "16"]);
    // Looked for by the key, one row is read, not the table.
    let plan = rows(&mut d, "EXPLAIN SELECT * FROM gifts WHERE gid = 41").join("\n");
    assert!(plan.contains("one row by id") && plan.contains("at most 1 rows read"), "{plan}");
    ok(&mut d, "UPDATE gifts SET exps = exps + 1 WHERE gid = 41");
    ok(&mut d, "DELETE FROM gifts WHERE gid = 16");
    assert_eq!(rows(&mut d, "SELECT gid, exps FROM gifts WHERE gid < 42 ORDER BY gid"), ["40|NULL", "41|10"]);
    assert_eq!(rows(&mut d, "SELECT MAX(gid), MIN(gid), COUNT(*) FROM gifts"), ["44|40|5"]);
    // There is no column `id` here, and the key isn't a second column.
    assert!(no(&mut d, "SELECT id FROM gifts").contains("id"));
    ok(&mut d, "ALTER TABLE gifts AUTO_INCREMENT = 100");
    assert_eq!(last_id(&mut d, "INSERT INTO gifts (name) VALUES ('top')"), Some(100));
    // Its name is kept as written; any case finds it.
    assert_eq!(last_id(&mut d, "INSERT INTO members (who) VALUES ('a'), ('b')"), Some(1));
    assert_eq!(rows(&mut d, "SELECT mid, MID, who FROM members WHERE Mid = 2"), ["2|2|b"]);
    match ok(&mut d, "SELECT * FROM members") {
        Output::Rows { columns, .. } => assert_eq!(columns.iter().map(|c| c.shown.clone().unwrap_or(c.name.clone())).collect::<Vec<_>>(), ["Mid", "who"]),
        o => panic!("{o:?}"),
    }
}

#[test]
fn an_id_beside_it_is_a_column_like_the_others() {
    let mut d = db();
    ok(&mut d, TABLES);
    assert_eq!(last_id(&mut d, "INSERT INTO album (name, id) VALUES ('a', 'x-1'), ('b', 'x-2')"), Some(1));
    // The columns come in the order declared: the key is second here.
    assert_eq!(rows(&mut d, "SELECT * FROM album ORDER BY albumid"), ["a|1|x-1", "b|2|x-2"]);
    assert_eq!(rows(&mut d, "SELECT name FROM album WHERE id = 'x-2'"), ["b"]);
    assert_eq!(rows(&mut d, "SELECT id FROM album WHERE albumid = 1"), ["x-1"]);
    assert_eq!(code(&mut d, "INSERT INTO album (name, id) VALUES ('c', 'x-1')"), 1062);
    ok(&mut d, "INSERT INTO album VALUES ('d', 9, 'x-9')");
    assert_eq!(rows(&mut d, "SELECT albumid, id FROM album WHERE name = 'd'"), ["9|x-9"]);
    ok(&mut d, "UPDATE album SET id = 'x-3' WHERE albumid = 2");
    assert_eq!(rows(&mut d, "SELECT albumid FROM album WHERE id = 'x-3'"), ["2"]);
}

#[test]
fn foreign_keys_to_it_are_held() {
    let mut d = db();
    ok(&mut d, TABLES);
    ok(&mut d, "INSERT INTO gifts (name) VALUES ('rose'), ('ring'); INSERT INTO members (who) VALUES ('a'), ('b')");
    ok(&mut d, "INSERT INTO giftxn (gid, mid, n) VALUES (16, 1, 1), (16, 2, 2), (17, 2, 3)");
    assert_eq!(code(&mut d, "INSERT INTO giftxn (gid, mid, n) VALUES (99, 1, 1)"), 1452);
    assert_eq!(code(&mut d, "INSERT INTO giftxn (gid, mid, n) VALUES (16, 77, 1)"), 1452);
    ok(&mut d, "DELETE FROM members WHERE mid = 2");
    assert_eq!(rows(&mut d, "SELECT gtxnid, gid, mid FROM giftxn ORDER BY gtxnid"), ["1|16|1", "2|16|NULL", "3|17|NULL"]);
    ok(&mut d, "DELETE FROM gifts WHERE gid = 16");
    assert_eq!(rows(&mut d, "SELECT gtxnid, gid FROM giftxn"), ["3|17"]);
    assert_eq!(rows(&mut d, "SELECT g.name, t.n FROM giftxn t JOIN gifts g ON g.gid = t.gid"), ["ring|3"]);
}

#[test]
fn what_it_cant_be_is_refused() {
    let mut d = db();
    for (sql, why) in [
        ("CREATE TABLE t (a INT AUTO_INCREMENT, b INT)", "primary key"),
        ("CREATE TABLE t (a INT AUTO_INCREMENT, b INT, PRIMARY KEY (a, b))", "primary key"),
        ("CREATE TABLE t (a INT AUTO_INCREMENT, b INT, PRIMARY KEY (b))", "primary key"),
        ("CREATE TABLE t (a VARCHAR(5) AUTO_INCREMENT PRIMARY KEY)", "whole-number"),
        ("CREATE TABLE t (a INT AUTO_INCREMENT PRIMARY KEY, b INT AUTO_INCREMENT)", "one column"),
        ("CREATE TABLE t (a INT AUTO_INCREMENT PRIMARY KEY, a INT)", "a"),
    ] {
        let e = no(&mut d, sql);
        assert!(e.contains(why), "{sql}: {e}");
    }
    assert!(d.table("t").is_none());
    ok(&mut d, TABLES);
    ok(&mut d, "INSERT INTO gifts (name) VALUES ('rose')");
    // The key is the row itself: it isn't dropped or set to something else.
    assert!(no(&mut d, "ALTER TABLE gifts DROP COLUMN gid").contains("gid"));
    for bad in ["INSERT INTO gifts (gid, name) VALUES (-1, 'x')", "INSERT INTO gifts (gid, name) VALUES ('abc', 'x')"] {
        no(&mut d, bad);
    }
    assert_eq!(rows(&mut d, "SELECT COUNT(*) FROM gifts"), ["1"]);
}

#[test]
fn alter_table_keeps_the_key() {
    let mut d = db();
    ok(&mut d, TABLES);
    ok(&mut d, "INSERT INTO gifts (name, exps) VALUES ('rose', 1), ('ring', 2)");
    ok(&mut d, "ALTER TABLE gifts ADD COLUMN pic VARCHAR(10) DEFAULT 'p' AFTER gid");
    ok(&mut d, "ALTER TABLE gifts ADD COLUMN first INT FIRST");
    ok(&mut d, "ALTER TABLE gifts ADD INDEX again (gid, exps)");
    ok(&mut d, "ALTER TABLE gifts ADD PRIMARY KEY (gid)");
    ok(&mut d, "ALTER TABLE gifts DROP COLUMN exps");
    assert_eq!(rows(&mut d, "SELECT * FROM gifts ORDER BY gid"), ["NULL|16|p|rose", "NULL|17|p|ring"]);
    assert_eq!(last_id(&mut d, "INSERT INTO gifts (name) VALUES ('car')"), Some(18));
    assert_eq!(rows(&mut d, "SELECT name FROM gifts WHERE gid = 18"), ["car"]);
    assert_eq!(d.table("gifts").unwrap().id_name.as_deref(), Some("gid"));
    ok(&mut d, "RENAME TABLE gifts TO presents");
    assert_eq!(rows(&mut d, "SELECT gid FROM presents WHERE gid = 17"), ["17"]);
}

#[test]
fn it_is_shown_as_mysql_shows_a_key() {
    let mut d = db();
    ok(&mut d, TABLES);
    let desc = rows(&mut d, "DESCRIBE gifts");
    assert!(desc[0].starts_with("gid|BIGINT UNSIGNED|NO|"), "{desc:?}");
    let ix = rows(&mut d, "SHOW INDEX FROM gifts");
    assert!(ix.iter().any(|l| l.contains("|PRIMARY|1|gid|")), "{ix:?}");
    // An index on the key alone adds nothing and isn't made; one with other
    // columns keeps those.
    assert!(!ix.iter().any(|l| l.contains("idx_gifts_gid")), "{ix:?}");
    assert!(ix.iter().any(|l| l.contains("|by_name|1|name|")) && !ix.iter().any(|l| l.contains("|by_name|2|")), "{ix:?}");
    let info = d.information_schema("beenga", &["beenga".to_string()], &|_| true).unwrap();
    let mut info = info;
    assert_eq!(rows(&mut info, "SELECT column_name, column_key, extra, ordinal_position FROM columns WHERE table_name = 'album' ORDER BY ordinal_position"), ["name||  |1", "albumid|PRI|auto_increment|2", "id|UNI||3"].map(|s| s.replace("||  |", "|||")));
    assert_eq!(rows(&mut info, "SELECT column_name FROM key_column_usage WHERE table_name = 'gifts' AND constraint_name = 'PRIMARY'"), ["gid"]);
    assert_eq!(rows(&mut info, "SELECT column_name, referenced_table_name, referenced_column_name FROM key_column_usage WHERE table_name = 'giftxn' AND referenced_table_name IS NOT NULL ORDER BY 1"), ["gid|gifts|gid", "mid|members|mid"]);
}

#[test]
fn it_comes_back_from_the_log_the_pages_and_an_export() {
    let dir = std::env::temp_dir().join(format!("beenga-idname-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("db.log");
    let open = || Db::open_paged(Paging::new(dir.join("db.pages")), |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0;
    let all = |d: &mut Db| {
        ["gifts", "album", "members", "giftxn"].map(|t| {
            let key = d.table(t).unwrap().id_name.clone().unwrap();
            (d.table(t).map(|t| (t.columns.clone(), t.keys.clone(), t.order.clone(), t.id_name.clone(), t.shown.clone())), rows(d, &format!("SELECT * FROM {t} ORDER BY {key}")), d.next_id(t))
        })
    };
    let mut d = open();
    ok(&mut d, TABLES);
    ok(&mut d, "INSERT INTO gifts (name, exps) VALUES ('rose', 1), ('ring', 2); INSERT INTO members (who) VALUES ('a'); INSERT INTO album (name, id) VALUES ('a', 'x-1')");
    ok(&mut d, "INSERT INTO giftxn (gid, mid, n) VALUES (16, 1, 1), (17, NULL, 2); DELETE FROM giftxn WHERE gtxnid = 2");
    let was = all(&mut d);
    drop(d);
    let mut d = open();
    assert_eq!(all(&mut d), was, "from the log");
    ok(&mut d, "CHECKPOINT");
    drop(d);
    let mut d = open();
    assert_eq!(all(&mut d), was, "from the pages");
    assert_eq!(rows(&mut d, "SELECT name FROM gifts WHERE gid = 17"), ["ring"]);
    let mut out = Vec::new();
    port::export_sql(&mut d, &mut out).unwrap();
    let sql = String::from_utf8(out).unwrap();
    let mut e = db();
    ok(&mut e, &sql);
    for (got, want) in all(&mut e).iter().zip(&was) {
        assert_eq!(got, want, "{sql}");
    }
    let mut again = Vec::new();
    port::export_sql(&mut e, &mut again).unwrap();
    assert_eq!(String::from_utf8(again).unwrap(), sql);
    let mut csv = Vec::new();
    port::export_csv(&mut e, "album", &mut csv).unwrap();
    assert_eq!(String::from_utf8(csv).unwrap(), "name,albumid,id\na,1,x-1\n");
    drop(d);
    std::fs::remove_dir_all(&dir).unwrap();
}
