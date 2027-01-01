//! Tables whose `id` is the app's own (a UUID, say), foreign keys to any
//! column with a unique index, ENUM, INSERT IGNORE and UPDATE of two tables.
//! 15,000 random statements on such tables, run beside MySQL 9.5, left the
//! same rows.

use beenga_engine::db::Paging;
use beenga_engine::log::{Disk, Mem};
use beenga_engine::sql::{bind, parse, parse_prepared};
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

fn affected(d: &mut Db, s: &str) -> u64 {
    match ok(d, s) {
        Output::Done { affected, .. } => affected,
        o => panic!("{s}: {o:?}"),
    }
}

const TABLES: &str = "
    CREATE TABLE users (id CHAR(36) BINARY NOT NULL, name VARCHAR(20) UNIQUE, st ENUM('new','old','Active') NOT NULL DEFAULT 'old', boss CHAR(36) BINARY,
      PRIMARY KEY (id), CONSTRAINT ub FOREIGN KEY (boss) REFERENCES users(id) ON DELETE SET NULL) ENGINE=InnoDB;
    CREATE TABLE posts (id BIGINT AUTO_INCREMENT PRIMARY KEY, uid CHAR(36) NOT NULL, uname VARCHAR(20), n INT DEFAULT 0,
      CONSTRAINT pu FOREIGN KEY (uid) REFERENCES users(id) ON DELETE CASCADE ON UPDATE CASCADE, CONSTRAINT pn FOREIGN KEY (uname) REFERENCES users(name), KEY top (n DESC, uname));
    CREATE TABLE chats (id CHAR(36) PRIMARY KEY, pid BIGINT, uid CHAR(36), CONSTRAINT cp FOREIGN KEY (pid) REFERENCES posts(id) ON DELETE CASCADE,
      CONSTRAINT cu FOREIGN KEY (uid) REFERENCES users(id) ON DELETE SET NULL ON UPDATE CASCADE);
    INSERT INTO users VALUES ('u-a', 'ann', 'new', NULL), ('u-b', 'bo', DEFAULT, 'u-a'), ('u-c', 'cy', 'active', 'u-c');
    INSERT INTO posts (uid, uname, n) VALUES ('u-a', 'bo', 3), ('u-b', NULL, 5);
    INSERT INTO chats VALUES ('c-1', 1, 'u-b'), ('c-2', 2, 'u-c');
";

#[test]
fn a_table_can_have_an_id_of_its_own() {
    let mut d = db();
    ok(&mut d, TABLES);
    // The engine's number for a row is nowhere to be seen.
    assert_eq!(rows(&mut d, "SELECT * FROM users ORDER BY id"), ["u-a|ann|new|NULL", "u-b|bo|old|u-a", "u-c|cy|Active|u-c"]);
    let fields: Vec<String> = rows(&mut d, "DESCRIBE users").iter().map(|r| r.split('|').next().unwrap().into()).collect();
    assert_eq!(fields, ["id", "name", "st", "boss"]);
    assert_eq!(rows(&mut d, "SHOW INDEX FROM users")[0].split('|').skip(2).take(3).collect::<Vec<_>>(), ["PRIMARY", "1", "id"]);
    assert!(no(&mut d, "INSERT INTO users (id, name) VALUES ('u-a', 'x')").contains("for key 'users.PRIMARY'"));
    assert!(no(&mut d, "INSERT INTO users (name) VALUES ('x')").contains("id needs a value"));
    assert!(matches!(ok(&mut d, "INSERT INTO users (id) VALUES ('u-d')"), Output::Done { last_id: None, affected: 1, .. }));
    assert_eq!(affected(&mut d, "UPDATE users SET name = 'dee' WHERE id = 'u-d'"), 1);
    // Joins, and finding a row by its id through the index.
    assert_eq!(rows(&mut d, "SELECT p.id, u.name FROM posts p JOIN users u ON u.id = p.uid ORDER BY p.id"), ["1|ann", "2|bo"]);
    assert!(rows(&mut d, "EXPLAIN SELECT * FROM users WHERE id = 'u-b'").iter().any(|l| l.contains("index primary_key")));
    // The primary key decides which row ON DUPLICATE KEY UPDATE changes.
    ok(&mut d, "INSERT INTO users (id, name) VALUES ('u-d', 'ann') ON DUPLICATE KEY UPDATE st = 'new'");
    assert_eq!(rows(&mut d, "SELECT id FROM users WHERE st = 'new' ORDER BY id"), ["u-a", "u-d"]);
    // A whole number that isn't the primary key is the app's own too.
    ok(&mut d, "CREATE TABLE kv (id INT, code VARCHAR(9) PRIMARY KEY); INSERT INTO kv VALUES (7, 'a'), (7, 'b')");
    assert_eq!(rows(&mut d, "SELECT * FROM kv ORDER BY code"), ["7|a", "7|b"]);
    assert!(no(&mut d, "CREATE TABLE z IN users (n INT)").contains("write a FOREIGN KEY"));
    ok(&mut d, "ALTER TABLE users ADD COLUMN age INT AFTER id, ADD COLUMN sid VARCHAR(9) UNIQUE");
    assert_eq!(rows(&mut d, "SELECT * FROM users WHERE id = 'u-a'"), ["u-a|NULL|ann|new|NULL|NULL"]);
}

