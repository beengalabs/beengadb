//! CREATE TABLE written the MySQL way, as ORMs and hand-written schemas
//! send it: AUTO_INCREMENT PRIMARY KEY, UNIQUE columns, FOREIGN KEYs,
//! table options.

use beenga_engine::log::Mem;
use beenga_engine::*;

fn db() -> Db {
    Db::open_on(Box::new(Mem::default())).unwrap().0
}

fn ok(d: &mut Db, s: &str) -> Output {
    d.execute_all(s).unwrap_or_else(|e| panic!("{s}: {e}")).pop().unwrap()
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

fn cols(d: &mut Db, t: &str) -> Vec<String> {
    d.table(t).unwrap().columns.iter().map(|c| c.name.clone()).collect()
}

fn shop(d: &mut Db) {
    ok(
        d,
        "CREATE TABLE users (
           id INT NOT NULL AUTO_INCREMENT,
           email VARCHAR(255) NOT NULL UNIQUE,
           name VARCHAR(100) DEFAULT NULL COLLATE utf8mb4_unicode_ci,
           PRIMARY KEY (id)
         ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci AUTO_INCREMENT=100;
         CREATE TABLE posts (
           id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY,
           users_id INT NOT NULL,
           title VARCHAR(200) NOT NULL,
           KEY idx_users (users_id),
           CONSTRAINT fk_posts_users FOREIGN KEY (users_id) REFERENCES users (id) ON DELETE CASCADE ON UPDATE CASCADE
         ) ENGINE=InnoDB;
         CREATE TABLE tags (id INT PRIMARY KEY AUTO_INCREMENT, label VARCHAR(30) NOT NULL, UNIQUE KEY uq_label (label) USING BTREE);
         CREATE TABLE post_tags (
           posts_id BIGINT UNSIGNED NOT NULL REFERENCES posts(id) ON DELETE CASCADE,
           tags_id INT NOT NULL,
           added DATE,
           FOREIGN KEY (tags_id) REFERENCES tags (id),
           INDEX (tags_id)
         );",
    );
}

#[test]
fn keys_written_the_mysql_way_become_ids_owners_and_links() {
    let mut d = db();
    shop(&mut d);
    assert_eq!(cols(&mut d, "users"), ["email", "name"]);
    assert_eq!(cols(&mut d, "posts"), ["title"]);
    assert_eq!(d.table("posts").unwrap().parent.as_deref(), Some("users"));
    assert_eq!(d.table("post_tags").unwrap().parent.as_deref(), Some("posts"));
    assert_eq!(d.table("post_tags").unwrap().also, ["tags"]);

    // AUTO_INCREMENT=100 is the first id.
    ok(&mut d, "INSERT INTO users (email, name) VALUES ('a@x.test', 'Ann')");
    assert_eq!(rows(&mut d, "SELECT id FROM users"), ["100"]);
    // A UNIQUE column is a unique index.
    assert!(no(&mut d, "INSERT INTO users (email) VALUES ('a@x.test')").contains("unique"));
    assert!(no(&mut d, "INSERT INTO tags (label) VALUES ('x'), ('x')").contains("unique"));

    ok(&mut d, "INSERT INTO posts (users_id, title) VALUES (100, 'hello'); INSERT INTO tags (label) VALUES ('news'), ('misc')");
    ok(&mut d, "INSERT INTO post_tags (posts_id, tags_id) VALUES (1, 1), (1, 2)");
    assert!(no(&mut d, "INSERT INTO posts (users_id, title) VALUES (7, 'no one')").contains("no users"));
    // ON DELETE RESTRICT, the default, is ALSO: a tag in use can't go.
    assert!(no(&mut d, "DELETE FROM tags WHERE id = 1").contains("link to it"));
    // ON DELETE CASCADE is IN: a user takes their posts and the posts' tags with them.
    ok(&mut d, "DELETE FROM users WHERE id = 100");
    assert_eq!(rows(&mut d, "SELECT COUNT(*) FROM posts"), ["0"]);
    assert_eq!(rows(&mut d, "SELECT COUNT(*) FROM post_tags"), ["0"]);
    ok(&mut d, "DELETE FROM tags WHERE id = 1");
}

#[test]
fn other_primary_keys_and_indexes_are_kept_as_unique_indexes() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE kv (k VARCHAR(20), v TEXT, PRIMARY KEY (k))");
    assert!(!d.table("kv").unwrap().columns[0].nullable);
    ok(&mut d, "INSERT INTO kv (k, v) VALUES ('a', '1')");
    assert!(no(&mut d, "INSERT INTO kv (k, v) VALUES ('a', '2')").contains("unique"));
    assert!(!no(&mut d, "INSERT INTO kv (v) VALUES ('3')").is_empty());

    ok(&mut d, "CREATE TABLE pair (a INT NOT NULL, b INT NOT NULL, c INT, CONSTRAINT pk PRIMARY KEY (a, b), CONSTRAINT uq_c UNIQUE (c), UNIQUE INDEX (b, c), CONSTRAINT pos CHECK (a > 0))");
    ok(&mut d, "INSERT INTO pair (a, b, c) VALUES (1, 1, 1)");
    assert!(no(&mut d, "INSERT INTO pair (a, b, c) VALUES (1, 1, 2)").contains("primary_key"));
    assert!(no(&mut d, "INSERT INTO pair (a, b, c) VALUES (2, 2, 1)").contains("uq_c"));
    assert!(no(&mut d, "INSERT INTO pair (a, b, c) VALUES (0, 3, 3)").contains("pos"));
    // A primary key with id in it is the id.
    ok(&mut d, "CREATE TABLE m (id INT, x INT, PRIMARY KEY (id, x))");
    assert_eq!(cols(&mut d, "m"), ["x"]);
    // Plain IN and ALSO still work, and with a MySQL key beside them.
    ok(&mut d, "CREATE TABLE owner (id INT AUTO_INCREMENT PRIMARY KEY, n INT); CREATE TABLE thing IN owner (id INT AUTO_INCREMENT PRIMARY KEY, x INT, kv_id INT NOT NULL, FOREIGN KEY (kv_id) REFERENCES kv(id))");
    assert_eq!(d.table("thing").unwrap().also, ["kv"]);
}

#[test]
fn keys_that_cant_be_kept_are_refused_saying_why() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, name TEXT)");
    let cases = [
        ("CREATE TABLE a (x INT, y INT, FOREIGN KEY (z) REFERENCES users(id))", "z isn't a column"),
        ("CREATE TABLE a (id CHAR(36) PRIMARY KEY, x INT AUTO_INCREMENT)", "primary key by itself"),
        ("CREATE TABLE a (s ENUM('x', 'X'))", "twice"),
        ("CREATE TABLE a (s TEXT, UNIQUE KEY (s(10)))", "holds whole values"),
        ("CREATE TABLE a (n VARCHAR(9) AUTO_INCREMENT PRIMARY KEY)", "whole-number"),
        ("CREATE TABLE a (x INT, PRIMARY KEY (y))", "y isn't a column"),
        ("CREATE TABLE a (x INT PRIMARY KEY, PRIMARY KEY (x))", "more than one primary key"),
        ("CREATE TABLE a (t TIMESTAMP ON UPDATE 5)", "ON UPDATE takes CURRENT_TIMESTAMP"),
        ("CREATE TABLE a (x INT, CONSTRAINT c INDEX (x))", "after CONSTRAINT"),
        ("CREATE TABLE a IN users AS x ALSO users AS y (z INT)", "already owned"),
        ("CREATE TABLE a IN users AS z (z INT)", "made for you"),
    ];
    for (sql, want) in cases {
        let e = no(&mut d, sql);
        assert!(e.contains(want), "{sql}: {e}");
        assert!(d.table("a").is_none());
    }
    // ALTER TABLE still asks for indexes by name.
}