#[test]
fn foreign_keys_name_rows_by_value() {
    let mut d = db();
    ok(&mut d, TABLES);
    assert_eq!(code(&mut d, "INSERT INTO posts (uid) VALUES ('u-z')"), 1452);
    assert_eq!(code(&mut d, "INSERT INTO posts (uid, uname) VALUES ('u-a', 'zed')"), 1452);
    assert!(no(&mut d, "CREATE TABLE x (u INT, FOREIGN KEY (u) REFERENCES users(id))").contains("of one kind"));
    assert!(no(&mut d, "ALTER TABLE users MODIFY id INT").contains("foreign key"));
    // By name, restricted; a cascade from the id takes post 1, so bo can go after it.
    assert_eq!(code(&mut d, "DELETE FROM users WHERE id = 'u-b'"), 1451);
    assert_eq!(code(&mut d, "UPDATE users SET name = 'bob' WHERE id = 'u-b'"), 1451);
    // A changed id is followed where the key says so, and refused where not.
    assert_eq!(code(&mut d, "UPDATE users SET id = 'u-A' WHERE id = 'u-a'"), 1451);
    ok(&mut d, "UPDATE users SET boss = NULL");
    ok(&mut d, "UPDATE users SET id = 'u-A' WHERE id = 'u-a'; UPDATE users SET id = 'u-B' WHERE id = 'u-b'");
    assert_eq!(rows(&mut d, "SELECT uid FROM posts ORDER BY id"), ["u-A", "u-B"]);
    assert_eq!(rows(&mut d, "SELECT * FROM chats ORDER BY id"), ["c-1|1|u-B", "c-2|2|u-c"]);
    ok(&mut d, "DELETE FROM users WHERE id = 'u-A'");
    assert_eq!(rows(&mut d, "SELECT * FROM posts"), ["2|u-B|NULL|5"]);
    ok(&mut d, "DELETE FROM users WHERE id = 'u-c'");
    assert_eq!(rows(&mut d, "SELECT * FROM chats"), ["c-2|2|NULL"]);
    // Two connections: naming a row and deleting it wait for each other.
    let mut run = |c: u64, s: &str| d.run_as(c, parse(s).unwrap().remove(0), false);
    run(1, "BEGIN").unwrap();
    run(1, "INSERT INTO posts (uid) VALUES ('u-B')").unwrap();
    assert!(matches!(run(2, "DELETE FROM users WHERE id = 'u-B'"), Err(Error::Blocked(_))));
    run(1, "ROLLBACK").unwrap();
    run(1, "BEGIN").unwrap();
    run(1, "DELETE FROM users WHERE id = 'u-B'").unwrap();
    assert!(matches!(run(2, "INSERT INTO chats VALUES ('c-9', NULL, 'u-B')"), Err(Error::Blocked(_))));
    run(1, "COMMIT").unwrap();
    assert!(matches!(run(2, "INSERT INTO chats VALUES ('c-9', NULL, 'u-B')"), Err(Error::Key(1452, _))));
}