#[test]
fn times_set_by_the_database_on_insert_and_on_update() {
    let mut d = db();
    ok(
        &mut d,
        "CREATE TABLE note (id INT AUTO_INCREMENT PRIMARY KEY, body TEXT,
           created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
           updated_at TIMESTAMP(3) NULL DEFAULT CURRENT_TIMESTAMP(3) ON UPDATE CURRENT_TIMESTAMP(3),
           made_on DATE DEFAULT (CURRENT_DATE),
           touched DATETIME(6) ON UPDATE NOW(6))",
    );
    ok(&mut d, "INSERT INTO note (body) VALUES ('a')");
    // Set by the database: a time, whole seconds for CURRENT_TIMESTAMP.
    assert_eq!(rows(&mut d, "SELECT created_at IS NOT NULL, updated_at IS NOT NULL, made_on = CURDATE(), touched IS NULL, MICROSECOND(created_at) FROM note"), ["1|1|1|1|0"]);
    assert_eq!(rows(&mut d, "SELECT TIMESTAMPDIFF(SECOND, created_at, NOW()) < 5 FROM note"), ["1"]);
    // An UPDATE that changes the row sets the ON UPDATE columns, unless it sets them itself.
    ok(&mut d, "UPDATE note SET updated_at = '2000-01-01 00:00:00', created_at = '2000-01-01 00:00:00'");
    assert_eq!(rows(&mut d, "SELECT updated_at, touched IS NULL FROM note"), ["2000-01-01 00:00:00|0"]);
    ok(&mut d, "UPDATE note SET body = 'b'");
    assert_eq!(rows(&mut d, "SELECT YEAR(updated_at) > 2000, YEAR(created_at), touched IS NOT NULL FROM note"), ["1|2000|1"]);
    // One that changes nothing leaves them.
    ok(&mut d, "UPDATE note SET updated_at = '2001-01-01 00:00:00'");
    ok(&mut d, "UPDATE note SET body = 'b'");
    assert_eq!(rows(&mut d, "SELECT YEAR(updated_at) FROM note"), ["2001"]);
    // Shown as MySQL shows them, and read back the same.
    let desc = rows(&mut d, "DESCRIBE note");
    assert!(desc.iter().any(|r| r == "created_at|TIMESTAMP|NO|CURRENT_TIMESTAMP|"), "{desc:?}");
    assert!(desc.iter().any(|r| r == "updated_at|TIMESTAMP|YES|CURRENT_TIMESTAMP(3)|on update CURRENT_TIMESTAMP(3)"), "{desc:?}");
    let ddl = beenga_engine::port::create_text(d.table("note").unwrap(), &[]);
    let mut e = db();
    ok(&mut e, &ddl);
    assert_eq!(e.table("note").unwrap().columns, d.table("note").unwrap().columns);
    // A column added with one fills the rows there are.
    ok(&mut d, "ALTER TABLE note ADD seen DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP");
    assert_eq!(rows(&mut d, "SELECT YEAR(seen) > 2000 FROM note"), ["1"]);
    // It comes back after a restart.
    let cols = d.table("note").unwrap().columns.clone();
    let mut d = Db::open_on(d.into_medium().unwrap()).unwrap().0;
    assert_eq!(d.table("note").unwrap().columns, cols);
    assert!(no(&mut d, "CREATE TABLE bad (n INT DEFAULT CURRENT_TIMESTAMP)").contains("DATETIME"));
}

/// What the Drizzle sample app found missing: SERIAL, DEFAULT as a value,
/// VALUES (), and MySQL's error numbers for keys.
#[test]
fn what_an_orm_sends_on_insert() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE m (id serial primary key, hash text not null, created_at bigint)");
    assert_eq!(cols(&mut d, "m"), ["hash", "created_at"]);
    ok(&mut d, "CREATE TABLE u (`id` serial AUTO_INCREMENT NOT NULL, `email` varchar(255) NOT NULL, `at` timestamp NOT NULL DEFAULT (now()), `n` int DEFAULT 7,
                CONSTRAINT `u_id` PRIMARY KEY(`id`), CONSTRAINT `u_email_unique` UNIQUE(`email`))");
    // DEFAULT for a value: the column's default, row by row.
    ok(&mut d, "INSERT INTO u (`id`, `email`, `at`, `n`) VALUES (default, 'a@x', default, default), (default, 'b@x', default, 1)");
    assert_eq!(rows(&mut d, "SELECT id, email, at IS NOT NULL, n FROM u ORDER BY id"), ["1|a@x|1|7", "2|b@x|1|1"]);
    // No columns at all: every one takes its default.
    ok(&mut d, "CREATE TABLE e (n INT DEFAULT 3)");
    ok(&mut d, "INSERT INTO e () VALUES ()");
    ok(&mut d, "INSERT INTO e VALUES ()");
    assert_eq!(rows(&mut d, "SELECT id, n FROM e"), ["1|3", "2|3"]);
    // MySQL's error numbers for keys.
    let key = |d: &mut Db, s: &str| match d.execute(s) {
        Err(Error::Key(code, m)) => (code, m),
        other => panic!("{s}: {other:?}"),
    };
    let (code, m) = key(&mut d, "INSERT INTO u (email) VALUES ('a@x')");
    assert_eq!(code, 1062);
    assert!(m.starts_with("Duplicate entry 'a@x' for key 'u.u_email_unique'"), "{m}");
    assert_eq!(key(&mut d, "INSERT INTO u (id, email) VALUES (1, 'c@x')").0, 1062);
    ok(&mut d, "CREATE TABLE p IN u (t TEXT); CREATE TABLE q ALSO u (t TEXT)");
    assert_eq!(key(&mut d, "INSERT INTO p (u_id, t) VALUES (9, 'x')").0, 1452);
    assert_eq!(key(&mut d, "INSERT INTO q (u_id, t) VALUES (9, 'x')").0, 1452);
    ok(&mut d, "INSERT INTO q (u_id, t) VALUES (1, 'x')");
    assert_eq!(key(&mut d, "DELETE FROM u WHERE id = 1").0, 1451);
}