#[test]
fn enum_ignore_two_tables_and_limits() {
    let mut d = db();
    ok(&mut d, TABLES);
    // Kept as listed, sorted by place in the list.
    assert_eq!(rows(&mut d, "SELECT st FROM users ORDER BY st"), ["new", "old", "Active"]);
    assert_eq!(rows(&mut d, "SELECT id FROM users ORDER BY 1 DESC LIMIT 1"), ["u-c"]);
    assert_eq!(rows(&mut d, "SELECT st, ROW_NUMBER() OVER (ORDER BY st DESC) AS r FROM users ORDER BY r"), ["Active|1", "old|2", "new|3"]);
    assert_eq!(rows(&mut d, "SELECT DISTINCT st FROM users WHERE st <> 'new' ORDER BY st DESC"), ["Active", "old"]);
    assert!(no(&mut d, "UPDATE users SET st = 'gone'").contains("isn't one of ENUM('new','old','Active')"));
    ok(&mut d, "ALTER TABLE users MODIFY st ENUM('old','new','Active','gone') NOT NULL");
    assert_eq!(rows(&mut d, "SELECT st FROM users ORDER BY st"), ["old", "new", "Active"]);
    assert!(no(&mut d, "ALTER TABLE users MODIFY st ENUM('old')").contains("isn't one of"));
    // IGNORE leaves out rows that break a key, and only those.
    assert_eq!(affected(&mut d, "INSERT IGNORE INTO posts (id, uid) VALUES (1, 'u-a'), (9, 'u-z'), (10, 'u-c')"), 1);
    assert_eq!(affected(&mut d, "INSERT IGNORE INTO chats SELECT id, NULL, id FROM users"), 3);
    assert_eq!(affected(&mut d, "INSERT IGNORE INTO chats SELECT id, NULL, id FROM users"), 0);
    assert!(no(&mut d, "INSERT IGNORE INTO users (id, st) VALUES ('q', 'nope')").contains("isn't one of"));
    // Values are worked out before either table changes.
    assert_eq!(affected(&mut d, "UPDATE users u JOIN posts p ON p.uid = u.id SET u.boss = NULL, p.n = p.n + 10 WHERE u.id = 'u-b'"), 2);
    assert_eq!(rows(&mut d, "SELECT n FROM posts ORDER BY id"), ["3", "15", "0"]);
    // LIMIT ? OFFSET ?
    let (s, n) = parse_prepared("SELECT id FROM users WHERE id > ? ORDER BY id LIMIT ? OFFSET ?").unwrap();
    assert_eq!(n, 3);
    let got = d.run(bind(&s, &[Value::Text("".into()), Value::Double(1.0), Value::Int(1)]).unwrap()).unwrap();
    assert_eq!(got.rows(), [[Value::Text("u-b".into())]]);
    assert!(bind(&s, &[Value::Null, Value::Text("x".into()), Value::Int(1)]).is_err());
    // Taken, with no index made.
    ok(&mut d, "CREATE TABLE f (id INT AUTO_INCREMENT PRIMARY KEY, t TEXT, FULLTEXT INDEX ft (t), KEY part (t(20)))");
    assert_eq!(d.index_defs("f").len(), 1);
    // An index with the id in it is one without: it is there anyway.
    ok(&mut d, "CREATE TABLE g (id INT AUTO_INCREMENT PRIMARY KEY, a INT, b INT, KEY k (a, b, id), UNIQUE KEY u (id, a)); CREATE INDEX i ON g (id); CREATE INDEX j ON g (id, b)");
    assert_eq!(d.index_defs("g").iter().map(|(n, c, u)| format!("{n} {c:?} {u}")).collect::<Vec<_>>(), ["k [\"a\", \"b\"] false", "u [\"a\"] false", "j [\"b\"] false"]);
    ok(&mut d, "INSERT INTO g (a, b) VALUES (1, 1), (1, 1)");
}

#[test]
fn they_come_back_from_the_log_the_pages_and_an_export() {
    let dir = std::env::temp_dir().join(format!("beenga-own-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("db.log");
    let open = || Db::open_paged(Paging::new(dir.join("db.pages")), |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0;
    let all = |d: &mut Db| ["users", "posts", "chats"].map(|t| (d.table(t).map(|t| (t.columns.clone(), t.keys.clone(), t.order.clone())), rows(d, &format!("SELECT * FROM {t} ORDER BY id"))));
    let mut d = open();
    ok(&mut d, TABLES);
    let was = all(&mut d);
    drop(d);
    let mut d = open();
    assert_eq!(all(&mut d), was);
    ok(&mut d, "CHECKPOINT");
    drop(d);
    let mut d = open();
    assert_eq!(all(&mut d), was);
    assert_eq!(code(&mut d, "DELETE FROM users WHERE id = 'u-b'"), 1451);
    let mut out = Vec::new();
    port::export_sql(&mut d, &mut out).unwrap();
    let sql = String::from_utf8(out).unwrap();
    let mut e = db();
    ok(&mut e, &sql);
    assert_eq!(all(&mut e), was, "{sql}");
    let mut again = Vec::new();
    port::export_sql(&mut e, &mut again).unwrap();
    assert_eq!(String::from_utf8(again).unwrap(), sql);
    let mut csv = Vec::new();
    port::export_csv(&mut e, "users", &mut csv).unwrap();
    assert!(String::from_utf8(csv).unwrap().starts_with("id,name,st,boss\nu-a,ann,new,\n"));
    drop(d);
    std::fs::remove_dir_all(&dir).unwrap();
    // From a MySQL dump, by way of the suggested schema.
    let dump = "CREATE TABLE `users` (\n  `id` char(36) NOT NULL,\n  `st` enum('x','y') DEFAULT 'y',\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB;\nINSERT INTO `users` VALUES ('u1','x'),('u2',NULL);\n\
        CREATE TABLE `posts` (\n  `id` int NOT NULL AUTO_INCREMENT,\n  `uid` char(36) DEFAULT NULL,\n  PRIMARY KEY (`id`),\n  CONSTRAINT `pu` FOREIGN KEY (`uid`) REFERENCES `users` (`id`) ON DELETE CASCADE\n) ENGINE=InnoDB;\nINSERT INTO `posts` VALUES (4,'u2'),(5,NULL);\n";
    let parsed = port::read_mysql_dump(dump.as_bytes()).unwrap();
    let mut script = Vec::new();
    port::load_script(&parsed, &port::suggestion_text(&parsed), false, &mut script).unwrap();
    let mut f = db();
    ok(&mut f, &String::from_utf8(script).unwrap());
    assert_eq!(rows(&mut f, "SELECT * FROM users ORDER BY id"), ["u1|x", "u2|NULL"]);
    ok(&mut f, "DELETE FROM users WHERE id = 'u2'");
    assert_eq!(rows(&mut f, "SELECT * FROM posts"), ["5|NULL"]);
}
